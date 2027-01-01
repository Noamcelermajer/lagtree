//! Windows backend: Job Object + I/O completion port capture, ConPTY or pipes for I/O.

mod cmdline;
mod collector;
mod console;
mod handle;
mod process;
mod pseudo_console;

use std::io;
use std::os::windows::io::AsRawHandle;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CompareObjectHandles, FALSE, TRUE};
use windows_sys::Win32::Storage::FileSystem::ReadFile;
use windows_sys::Win32::System::Console::{SetConsoleCtrlHandler, CTRL_BREAK_EVENT, CTRL_C_EVENT};
use windows_sys::Win32::System::JobObjects::TerminateJobObject;
use windows_sys::Win32::System::Threading::TerminateProcess;

use self::collector::{Collector, Job, Running};
use self::console::InputForwarder;
use self::handle::{inheritable_copy, pipe, OwnedHandle};
use self::process::{AttributeList, Suspended};
use self::pseudo_console::PseudoConsole;
use super::interrupts::Insistence;
use super::pump::{Host, Inlet, Pump, TICK};
use super::{left_running_warning, wants_one_pipe};
use crate::label;
use crate::model::{CaptureMethod, IoMode, RawRunOutcome, RunOptions, StreamKind};
use crate::stream::{inner_cols, make_handler, OutputHandler};

pub(crate) use self::console::{enable_vt_output, terminal_size};

const STATUS_CONTROL_C_EXIT: u32 = 0xC000_013A;
/// Programs in a pseudo console normally end this soon after it was closed.
const CLOSING: Duration = Duration::from_millis(250);
/// The command is ended this long after nobody reads its pseudo console any more. Windows
/// does that after 5 s, but a program that was only just starting can miss the message.
const CLOSING_MAX: Duration = Duration::from_secs(6);

/// How often the user asked to stop (Ctrl+C, Ctrl+Break).
static INTERRUPTS: AtomicU32 = AtomicU32::new(0);
/// The ones that arrived as console events. A pseudo console does not know about them,
/// unlike a Ctrl+C that was typed and forwarded as a key.
static EVENTS: AtomicU32 = AtomicU32::new(0);

fn count_interrupt() {
    INTERRUPTS.fetch_add(1, Ordering::SeqCst);
}

unsafe extern "system" fn ctrl_handler(event: u32) -> i32 {
    if event == CTRL_C_EVENT || event == CTRL_BREAK_EVENT {
        count_interrupt();
        EVENTS.fetch_add(1, Ordering::SeqCst);
        // Stay alive to report; the child gets the same event or a forwarded one.
        return TRUE;
    }
    FALSE
}

/// Keeps lagtree itself from dying on Ctrl+C while a child runs.
struct CtrlGuard;

impl CtrlGuard {
    fn install() -> Self {
        INTERRUPTS.store(0, Ordering::SeqCst);
        EVENTS.store(0, Ordering::SeqCst);
        // SAFETY: the handler only touches an atomic.
        unsafe { SetConsoleCtrlHandler(Some(ctrl_handler), TRUE) };
        Self
    }
}

impl Drop for CtrlGuard {
    fn drop(&mut self) {
        // SAFETY: removes the handler installed above.
        unsafe { SetConsoleCtrlHandler(Some(ctrl_handler), FALSE) };
    }
}

/// Counts the interrupts since a certain moment.
#[derive(Default)]
struct Interrupts {
    before: u32,
    insistence: Insistence,
}

impl Interrupts {
    fn from_now_on() -> Self {
        let before = INTERRUPTS.load(Ordering::SeqCst);
        Self { before, insistence: Insistence::default() }
    }

    /// The user wants an end, no matter what is lost.
    fn insisting(&mut self) -> bool {
        let count = INTERRUPTS.load(Ordering::SeqCst) - self.before;
        self.insistence.update(count, Instant::now())
    }
}

/// Everything that exists only in PTY mode.
struct Pty {
    console: PseudoConsole,
    input: Arc<OwnedHandle>,
}

impl Pty {
    fn size(opts: &RunOptions, (cols, rows): (u16, u16)) -> (u16, u16) {
        (inner_cols(opts, cols), rows.max(5))
    }

    /// Returns it together with the read end of its output.
    fn open(opts: &RunOptions) -> io::Result<(Arc<Self>, OwnedHandle)> {
        let (cols, rows) = Self::size(opts, (opts.term_cols, opts.term_rows));
        let (console, input, output) = PseudoConsole::open(cols, rows)?;
        Ok((Arc::new(Self { console, input: Arc::new(input) }), output))
    }
}

/// What the display thread gets to see.
struct Display {
    opts: RunOptions,
    running: Running,
    pty: Option<Arc<Pty>>,
}

impl Host for Display {
    fn waiting_on(&self) -> String {
        self.running.with(|active| label::waiting_on(active))
    }

    fn terminal_size(&self) -> Option<(u16, u16)> {
        terminal_size()
    }

    fn resize(&self, cols: u16, rows: u16) {
        if let Some(pty) = &self.pty {
            let (cols, rows) = Pty::size(&self.opts, (cols, rows));
            pty.console.resize(cols, rows);
        }
    }

    fn reply(&self, bytes: &[u8]) {
        if let Some(pty) = &self.pty {
            let _ = console::write_all(&pty.input, bytes);
        }
    }
}

/// Ends at the end of the output, or when nobody wants more of it. The handle is closed
/// then.
fn spawn_reader(inlet: Inlet, from: OwnedHandle) {
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let mut read = 0u32;
            // SAFETY: the buffer is valid for the given length.
            let ok = unsafe {
                ReadFile(
                    from.raw(),
                    buf.as_mut_ptr(),
                    buf.len() as u32,
                    &mut read,
                    std::ptr::null_mut(),
                )
            };
            // A write of zero bytes looks like the end but is not.
            if ok == 0 || (read > 0 && !inlet.push(&buf[..read as usize])) {
                break;
            }
        }
    });
}

pub(crate) fn run(opts: &RunOptions) -> io::Result<RawRunOutcome> {
    run_with(opts, wants_one_pipe(opts), |mode| make_handler(opts, mode))
}

/// Whether lagtree's own stdout and stderr are handles for the same object, as after `2>&1`.
pub(crate) fn stdout_is_stderr() -> bool {
    let (out, err) = (io::stdout().as_raw_handle(), io::stderr().as_raw_handle());
    // SAFETY: plain query. It says no if one of them is missing.
    unsafe { CompareObjectHandles(out, err) != 0 }
}

/// `one_pipe` is for stdout and stderr in pipe mode, `handler` is told the I/O mode that is
/// actually used.
fn run_with(
    opts: &RunOptions,
    one_pipe: bool,
    handler: impl FnOnce(IoMode) -> Box<dyn OutputHandler>,
) -> io::Result<RawRunOutcome> {
    enable_vt_output();
    let target = process::build_target(&opts.command)?;
    let mut warnings = Vec::new();
    let job = Job::new()?;
    // From here on an interrupt has to end the child, not just lagtree.
    let _ctrl = CtrlGuard::install();

    // Prepare the child's side of stdin/stdout/stderr.
    let mut mode = opts.mode;
    let mut pty = None;
    let mut readers = Vec::new();
    if mode == IoMode::Pty {
        match Pty::open(opts) {
            Ok((opened, output)) => {
                if let Err(e) = opened.console.adopt_code_page() {
                    warnings.push(format!(
                        "the code page of your console could not be set for the command ({e}), \
                         some characters may be wrong"
                    ));
                }
                pty = Some(opened);
                readers.push((StreamKind::Pty, output));
            }
            Err(e) => {
                warnings.push(format!("no pseudo console available ({e}), used pipes instead"));
                mode = IoMode::Pipe;
            }
        }
    }
    let suspended = if let Some(pty) = &pty {
        Suspended::create(&target, pty.console.attributes()?, None)?
    } else {
        let stdin = process::child_stdin(opts.null_stdin)?;
        let (out_read, out_write) = pipe()?;
        out_write.set_inheritable(true)?;
        readers.push((StreamKind::Stdout, out_read));
        let err_write = if one_pipe {
            inheritable_copy(out_write.raw())?
        } else {
            let (err_read, err_write) = pipe()?;
            err_write.set_inheritable(true)?;
            readers.push((StreamKind::Stderr, err_read));
            err_write
        };
        let handles = [stdin.raw(), out_write.raw(), err_write.raw()];
        // Our copies of the write ends close here, so readers see the end of output.
        let attributes = AttributeList::with_handles(&handles)?;
        Suspended::create(&target, attributes, Some(&handles))?
    };

    let start = Instant::now();
    let collector = Collector::start(&job, start);
    let display = Display { opts: opts.clone(), running: collector.running(), pty: pty.clone() };
    let pump = Pump::start(start, handler(mode), display);
    let process = Arc::new(suspended.launch(Some(&job))?);
    for (stream, from) in readers {
        spawn_reader(pump.inlet(stream), from);
    }
    let input = match &pty {
        Some(p) if opts.null_stdin => {
            // Anything that reads input sees its end right away.
            let _ = console::write_all(&p.input, console::END_OF_INPUT);
            None
        }
        Some(p) => Some(InputForwarder::start(Arc::clone(&p.input), count_interrupt)),
        None => None,
    };

    let exited_at = wait_for_exit(&process, &job, &pump, &collector, pty.as_deref());
    // Everything that is reported ends here, whatever goes on in the background.
    let wall_ms = exited_at.duration_since(start).as_secs_f64() * 1000.0;
    let cpu_ms = job.accounting().map(|a| a.cpu_ms).ok();
    collector.end_run(wall_ms);
    let interrupted = INTERRUPTS.load(Ordering::SeqCst) > 0;
    let code = process::exit_code(&process)?;

    // Collect what is still in flight. Something the command left running may hold the
    // pipes open for as long as it lives, so this has to be bounded.
    let mut interrupts = Interrupts::from_now_on();
    pump.drain(&mut || {
        interrupts.insisting()
            || (collector.all_exited() && (pty.is_some() || pump.inlets_closed()))
    });
    let output_open = pty.is_none() && !pump.inlets_closed();
    let accounting = job.accounting().unwrap_or_default();
    let (processes, late) = collector.finish(wall_ms);
    let missed = (accounting.total_processes as usize).saturating_sub(processes.len() + late);
    if missed > 0 {
        warnings.push(format!("{missed} processes are missing from the tree"));
    }

    drop(input);
    let left_running = accounting.active_processes;
    let mut survivors = left_running;
    if let Some(pty) = pty {
        // This flushes the last frame and ends the reader.
        pty.console.close_in_background();
        pump.drain(&mut || interrupts.insisting() || pump.inlets_closed());
        // Programs that share the console end with it, others go on.
        let closed = Instant::now();
        while survivors > 0 && closed.elapsed() < CLOSING {
            std::thread::sleep(Duration::from_millis(5));
            survivors = job.accounting().map_or(0, |a| a.active_processes);
        }
    }
    if left_running > 0 {
        // Behave as if lagtree was not there: daemons survive the command, even one that
        // was interrupted. If the user insisted, nothing is left.
        let _ = job.set_kill_on_close(false);
        let mut text = left_running_warning(left_running as usize, output_open);
        text.push_str(&closed_with_console(left_running, survivors));
        warnings.push(text);
    }
    let output = pump.finish(&mut || interrupts.insisting())?;

    Ok(RawRunOutcome {
        capture_method: CaptureMethod::Win32JobIocp,
        io_mode: mode,
        wall_ms,
        exit_code: if interrupted && code == STATUS_CONTROL_C_EXIT { 130 } else { code as i32 },
        interrupted,
        processes,
        lines: output.lines,
        dropped_lines: output.dropped_lines,
        total_cpu_ms: cpu_ms,
        warnings,
    })
}

/// The end of the warning about processes left behind, if closing the pseudo console
/// ended some of them.
fn closed_with_console(left_running: u32, survivors: u32) -> String {
    match left_running.saturating_sub(survivors) {
        0 => String::new(),
        1 if left_running == 1 => " and ended when its pseudo console was closed".to_string(),
        ended if ended == left_running => {
            " and ended when their pseudo console was closed".to_string()
        }
        ended => format!(" and {ended} of them ended when the pseudo console was closed"),
    }
}

/// Wait for the command while watching its processes and passing on interrupts. Nothing
/// here may depend on the user's terminal, which can be paused.
fn wait_for_exit(
    process: &Arc<OwnedHandle>,
    job: &Job,
    pump: &Pump,
    collector: &Collector,
    pty: Option<&Pty>,
) -> Instant {
    let exit = process::watch_exit(Arc::clone(process));
    let mut interrupts = Interrupts::default();
    let mut forwarded = 0;
    let mut closed_at = None;
    loop {
        match exit.recv_timeout(TICK) {
            Ok(exited_at) => return exited_at,
            Err(RecvTimeoutError::Disconnected) => return Instant::now(),
            Err(RecvTimeoutError::Timeout) => {}
        }
        collector.sample(pump.now_ms());
        if interrupts.insisting() {
            // SAFETY: the job handle is valid.
            unsafe { TerminateJobObject(job.raw(), STATUS_CONTROL_C_EXIT) };
        }
        let Some(pty) = pty else { continue };
        let events = EVENTS.load(Ordering::SeqCst);
        if events > forwarded {
            forwarded = events;
            let _ = console::write_all(&pty.input, b"\x03");
        }
        if pump.reader_gone(StreamKind::Pty) {
            // The command and the rest of its tree lose their terminal.
            pty.console.close_in_background();
            if closed_at.get_or_insert_with(Instant::now).elapsed() > CLOSING_MAX {
                // SAFETY: the process handle is valid.
                unsafe { TerminateProcess(process.raw(), STATUS_CONTROL_C_EXIT) };
            }
        }
    }
}

#[cfg(test)]
pub(super) mod tests;

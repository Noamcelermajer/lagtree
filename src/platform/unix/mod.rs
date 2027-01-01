//! Unix backend: PTY or pipes for I/O, a 5 ms poll for the process tree.

mod command;
mod parse;
mod poll;
mod poller;
mod pty;
mod signals;
#[cfg(test)]
pub(super) mod tests;
mod tree;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as system;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as system;

use std::fs::File;
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use self::command::{Target, Wiring};
use self::poll::StopSignal;
use self::poller::{Poller, Scanned};
use self::pty::{InputForwarder, Master, Pty};
use self::signals::{Interrupts, SignalGuard};
use self::system::System;
use self::tree::{RootExit, Tree};
use super::pump::{Host, Inlet, Pump, TICK};
use super::{left_running_warning, wants_one_pipe};
use crate::label;
use crate::model::{IoMode, ProcessSpan, RawRunOutcome, RunOptions, StreamKind};
use crate::stream::{inner_cols, make_handler, OutputHandler};

/// A command that ran this long was sampled, unless the system forbids it.
const SURELY_SAMPLED_MS: f64 = 500.0;
/// The kernel takes the terminal away from the command's session while the command is
/// still exiting, so what dies of that can be gone this long before the exit.
const HANG_UP_MS: f64 = 50.0;

/// Signal handlers, the subreaper flag and the search for orphans concern the whole
/// process, so there can only be one run at a time.
static ONE_RUN: Mutex<()> = Mutex::new(());

/// Size of the user's terminal as `(cols, rows)`.
pub(crate) fn terminal_size() -> Option<(u16, u16)> {
    pty::terminal_size()
}

pub(crate) fn run(opts: &RunOptions) -> io::Result<RawRunOutcome> {
    run_with(opts, wants_one_pipe(opts), |mode| make_handler(opts, mode))
}

/// Whether lagtree's own stdout and stderr lead to the same file, pipe or terminal.
pub(crate) fn stdout_is_stderr() -> bool {
    let out = file_id(&io::stdout());
    out.is_some() && out == file_id(&io::stderr())
}

/// Device and inode of a file, which tell it apart from all others.
fn file_id(of: &impl AsFd) -> Option<(u64, u64)> {
    let file = File::from(of.as_fd().try_clone_to_owned().ok()?);
    let id = file.metadata().map(|m| (m.dev(), m.ino())).ok()?;
    // macOS does not number network sockets.
    Some(id).filter(|&(_, inode)| inode != 0)
}

/// `one_pipe` is for stdout and stderr in pipe mode, `handler` is told the I/O mode that is
/// actually used.
fn run_with(
    opts: &RunOptions,
    one_pipe: bool,
    handler: impl FnOnce(IoMode) -> Box<dyn OutputHandler>,
) -> io::Result<RawRunOutcome> {
    let _one_run = ONE_RUN.lock().unwrap_or_else(|e| e.into_inner());
    let mut target = Target::resolve(&opts.command)?;
    let mut warnings = Vec::new();
    let mut pty = open_pty(opts, &mut warnings);
    let io_mode = if pty.is_some() { IoMode::Pty } else { IoMode::Pipe };
    let (stopper, stop) = poll::stop_pair()?;
    let mut system = System::prepare();
    let _signals = SignalGuard::install();

    let start = Instant::now();
    let wiring = Wiring { null_stdin: opts.null_stdin, one_pipe };
    let started = target.start(pty.as_mut(), wiring)?;
    system.set_root(started.pid, start, pty.is_some());
    let program = target.program.to_string_lossy();
    let tree = Tree::new(system, started.pid, std::process::id(), &program, &target.args);
    let poller = Poller::start(tree, start);
    let display = Display {
        opts: opts.clone(),
        scanned: poller.scanned(),
        master: pty.as_ref().map(Pty::master),
        stop: stop.clone(),
    };
    let pump = Pump::start(start, handler(io_mode), display);
    for (stream, from) in started.outputs {
        spawn_reader(pump.inlet(stream), from, stop.clone());
    }
    let input = match &pty {
        Some(pty) if !opts.null_stdin => InputForwarder::start(pty, opts),
        _ => None,
    };
    let mut run = Running { pid: started.pid as libc::pid_t, pty, input, poller };

    let (exited_at, killed) = run.wait_for_exit(&pump);
    // Everything that is reported ends here, whatever goes on in the background.
    let wall_ms = exited_at.duration_since(start).as_secs_f64() * 1000.0;
    run.poller.end_run();
    let interrupted = signals::interrupts() > 0;
    let mut interrupts = Interrupts::from_now_on();
    run.drain(&pump, killed, &mut interrupts);
    let output_open = !pump.inlets_closed();
    // Ends the readers.
    drop(stopper);

    if let Some(interval) = run.poller.stop() {
        warnings.push(format!(
            "the process tree was sampled every {} ms on average, short processes may be missing",
            interval.as_millis()
        ));
    }
    run.poller.scan();
    if wall_ms > SURELY_SAMPLED_MS && !run.poller.root_sampled() {
        warnings.push(
            "the system does not show its processes to lagtree, the process tree is incomplete"
                .to_string(),
        );
    }
    let left_running = run.poller.left_running();
    if left_running > 0 {
        // Behave as if lagtree was not there: daemons survive the command.
        warnings.push(left_running_warning(left_running, output_open));
    }
    // Only now, because until it is collected nobody else can get its PID.
    let exit = collect_exit(run.pid)?;
    let processes = run.poller.finish(wall_ms, &exit);
    warnings.extend(unmeasured_warning(&processes));
    if io_mode == IoMode::Pty && !interrupted && !pump.reader_gone(StreamKind::Pty) {
        warnings.extend(hung_up_warning(&processes, wall_ms));
    }
    let output = pump.finish(&mut || interrupts.insisting())?;
    // Until now, because the user's terminal may still be asked something by the output,
    // and would show its answers if they were not read.
    drop(run.input);

    Ok(RawRunOutcome {
        capture_method: system::CAPTURE_METHOD,
        io_mode,
        wall_ms,
        exit_code: exit.code,
        interrupted,
        total_cpu_ms: total_cpu_ms(&exit, &processes),
        processes,
        lines: output.lines,
        dropped_lines: output.dropped_lines,
        warnings,
    })
}

/// Size of the pseudo terminal inside a terminal of the given size.
fn pty_size(opts: &RunOptions, (cols, rows): (u16, u16)) -> (u16, u16) {
    (inner_cols(opts, cols), rows.max(5))
}

fn open_pty(opts: &RunOptions, warnings: &mut Vec<String>) -> Option<Pty> {
    if opts.mode == IoMode::Pipe {
        return None;
    }
    let (cols, rows) = pty_size(opts, (opts.term_cols, opts.term_rows));
    Pty::open(cols, rows)
        .map_err(|e| {
            warnings.push(format!("no pseudo terminal available ({e}), used pipes instead"));
        })
        .ok()
}

/// CPU time of the tree if the kernel knows more than the samples.
///
/// What `wait4` reports for the command includes all descendants that were waited for,
/// even those that lived too briefly to be sampled. It misses background processes, so
/// the sum of the samples can also be the larger and better number.
fn total_cpu_ms(exit: &RootExit, processes: &[ProcessSpan]) -> Option<f64> {
    let accounted = exit.cpu_user_ms + exit.cpu_kernel_ms;
    let sampled: f64 = processes.iter().map(ProcessSpan::cpu_total_ms).sum();
    (accounted > sampled).then_some(accounted)
}

/// What the display thread gets to see.
struct Display {
    opts: RunOptions,
    scanned: Scanned<System>,
    master: Option<Master>,
    stop: StopSignal,
}

impl Host for Display {
    fn waiting_on(&self) -> String {
        self.scanned.with_active(|active| label::waiting_on(active)).unwrap_or_default()
    }

    fn terminal_size(&self) -> Option<(u16, u16)> {
        terminal_size()
    }

    fn resize(&self, cols: u16, rows: u16) {
        if let Some(master) = &self.master {
            let (cols, rows) = pty_size(&self.opts, (cols, rows));
            master.resize(cols, rows);
        }
    }

    fn reply(&self, bytes: &[u8]) {
        if let Some(master) = &self.master {
            master.reply(bytes, &self.stop);
        }
    }
}

/// Ends at the end of the output, when nobody wants more of it, or when asked to stop.
/// The descriptor is closed then.
fn spawn_reader(inlet: Inlet, from: File, stop: StopSignal) {
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 64 * 1024];
        while let Some(len) = poll::read_some(&from, &mut buf, &stop) {
            if !inlet.push(&buf[..len]) {
                break;
            }
        }
    });
}

/// The command while it runs, and until its exit status is collected.
struct Running {
    pid: libc::pid_t,
    pty: Option<Pty>,
    input: Option<InputForwarder>,
    poller: Poller<System>,
}

impl Running {
    /// Wait for the command while passing on signals. Returns when it exited and whether
    /// the user insisted on that. Nothing here may depend on the user's terminal, which
    /// can be paused.
    fn wait_for_exit(&mut self, pump: &Pump) -> (Instant, bool) {
        let exit = watch_exit(self.pid);
        let mut interrupts = Interrupts::default();
        let mut killed = false;
        loop {
            match exit.recv_timeout(TICK) {
                Ok(exited_at) => return (exited_at, killed),
                // Waiting failed. Collecting the exit status will tell why.
                Err(RecvTimeoutError::Disconnected) => return (Instant::now(), killed),
                Err(RecvTimeoutError::Timeout) => {}
            }
            self.forward_signals();
            killed = interrupts.insisting();
            if killed {
                self.kill_tree();
            }
            if pump.reader_gone(StreamKind::Pty) {
                // The reader has let go of the terminal, and now everybody else does.
                self.input = None;
                self.close_terminal();
            }
        }
    }

    fn close_terminal(&mut self) {
        if let Some(pty) = &mut self.pty {
            pty.close();
        }
    }

    /// Pass on signals that lagtree received and the command did not.
    fn forward_signals(&self) {
        for arrival in signals::take_received() {
            if self.pty.is_some() {
                // The command leads a session and process group of its own.
                send_signal(-self.pid, arrival.signal);
            } else if !arrival.from_terminal {
                send_signal(self.pid, arrival.signal);
            }
        }
    }

    /// The command may take its time to shut down. Insisting ends it.
    fn kill_tree(&self) {
        send_signal(self.pid, libc::SIGKILL);
        if self.pty.is_some() {
            // Also reaches what was never sampled. The command is not collected yet, so
            // the group cannot be somebody else's.
            send_signal(-self.pid, libc::SIGKILL);
        }
        for pid in self.poller.running_pids() {
            send_signal(pid as libc::pid_t, libc::SIGKILL);
        }
    }

    /// Collect what is still in flight after the command exited. Something it left
    /// running may hold the output open for as long as it lives, so this is bounded.
    fn drain(&mut self, pump: &Pump, killing: bool, interrupts: &mut Interrupts) {
        self.close_terminal();
        pump.drain(&mut || {
            if killing {
                self.kill_tree();
            }
            interrupts.insisting() || (pump.inlets_closed() && self.nothing_runs())
        });
    }

    fn nothing_runs(&self) -> bool {
        self.poller.scan();
        self.poller.left_running() == 0
    }
}

fn unmeasured_warning(processes: &[ProcessSpan]) -> Option<String> {
    let (noun, pronoun) = match processes.iter().filter(|p| !p.measured).count() {
        0 => return None,
        1 => ("1 process of another user".to_string(), "its"),
        n => (format!("{n} processes of other users"), "their"),
    };
    Some(format!(
        "the system does not show what {noun} used: {pronoun} CPU time, memory and I/O are unknown"
    ))
}

/// Processes that lost their terminal because the command, which led its session, exited.
/// Only Linux tells how they ended.
fn hung_up_warning(processes: &[ProcessSpan], wall_ms: f64) -> Option<String> {
    let hung_up = |p: &&ProcessSpan| {
        p.end_ms > wall_ms - HANG_UP_MS && p.exit_code == Some(128 + libc::SIGHUP)
    };
    // The first one is the command itself.
    let (noun, pronoun) = match processes.iter().skip(1).filter(hung_up).count() {
        0 => return None,
        1 => ("1 background process".to_string(), "it"),
        n => (format!("{n} background processes"), "them"),
    };
    Some(format!("{noun} ended together with the command's terminal, --pipe keeps {pronoun} alive"))
}

/// Send a signal to a process, or to a process group if `target` is negative.
fn send_signal(target: libc::pid_t, signal: libc::c_int) {
    // 0 and -1 would address lagtree's own group and every process of the user.
    if !(-1..=1).contains(&target) {
        // SAFETY: plain call. It fails harmlessly if the target is gone.
        unsafe { libc::kill(target, signal) };
    }
}

/// Report the moment the command exits. Its exit status is left for [`collect_exit`].
fn watch_exit(pid: libc::pid_t) -> Receiver<Instant> {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || loop {
        let mut info = MaybeUninit::<libc::siginfo_t>::zeroed();
        let options = libc::WEXITED | libc::WNOWAIT;
        // SAFETY: `info` is writable, and valid even if it is only zeroed.
        let (result, info) = unsafe {
            let result = libc::waitid(libc::P_PID, pid as libc::id_t, info.as_mut_ptr(), options);
            (result, info.assume_init())
        };
        let now = Instant::now();
        if result == 0 && !only_paused(info.si_code) {
            let _ = sender.send(now);
            return;
        }
        if result == 0 {
            std::thread::sleep(Duration::from_millis(1));
        } else if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return;
        }
    });
    receiver
}

/// macOS was seen to report a child that is merely stopped, although only exits were asked
/// for (golang/go#19314).
fn only_paused(si_code: libc::c_int) -> bool {
    matches!(si_code, libc::CLD_STOPPED | libc::CLD_CONTINUED | libc::CLD_TRAPPED)
}

fn collect_exit(pid: libc::pid_t) -> io::Result<RootExit> {
    let mut status = 0;
    let mut usage = MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: both pointers are valid. Nobody else waits for this child.
    while unsafe { libc::wait4(pid, &mut status, 0, usage.as_mut_ptr()) } != pid {
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
    // SAFETY: filled in by the successful call above.
    let usage = unsafe { usage.assume_init() };
    let ms = |t: libc::timeval| t.tv_sec as f64 * 1000.0 + t.tv_usec as f64 / 1000.0;
    // Linux counts in KiB, macOS in bytes. On Linux the value also covers the moment
    // before the exec, when the command was still a copy of lagtree, so a few MiB are the
    // smallest number to expect here.
    let rss_unit = if cfg!(target_os = "linux") { 1024 } else { 1 };
    Ok(RootExit {
        code: parse::exit_code(status),
        cpu_user_ms: ms(usage.ru_utime),
        cpu_kernel_ms: ms(usage.ru_stime),
        peak_rss_bytes: u64::try_from(usage.ru_maxrss).unwrap_or(0) * rss_unit,
    })
}

fn read_clock(id: libc::clockid_t) -> Option<Duration> {
    let mut time = MaybeUninit::<libc::timespec>::zeroed();
    // SAFETY: the struct is only used if the call filled it in.
    let time = unsafe {
        if libc::clock_gettime(id, time.as_mut_ptr()) != 0 {
            return None;
        }
        time.assume_init()
    };
    Some(Duration::new(u64::try_from(time.tv_sec).ok()?, u32::try_from(time.tv_nsec).ok()?))
}

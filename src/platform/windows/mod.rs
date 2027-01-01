//! Windows backend: Job Object + I/O completion port capture, ConPTY or pipes for I/O.

mod cmdline;
mod collector;
mod console;
mod handle;

use std::ffi::OsStr;
use std::io;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    DuplicateHandle, DUPLICATE_SAME_ACCESS, FALSE, GENERIC_READ, HANDLE, INVALID_HANDLE_VALUE,
    TRUE, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::Console::{
    ClosePseudoConsole, CreatePseudoConsole, GetStdHandle, ResizePseudoConsole,
    SetConsoleCtrlHandler, COORD, CTRL_BREAK_EVENT, CTRL_C_EVENT, HPCON, STD_INPUT_HANDLE,
};
use windows_sys::Win32::System::JobObjects::{AssignProcessToJobObject, TerminateJobObject};
use windows_sys::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, GetCurrentProcess, GetExitCodeProcess,
    InitializeProcThreadAttributeList, ResumeThread, TerminateProcess, UpdateProcThreadAttribute,
    WaitForSingleObject, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT,
    EXTENDED_STARTUPINFO_PRESENT, LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION,
    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, STARTF_USESTDHANDLES, STARTUPINFOEXW,
};

use self::collector::{Collector, Job};
use self::console::InputForwarder;
use self::handle::{check, pipe, OwnedHandle};
use crate::label;
use crate::model::{CaptureMethod, IoMode, RawRunOutcome, RunOptions, StreamKind};
use crate::stream::{inner_cols, make_handler, OutputHandler};

pub(crate) use self::console::{enable_vt_output, terminal_size};

const ERROR_BAD_EXE_FORMAT: i32 = 193;
const STATUS_CONTROL_C_EXIT: u32 = 0xC000_013A;
/// After the command exited, wait this long for more output from what it left behind.
const DRAIN_QUIET: Duration = Duration::from_millis(250);
const DRAIN_MAX: Duration = Duration::from_secs(3);

/// How often the user asked to stop (Ctrl+C, Ctrl+Break).
static INTERRUPTS: AtomicU32 = AtomicU32::new(0);

fn count_interrupt() {
    INTERRUPTS.fetch_add(1, Ordering::SeqCst);
}

unsafe extern "system" fn ctrl_handler(event: u32) -> i32 {
    if event == CTRL_C_EVENT || event == CTRL_BREAK_EVENT {
        count_interrupt();
        // Stay alive to report; the child got the same event or a forwarded one.
        return TRUE;
    }
    FALSE
}

/// Keeps lagtree itself from dying on Ctrl+C while a child runs.
struct CtrlGuard;

impl CtrlGuard {
    fn install() -> Self {
        INTERRUPTS.store(0, Ordering::SeqCst);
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

struct Target {
    exe: PathBuf,
    command_line: String,
}

fn build_target(command: &[String]) -> io::Result<Target> {
    let (program, args) = command
        .split_first()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no command given"))?;
    if command.iter().any(|a| a.contains('\0')) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "an argument contains NUL"));
    }
    let exe = cmdline::resolve_executable(program)?;
    if cmdline::is_batch_script(&exe) {
        let (exe, command_line) = cmdline::build_batch_command_line(&exe, args)?;
        return Ok(Target { exe, command_line });
    }
    // argv[0] cannot contain escapes, it is always wrapped in plain quotes.
    let mut command_line = format!("\"{}\"", exe.to_string_lossy());
    for arg in args {
        command_line.push(' ');
        command_line.push_str(&cmdline::quote_win32_arg(arg));
    }
    Ok(Target { exe, command_line })
}

fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

/// A pseudo console. Dropping it closes the console and everything attached to it.
struct PseudoConsole {
    hpc: HPCON,
}

impl PseudoConsole {
    /// Returns the console, the write end of its input and the read end of its output.
    fn open(cols: u16, rows: u16) -> io::Result<(Self, OwnedHandle, OwnedHandle)> {
        let (in_read, in_write) = pipe()?;
        let (out_read, out_write) = pipe()?;
        let mut hpc: HPCON = 0;
        // SAFETY: both handles are valid; the console duplicates them.
        let hr = unsafe {
            CreatePseudoConsole(coord(cols, rows), in_read.raw(), out_write.raw(), 0, &mut hpc)
        };
        if hr < 0 {
            return Err(io::Error::from_raw_os_error(hr));
        }
        Ok((Self { hpc }, in_write, out_read))
    }

    fn resize(&self, cols: u16, rows: u16) {
        // SAFETY: `hpc` is open as long as `self` lives.
        unsafe { ResizePseudoConsole(self.hpc, coord(cols, rows)) };
    }
}

impl Drop for PseudoConsole {
    fn drop(&mut self) {
        // SAFETY: closed exactly once.
        unsafe { ClosePseudoConsole(self.hpc) };
    }
}

fn coord(cols: u16, rows: u16) -> COORD {
    let clamp = |v: u16| i16::try_from(v).unwrap_or(i16::MAX).max(1);
    COORD { X: clamp(cols), Y: clamp(rows) }
}

/// A process attribute list holding the pseudo console.
struct AttributeList {
    // `usize` elements keep the opaque list suitably aligned.
    buf: Vec<usize>,
}

impl AttributeList {
    fn with_console(console: &PseudoConsole) -> io::Result<Self> {
        let mut size = 0usize;
        // SAFETY: the first call only reports the required size.
        unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size) };
        let mut buf = vec![0usize; size.div_ceil(size_of::<usize>()).max(1)];
        // SAFETY: the buffer has the size that was just requested.
        check(unsafe {
            InitializeProcThreadAttributeList(buf.as_mut_ptr().cast(), 1, 0, &mut size)
        })?;
        let mut list = Self { buf };
        // SAFETY: for this attribute the value is the console handle itself.
        check(unsafe {
            UpdateProcThreadAttribute(
                list.raw(),
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                console.hpc as *const _,
                size_of::<HPCON>(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        })?;
        Ok(list)
    }

    fn raw(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.buf.as_mut_ptr().cast()
    }
}

impl Drop for AttributeList {
    fn drop(&mut self) {
        // SAFETY: the list was initialised in `with_console`.
        unsafe { DeleteProcThreadAttributeList(self.raw()) };
    }
}

/// A created but not yet running process.
struct Suspended {
    process: OwnedHandle,
    thread: OwnedHandle,
}

impl Suspended {
    fn create(target: &Target, startup: &STARTUPINFOEXW, inherit: bool) -> io::Result<Self> {
        let exe = wide(target.exe.as_os_str());
        let mut command_line = wide(OsStr::new(&target.command_line));
        if command_line.len() > 32_767 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the command line is longer than Windows allows (32767 characters)",
            ));
        }
        let mut flags = CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT;
        if !startup.lpAttributeList.is_null() {
            flags |= EXTENDED_STARTUPINFO_PRESENT;
        }
        // SAFETY: all strings are NUL-terminated and outlive the call, `startup` is
        // fully initialised and its `cb` matches the flags.
        let info = unsafe {
            let mut info: PROCESS_INFORMATION = std::mem::zeroed();
            let ok = CreateProcessW(
                exe.as_ptr(),
                command_line.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                i32::from(inherit),
                flags,
                std::ptr::null(),
                std::ptr::null(),
                (&raw const startup.StartupInfo).cast(),
                &mut info,
            );
            if ok == 0 {
                let err = io::Error::last_os_error();
                return Err(describe_spawn_error(err, &target.exe));
            }
            info
        };
        Ok(Self {
            process: OwnedHandle::new(info.hProcess)?,
            thread: OwnedHandle::new(info.hThread)?,
        })
    }

    /// Put the process into the job and let it run.
    fn launch(self, job: &Job) -> io::Result<OwnedHandle> {
        // SAFETY: all handles are valid and owned.
        unsafe {
            if AssignProcessToJobObject(job.raw(), self.process.raw()) == 0 {
                let err = io::Error::last_os_error();
                TerminateProcess(self.process.raw(), 1);
                return Err(err);
            }
            ResumeThread(self.thread.raw());
        }
        Ok(self.process)
    }
}

fn describe_spawn_error(err: io::Error, exe: &Path) -> io::Error {
    if err.raw_os_error() == Some(ERROR_BAD_EXE_FORMAT) {
        return io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} is not a program Windows can run directly; start it through its interpreter, \
                 e.g. `lagtree -- python script.py` or `lagtree -- pwsh -File script.ps1`",
                exe.display()
            ),
        );
    }
    io::Error::new(err.kind(), format!("cannot start {}: {err}", exe.display()))
}

/// An inheritable handle for the child's stdin: ours, or `NUL`.
fn child_stdin(null: bool) -> io::Result<OwnedHandle> {
    if !null {
        // SAFETY: duplicates our own stdin; failure falls through to NUL.
        unsafe {
            let ours = GetStdHandle(STD_INPUT_HANDLE);
            if !ours.is_null() && ours != INVALID_HANDLE_VALUE {
                let me = GetCurrentProcess();
                let mut dup: HANDLE = std::ptr::null_mut();
                if DuplicateHandle(me, ours, me, &mut dup, 0, TRUE, DUPLICATE_SAME_ACCESS) != 0 {
                    return OwnedHandle::new(dup);
                }
            }
        }
    }
    let name = wide(OsStr::new("NUL"));
    // SAFETY: `name` is NUL-terminated.
    let h = OwnedHandle::new(unsafe {
        CreateFileW(
            name.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    })?;
    h.set_inheritable(true)?;
    Ok(h)
}

/// State shared between the reader threads and the main loop.
struct Shared {
    handler: Mutex<Box<dyn OutputHandler>>,
    start: Instant,
    open_readers: AtomicUsize,
    /// Milliseconds since `start` of the last output.
    last_output: AtomicU64,
}

impl Shared {
    fn now_ms(&self) -> f64 {
        self.start.elapsed().as_secs_f64() * 1000.0
    }

    fn handler(&self) -> MutexGuard<'_, Box<dyn OutputHandler>> {
        self.handler.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn spawn_reader(
    shared: &Arc<Shared>,
    from: OwnedHandle,
    stream: StreamKind,
    replies_to: Option<Arc<OwnedHandle>>,
) {
    let shared = Arc::clone(shared);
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
            if ok == 0 || read == 0 {
                break;
            }
            let now = shared.now_ms();
            shared.last_output.store(now as u64, Ordering::SeqCst);
            let mut handler = shared.handler();
            handler.on_bytes(stream, now, &buf[..read as usize]);
            let replies = handler.take_replies();
            drop(handler);
            if let (Some(to), false) = (&replies_to, replies.is_empty()) {
                let _ = console::write_all(to, &replies);
            }
        }
        shared.open_readers.fetch_sub(1, Ordering::SeqCst);
    });
}

/// Everything that exists only in PTY mode.
struct Pty {
    console: PseudoConsole,
    input: Arc<OwnedHandle>,
}

pub(crate) fn run(opts: &RunOptions) -> io::Result<RawRunOutcome> {
    enable_vt_output();
    let target = build_target(&opts.command)?;
    let mut warnings = Vec::new();
    let job = Job::new()?;

    // Prepare the child's side of stdin/stdout/stderr.
    let mut mode = opts.mode;
    let mut pty = None;
    let mut pty_output = None;
    if mode == IoMode::Pty {
        match PseudoConsole::open(inner_cols(opts, opts.term_cols), opts.term_rows.max(5)) {
            Ok((console, input, output)) => {
                pty = Some(Pty { console, input: Arc::new(input) });
                pty_output = Some(output);
            }
            Err(e) => {
                warnings.push(format!("no pseudo console available ({e}), used pipes instead"));
                mode = IoMode::Pipe;
            }
        }
    }

    // SAFETY: an all-zero startup struct is valid.
    let mut startup: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    // With a pseudo console the standard handles stay null. Without this flag a child
    // would inherit our own redirected stdout and bypass the pseudo console.
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;

    let mut readers = Vec::new();
    let suspended = if let (Some(pty), Some(output)) = (&pty, pty_output) {
        let mut attributes = AttributeList::with_console(&pty.console)?;
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup.lpAttributeList = attributes.raw();
        readers.push((StreamKind::Pty, output));
        Suspended::create(&target, &startup, false)?
    } else {
        let stdin = child_stdin(opts.null_stdin)?;
        let (out_read, out_write) = pipe()?;
        let (err_read, err_write) = pipe()?;
        out_write.set_inheritable(true)?;
        err_write.set_inheritable(true)?;
        startup.StartupInfo.cb = size_of_val(&startup.StartupInfo) as u32;
        startup.StartupInfo.hStdInput = stdin.raw();
        startup.StartupInfo.hStdOutput = out_write.raw();
        startup.StartupInfo.hStdError = err_write.raw();
        readers.push((StreamKind::Stdout, out_read));
        readers.push((StreamKind::Stderr, err_read));
        // Our copies of the write ends close here, so readers see the end of output.
        Suspended::create(&target, &startup, true)?
    };

    let _ctrl = CtrlGuard::install();
    let start = Instant::now();
    let collector = Collector::start(&job, start);
    let shared = Arc::new(Shared {
        handler: Mutex::new(make_handler(opts, mode)),
        start,
        open_readers: AtomicUsize::new(readers.len()),
        last_output: AtomicU64::new(0),
    });
    let process = suspended.launch(&job)?;
    for (stream, from) in readers {
        spawn_reader(&shared, from, stream, pty.as_ref().map(|p| Arc::clone(&p.input)));
    }
    let input = match &pty {
        Some(p) if opts.null_stdin => {
            // Anything that reads input sees its end right away.
            let _ = console::write_all(&p.input, b"\x1a\r");
            None
        }
        Some(p) => Some(InputForwarder::start(Arc::clone(&p.input), count_interrupt)),
        None => None,
    };

    wait_for_exit(opts, &process, &job, &shared, &collector, pty.as_ref());
    let wall_ms = shared.now_ms();
    let interrupts = INTERRUPTS.load(Ordering::SeqCst);

    let mut code = 0u32;
    // SAFETY: the process handle is valid.
    check(unsafe { GetExitCodeProcess(process.raw(), &mut code) })?;

    // Collect what is still in flight. Something the command left running may hold the
    // pipes open for as long as it lives, so this has to be bounded.
    let exited_at = Instant::now();
    let quiet = || shared.now_ms() - shared.last_output.load(Ordering::SeqCst) as f64;
    let settle = |done: &dyn Fn() -> bool| {
        while !done() && exited_at.elapsed() < DRAIN_MAX {
            if exited_at.elapsed() > DRAIN_QUIET && quiet() > DRAIN_QUIET.as_secs_f64() * 1000.0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    };
    settle(&|| collector.all_exited() && (pty.is_some() || readers_done(&shared)));
    let left_running = job.accounting().map(|a| a.active_processes).unwrap_or(0);

    // Closing the pseudo console flushes its last frame and ends the reader.
    drop(input);
    drop(pty);
    let closing = Instant::now();
    while !readers_done(&shared) && closing.elapsed() < DRAIN_QUIET {
        std::thread::sleep(Duration::from_millis(1));
    }

    let output = {
        let mut handler = shared.handler();
        handler.finish(shared.now_ms());
        handler.take_output()
    };
    let accounting = job.accounting().unwrap_or_default();
    let processes = collector.finish(wall_ms);

    let missed = (accounting.total_processes as usize).saturating_sub(processes.len());
    if missed > 0 {
        warnings.push(format!("{missed} processes are missing from the tree"));
    }
    if interrupts == 0 && left_running > 0 {
        // Behave as if lagtree was not there: daemons survive the command.
        let _ = job.set_kill_on_close(false);
        warnings.push(format!(
            "{left_running} background {} still running when the command finished",
            if left_running == 1 { "process was" } else { "processes were" }
        ));
    }

    let exit_code = if interrupts > 0 && code == STATUS_CONTROL_C_EXIT { 130 } else { code as i32 };
    Ok(RawRunOutcome {
        capture_method: CaptureMethod::Win32JobIocp,
        io_mode: mode,
        wall_ms,
        exit_code,
        interrupted: interrupts > 0,
        processes,
        lines: output.lines,
        dropped_lines: output.dropped_lines,
        total_cpu_ms: Some(accounting.cpu_ms),
        warnings,
    })
}

fn readers_done(shared: &Shared) -> bool {
    shared.open_readers.load(Ordering::SeqCst) == 0
}

/// Wait for the command while driving the live status, resizes and interrupts.
fn wait_for_exit(
    opts: &RunOptions,
    process: &OwnedHandle,
    job: &Job,
    shared: &Shared,
    collector: &Collector,
    pty: Option<&Pty>,
) {
    let mut size = terminal_size();
    let mut forwarded = 0;
    // SAFETY: waiting on an owned process handle.
    while unsafe { WaitForSingleObject(process.raw(), 50) } == WAIT_TIMEOUT {
        shared.handler().on_tick(shared.now_ms(), &|| {
            collector.with_active(|active| label::waiting_on(active))
        });

        if let Some(now) = terminal_size().filter(|now| Some(*now) != size) {
            size = Some(now);
            let (cols, rows) = now;
            shared.handler().resize(cols, rows);
            if let Some(pty) = pty {
                pty.console.resize(inner_cols(opts, cols), rows.max(5));
            }
        }

        // The child may take its time to shut down. Insisting ends it.
        let interrupts = INTERRUPTS.load(Ordering::SeqCst);
        if interrupts >= 3 {
            // SAFETY: the job handle is valid.
            unsafe { TerminateJobObject(job.raw(), 130) };
        } else if interrupts > forwarded {
            forwarded = interrupts;
            // A Ctrl+C that reached us as an event never went through the pseudo
            // console; one that was typed there did, and repeating it is harmless.
            if let (Some(pty), false) = (pty, std::io::IsTerminal::is_terminal(&io::stdin())) {
                let _ = console::write_all(&pty.input, b"\x03");
            }
        }
    }
}

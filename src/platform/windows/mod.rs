//! Windows backend: Job Object + I/O completion port capture, ConPTY or pipes for I/O.

mod cmdline;
mod collector;
mod console;
mod handle;

use std::ffi::{c_void, OsStr};
use std::io;
use std::marker::PhantomData;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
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
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, STARTF_USESTDHANDLES,
    STARTUPINFOEXW,
};

use self::collector::{Collector, Job};
use self::console::InputForwarder;
use self::handle::{check, pipe, OwnedHandle};
use super::interrupts::Insistence;
use crate::label;
use crate::model::{CaptureMethod, IoMode, RawRunOutcome, RunOptions, StreamKind};
use crate::stream::{inner_cols, make_handler, OutputHandler};

pub(crate) use self::console::{enable_vt_output, terminal_size};

const ERROR_BAD_EXE_FORMAT: i32 = 193;
const ERROR_EXE_MACHINE_TYPE_MISMATCH: i32 = 216;
const ERROR_ELEVATION_REQUIRED: i32 = 740;
const STATUS_CONTROL_C_EXIT: u32 = 0xC000_013A;
/// Output counts as over after this much silence, once the command has exited.
const DRAIN_QUIET: Duration = Duration::from_millis(250);
/// What the command left behind may keep printing for this long before it is cut off.
const DRAIN_MAX: Duration = Duration::from_secs(3);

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

struct Target {
    exe: PathBuf,
    command_line: String,
}

impl Target {
    /// The form of the path that `CreateProcessW` accepts, which has a length limit.
    fn application_name(&self) -> io::Result<PathBuf> {
        let plain = std::path::absolute(&self.exe)?;
        let text = plain.to_string_lossy();
        if text.len() < 248 || text.starts_with(r"\\") {
            return Ok(plain);
        }
        Ok(PathBuf::from(format!(r"\\?\{text}")))
    }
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

    /// Close without waiting. Depending on the Windows version closing blocks until
    /// everything that still runs in the console is gone.
    fn close_in_background(self) {
        std::thread::spawn(move || drop(self));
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

/// A process attribute list with one attribute.
struct AttributeList<'a> {
    // `usize` elements keep the opaque list suitably aligned.
    buf: Vec<usize>,
    /// The list only points to the handles.
    _handles: PhantomData<&'a [HANDLE]>,
}

impl<'a> AttributeList<'a> {
    fn with_console(console: &PseudoConsole) -> io::Result<Self> {
        // SAFETY: for this attribute the value is the console handle itself.
        unsafe {
            Self::new(
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
                console.hpc as *const _,
                size_of::<HPCON>(),
            )
        }
    }

    /// The child inherits exactly these handles. Without a list it would get every
    /// inheritable handle of this process, and keep pipes open that are not its own.
    fn with_handles(handles: &'a [HANDLE]) -> io::Result<Self> {
        // SAFETY: the lifetime keeps the array alive as long as the list.
        unsafe {
            Self::new(
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                handles.as_ptr().cast(),
                size_of_val(handles),
            )
        }
    }

    /// # Safety
    /// `value` and `size` must be what `attribute` is documented to take, and memory that
    /// `value` points to must outlive the list.
    unsafe fn new(attribute: u32, value: *const c_void, size: usize) -> io::Result<Self> {
        let mut needed = 0usize;
        InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut needed);
        let mut buf = vec![0usize; needed.div_ceil(size_of::<usize>()).max(1)];
        check(InitializeProcThreadAttributeList(buf.as_mut_ptr().cast(), 1, 0, &mut needed))?;
        let mut list = Self { buf, _handles: PhantomData };
        check(UpdateProcThreadAttribute(
            list.raw(),
            0,
            attribute as usize,
            value,
            size,
            std::ptr::null_mut(),
            std::ptr::null(),
        ))?;
        Ok(list)
    }

    fn raw(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.buf.as_mut_ptr().cast()
    }
}

impl Drop for AttributeList<'_> {
    fn drop(&mut self) {
        // SAFETY: the list was initialised in `new`.
        unsafe { DeleteProcThreadAttributeList(self.raw()) };
    }
}

/// A created but not yet running process. Dropping it ends the process.
struct Suspended {
    process: Option<OwnedHandle>,
    thread: OwnedHandle,
}

impl Suspended {
    /// `std_handles` are inherited as stdin, stdout and stderr. With none, the child has
    /// to get its handles from a pseudo console in `attributes`.
    fn create(
        target: &Target,
        mut attributes: AttributeList<'_>,
        std_handles: Option<&[HANDLE; 3]>,
    ) -> io::Result<Self> {
        let exe = wide(target.application_name()?.as_os_str());
        let mut command_line = wide(OsStr::new(&target.command_line));
        if command_line.len() > 32_767 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the command line is longer than Windows allows (32767 characters)",
            ));
        }
        // SAFETY: an all-zero startup struct is valid.
        let mut startup: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup.lpAttributeList = attributes.raw();
        // With a pseudo console the standard handles stay null. Without this flag a child
        // would inherit our own redirected stdout and bypass the pseudo console.
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        if let Some([stdin, stdout, stderr]) = std_handles {
            startup.StartupInfo.hStdInput = *stdin;
            startup.StartupInfo.hStdOutput = *stdout;
            startup.StartupInfo.hStdError = *stderr;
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
                i32::from(std_handles.is_some()),
                CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT,
                std::ptr::null(),
                std::ptr::null(),
                (&raw const startup.StartupInfo).cast(),
                &mut info,
            );
            if ok == 0 {
                return Err(describe_spawn_error(io::Error::last_os_error(), &target.exe));
            }
            info
        };
        Ok(Self {
            process: Some(OwnedHandle::new(info.hProcess)?),
            thread: OwnedHandle::new(info.hThread)?,
        })
    }

    /// Put the process into the job and let it run.
    fn launch(mut self, job: &Job) -> io::Result<OwnedHandle> {
        let Some(process) = self.process.as_ref() else {
            return Err(io::Error::other("the process is gone"));
        };
        // SAFETY: all handles are valid and owned.
        unsafe {
            check(AssignProcessToJobObject(job.raw(), process.raw()))?;
            if ResumeThread(self.thread.raw()) == u32::MAX {
                return Err(io::Error::last_os_error());
            }
        }
        self.process.take().ok_or_else(|| io::Error::other("the process is gone"))
    }
}

impl Drop for Suspended {
    fn drop(&mut self) {
        if let Some(process) = &self.process {
            // SAFETY: the handle is valid; the process never ran.
            unsafe { TerminateProcess(process.raw(), 1) };
        }
    }
}

/// The file exists at this point, so everything but a vanished file means that it cannot
/// be executed.
fn describe_spawn_error(err: io::Error, exe: &Path) -> io::Error {
    let kind = match err.kind() {
        io::ErrorKind::NotFound => io::ErrorKind::NotFound,
        _ => io::ErrorKind::PermissionDenied,
    };
    let exe = exe.display();
    let message = match err.raw_os_error() {
        Some(ERROR_BAD_EXE_FORMAT | ERROR_EXE_MACHINE_TYPE_MISMATCH) => format!(
            "{exe} is not a program Windows can run directly; start it through its interpreter, \
             e.g. `lagtree -- python script.py` or `lagtree -- pwsh -File script.ps1`"
        ),
        Some(ERROR_ELEVATION_REQUIRED) => {
            format!("{exe} needs administrator rights; run lagtree from an elevated prompt")
        }
        _ => format!("cannot start {exe}: {err}"),
    };
    io::Error::new(kind, message)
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
    /// Taken out when the run is over. Output that arrives later is thrown away.
    handler: Mutex<Option<Box<dyn OutputHandler>>>,
    start: Instant,
    open_readers: AtomicUsize,
    /// Readers that have output which is not written yet.
    busy_readers: AtomicUsize,
    /// Milliseconds since `start` of the last output.
    last_output: AtomicU64,
}

impl Shared {
    fn now_ms(&self) -> f64 {
        self.start.elapsed().as_secs_f64() * 1000.0
    }

    fn handler(&self) -> MutexGuard<'_, Option<Box<dyn OutputHandler>>> {
        self.handler.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Like [`Shared::handler`], but `None` while a reader is using it. That can take
    /// forever if the user's terminal is paused.
    fn try_handler(&self) -> Option<MutexGuard<'_, Option<Box<dyn OutputHandler>>>> {
        match self.handler.try_lock() {
            Ok(guard) => Some(guard),
            Err(TryLockError::Poisoned(e)) => Some(e.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        }
    }

    fn readers_done(&self) -> bool {
        self.open_readers.load(Ordering::SeqCst) == 0
    }

    fn is_busy(&self) -> bool {
        self.busy_readers.load(Ordering::SeqCst) > 0
    }

    fn touch(&self) {
        self.last_output.store(self.now_ms() as u64, Ordering::SeqCst);
    }

    /// Wait until `done`, or until no output has arrived for a while. A reader that is
    /// held up by a slow terminal is waited for, but not a program that never stops.
    fn drain(&self, done: &dyn Fn() -> bool) {
        let begun = Instant::now();
        let step = Duration::from_millis(2);
        let mut waited = Duration::ZERO;
        while !done() {
            if !self.is_busy() {
                let silence = self.now_ms() - self.last_output.load(Ordering::SeqCst) as f64;
                let quiet =
                    begun.elapsed() > DRAIN_QUIET && silence > DRAIN_QUIET.as_secs_f64() * 1000.0;
                if quiet || waited > DRAIN_MAX {
                    break;
                }
                waited += step;
            }
            std::thread::sleep(step);
        }
    }
}

/// Takes one off a counter when dropped, so that also a panic leaves it correct.
struct CountDown<'a>(&'a AtomicUsize);

impl Drop for CountDown<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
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
        let _open = CountDown(&shared.open_readers);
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
            if ok == 0 {
                break;
            }
            // A write of zero bytes looks like the end but is not.
            if read == 0 {
                continue;
            }
            shared.busy_readers.fetch_add(1, Ordering::SeqCst);
            let _busy = CountDown(&shared.busy_readers);
            shared.touch();
            let now = shared.now_ms();
            let replies = match shared.handler().as_mut() {
                Some(handler) => {
                    handler.on_bytes(stream, now, &buf[..read as usize]);
                    handler.take_replies()
                }
                // Keep reading so that what was left behind does not block.
                None => Vec::new(),
            };
            if let (Some(to), false) = (&replies_to, replies.is_empty()) {
                let _ = console::write_all(to, &replies);
            }
            shared.touch();
        }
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
    // From here on an interrupt has to end the child, not just lagtree.
    let _ctrl = CtrlGuard::install();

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

    let mut readers = Vec::new();
    let suspended = if let (Some(pty), Some(output)) = (&pty, pty_output) {
        readers.push((StreamKind::Pty, output));
        Suspended::create(&target, AttributeList::with_console(&pty.console)?, None)?
    } else {
        let stdin = child_stdin(opts.null_stdin)?;
        let (out_read, out_write) = pipe()?;
        let (err_read, err_write) = pipe()?;
        out_write.set_inheritable(true)?;
        err_write.set_inheritable(true)?;
        readers.push((StreamKind::Stdout, out_read));
        readers.push((StreamKind::Stderr, err_read));
        let handles = [stdin.raw(), out_write.raw(), err_write.raw()];
        // Our copies of the write ends close here, so readers see the end of output.
        let attributes = AttributeList::with_handles(&handles)?;
        Suspended::create(&target, attributes, Some(&handles))?
    };

    let start = Instant::now();
    let collector = Collector::start(&job, start);
    let shared = Arc::new(Shared {
        handler: Mutex::new(Some(make_handler(opts, mode))),
        start,
        open_readers: AtomicUsize::new(readers.len()),
        busy_readers: AtomicUsize::new(0),
        last_output: AtomicU64::new(0),
    });
    let process = suspended.launch(&job)?;
    for (stream, from) in readers {
        spawn_reader(&shared, from, stream, pty.as_ref().map(|p| Arc::clone(&p.input)));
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

    wait_for_exit(opts, &process, &job, &shared, &collector, pty.as_ref());
    let wall_ms = shared.now_ms();
    let interrupts = INTERRUPTS.load(Ordering::SeqCst);

    let mut code = 0u32;
    // SAFETY: the process handle is valid.
    check(unsafe { GetExitCodeProcess(process.raw(), &mut code) })?;

    // Collect what is still in flight. Something the command left running may hold the
    // pipes open for as long as it lives, so this has to be bounded.
    let in_pty = pty.is_some();
    shared.drain(&|| collector.all_exited() && (in_pty || shared.readers_done()));
    let left_running = job.accounting().map(|a| a.active_processes).unwrap_or(0);

    drop(input);
    let mut survivors = left_running;
    if let Some(pty) = pty {
        // This flushes the last frame and ends the reader.
        pty.console.close_in_background();
        shared.drain(&|| shared.readers_done());
        // Programs that share the console end with it, others go on.
        let closed = Instant::now();
        while survivors > 0 && closed.elapsed() < DRAIN_QUIET {
            std::thread::sleep(Duration::from_millis(5));
            survivors = job.accounting().map_or(0, |a| a.active_processes);
        }
    }

    let handler = shared.handler().take();
    let output = handler.map_or_else(Default::default, |mut handler| {
        handler.finish(shared.now_ms());
        handler.take_output()
    });
    let accounting = job.accounting().unwrap_or_default();
    let processes = collector.finish(wall_ms);

    let missed = (accounting.total_processes as usize).saturating_sub(processes.len());
    if missed > 0 {
        warnings.push(format!("{missed} processes are missing from the tree"));
    }
    if interrupts == 0 && left_running > 0 {
        // Behave as if lagtree was not there: daemons survive the command.
        let _ = job.set_kill_on_close(false);
        warnings.push(left_running_warning(left_running, survivors));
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

fn left_running_warning(left_running: u32, survivors: u32) -> String {
    let mut text = format!(
        "{left_running} background {} still running when the command finished",
        if left_running == 1 { "process was" } else { "processes were" }
    );
    let ended = left_running.saturating_sub(survivors);
    if ended > 0 {
        let who = if ended == left_running { String::new() } else { format!("{ended} of them ") };
        text.push_str(&format!(" and {who}ended when its pseudo console was closed"));
    }
    text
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
    let mut insistence = Insistence::default();
    let mut forwarded = 0;
    // SAFETY: waiting on an owned process handle.
    while unsafe { WaitForSingleObject(process.raw(), 50) } == WAIT_TIMEOUT {
        // Skipped while a reader is stuck in a paused terminal, so that the exit of the
        // command is noticed in time and Ctrl+C keeps working.
        if let Some(handler) = shared.try_handler().as_mut().and_then(|h| h.as_mut()) {
            handler.on_tick(shared.now_ms(), &|| {
                collector.with_active(|active| label::waiting_on(active))
            });
            if let Some(now) = terminal_size().filter(|now| Some(*now) != size) {
                size = Some(now);
                let (cols, rows) = now;
                handler.resize(cols, rows);
                if let Some(pty) = pty {
                    pty.console.resize(inner_cols(opts, cols), rows.max(5));
                }
            }
        }

        if insistence.update(INTERRUPTS.load(Ordering::SeqCst), Instant::now()) {
            // SAFETY: the job handle is valid.
            unsafe { TerminateJobObject(job.raw(), STATUS_CONTROL_C_EXIT) };
        }
        let events = EVENTS.load(Ordering::SeqCst);
        if events > forwarded {
            forwarded = events;
            if let Some(pty) = pty {
                let _ = console::write_all(&pty.input, b"\x03");
            }
        }
    }
}

#[cfg(test)]
mod tests;

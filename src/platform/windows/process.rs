//! Starting programs: suspended, with exactly the handles they need.

use std::ffi::{c_void, OsStr};
use std::io;
use std::marker::PhantomData;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::Instant;

use windows_sys::Win32::Foundation::{GENERIC_READ, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::Console::{GetStdHandle, HPCON, STD_INPUT_HANDLE};
use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
use windows_sys::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, GetCurrentThread, GetExitCodeProcess,
    InitializeProcThreadAttributeList, ResumeThread, SetThreadPriority, TerminateProcess,
    UpdateProcThreadAttribute, WaitForSingleObject, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT,
    EXTENDED_STARTUPINFO_PRESENT, INFINITE, LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, STARTF_USESTDHANDLES,
    STARTUPINFOEXW, THREAD_PRIORITY_TIME_CRITICAL,
};

use super::cmdline;
use super::collector::Job;
use super::handle::{check, inheritable_copy, OwnedHandle};
use crate::platform::hints;

const ERROR_BAD_EXE_FORMAT: i32 = 193;
const ERROR_EXE_MACHINE_TYPE_MISMATCH: i32 = 216;
const ERROR_ELEVATION_REQUIRED: i32 = 740;

/// What to start.
pub(super) struct Target {
    pub exe: PathBuf,
    pub command_line: String,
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

pub(super) fn build_target(command: &[String]) -> io::Result<Target> {
    let (program, args) = command
        .split_first()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no command given"))?;
    if command.iter().any(|a| a.contains('\0')) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "an argument contains NUL"));
    }
    let exe = cmdline::resolve_executable(program).map_err(|e| {
        let exists = |name: &str| cmdline::resolve_executable(name).is_ok();
        io::Error::new(e.kind(), format!("{e}{}", hints::for_missing(command, &exists)))
    })?;
    if let Some(script) = cmdline::batch_script(&exe)? {
        let (exe, command_line) = cmdline::build_batch_command_line(&script, args)?;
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

/// A process attribute list with one attribute.
pub(super) struct AttributeList<'a> {
    // `usize` elements keep the opaque list suitably aligned.
    buf: Vec<usize>,
    /// The list only points to the handles.
    _handles: PhantomData<&'a [HANDLE]>,
}

impl<'a> AttributeList<'a> {
    pub fn with_console(console: HPCON) -> io::Result<Self> {
        // SAFETY: for this attribute the value is the console handle itself.
        unsafe {
            Self::new(PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, console as *const _, size_of::<HPCON>())
        }
    }

    /// The child inherits exactly these handles. Without a list it would get every
    /// inheritable handle of this process, and keep pipes open that are not its own.
    pub fn with_handles(handles: &'a [HANDLE]) -> io::Result<Self> {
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
pub(super) struct Suspended {
    process: Option<OwnedHandle>,
    thread: OwnedHandle,
}

impl Suspended {
    /// `std_handles` are inherited as stdin, stdout and stderr. With none, the child has
    /// to get its handles from a pseudo console in `attributes`.
    pub fn create(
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

    /// Let the process run, as part of the job if there is one.
    pub fn launch(mut self, job: Option<&Job>) -> io::Result<OwnedHandle> {
        let Some(process) = self.process.as_ref() else {
            return Err(io::Error::other("the process is gone"));
        };
        // SAFETY: all handles are valid and owned.
        unsafe {
            if let Some(job) = job {
                check(AssignProcessToJobObject(job.raw(), process.raw()))?;
            }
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
pub(super) fn child_stdin(null: bool) -> io::Result<OwnedHandle> {
    if !null {
        // SAFETY: plain call; a missing handle is handled.
        let ours = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
        if !ours.is_null() && ours != INVALID_HANDLE_VALUE {
            if let Ok(copy) = inheritable_copy(ours) {
                return Ok(copy);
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

/// Report the moment the process exits. This needs a thread that does nothing else, or
/// the time would be wrong whenever something else takes long. The exit time that the kernel
/// keeps would be too early: a process with much memory takes a while to go away after it,
/// and whoever started the process waits for that as well.
pub(super) fn watch_exit(process: Arc<OwnedHandle>) -> Receiver<Instant> {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        run_before_others();
        // SAFETY: waiting on an owned process handle.
        unsafe { WaitForSingleObject(process.raw(), INFINITE) };
        let _ = sender.send(Instant::now());
    });
    receiver
}

/// For threads that take the time of events and do next to nothing else. Without it, they
/// have to wait for their turn while the command keeps all cores busy.
pub(super) fn run_before_others() {
    // SAFETY: concerns the calling thread only. If it fails, times are less exact.
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL) };
}

pub(super) fn exit_code(process: &OwnedHandle) -> io::Result<u32> {
    let mut code = 0u32;
    // SAFETY: the process handle is valid.
    check(unsafe { GetExitCodeProcess(process.raw(), &mut code) })?;
    Ok(code)
}

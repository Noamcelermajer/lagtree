//! Process tree capture through Job Object notifications.
//!
//! The kernel posts a message to an I/O completion port whenever a process joins or
//! leaves the job, so no process is missed between two polls. A query handle is
//! opened on arrival and kept until exit, which keeps the final CPU, memory and I/O
//! counters readable and prevents the PID from being reused.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io;
use std::mem::size_of;
use std::os::windows::ffi::OsStringExt;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows_sys::Wdk::System::Threading::{NtQueryInformationProcess, ProcessBasicInformation};
use windows_sys::Win32::Foundation::{
    FALSE, FILETIME, HANDLE, INVALID_HANDLE_VALUE, STILL_ACTIVE, UNICODE_STRING,
};
use windows_sys::Win32::System::JobObjects::{
    CreateJobObjectW, JobObjectAssociateCompletionPortInformation,
    JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
    QueryInformationJobObject, SetInformationJobObject, JOBOBJECT_ASSOCIATE_COMPLETION_PORT,
    JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows_sys::Win32::System::SystemInformation::GetSystemTimePreciseAsFileTime;
use windows_sys::Win32::System::Threading::{
    GetExitCodeProcess, GetProcessIoCounters, GetProcessTimes, OpenProcess,
    QueryFullProcessImageNameW, IO_COUNTERS, PROCESS_BASIC_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::System::IO::{
    CreateIoCompletionPort, GetQueuedCompletionStatus, PostQueuedCompletionStatus, OVERLAPPED,
};

use super::handle::{check, OwnedHandle};
use super::process::run_before_others;
use crate::model::ProcessSpan;
use crate::platform::cpu_history::CpuHistory;

const JOB_KEY: usize = 1;
const SHUTDOWN_KEY: usize = 2;
const MSG_ACTIVE_PROCESS_ZERO: u32 = 4;
const MSG_NEW_PROCESS: u32 = 6;
const MSG_EXIT_PROCESS: u32 = 7;
const MSG_ABNORMAL_EXIT_PROCESS: u32 = 8;
/// The message about an exit normally arrives within a millisecond, but it can take much
/// longer on a busy machine.
const LATE_MESSAGE: Duration = Duration::from_secs(1);
/// `PROCESSINFOCLASS::ProcessCommandLineInformation`, available since Windows 8.1.
const PROCESS_COMMAND_LINE_INFORMATION: i32 = 60;

/// The job all profiled processes belong to.
pub(super) struct Job {
    handle: OwnedHandle,
    port: Arc<OwnedHandle>,
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct JobAccounting {
    pub total_processes: u32,
    pub active_processes: u32,
    pub cpu_ms: f64,
}

impl Job {
    pub fn new() -> io::Result<Self> {
        // SAFETY: null attributes and name create an anonymous job.
        let handle =
            OwnedHandle::new(unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) })?;
        // SAFETY: creates a fresh port that is not associated with a file.
        let port = OwnedHandle::new(unsafe {
            CreateIoCompletionPort(INVALID_HANDLE_VALUE, std::ptr::null_mut(), 0, 1)
        })?;
        let job = Self { handle, port: Arc::new(port) };
        job.set_kill_on_close(true)?;
        let assoc = JOBOBJECT_ASSOCIATE_COMPLETION_PORT {
            CompletionKey: JOB_KEY as *mut _,
            CompletionPort: job.port.raw(),
        };
        job.set_info(JobObjectAssociateCompletionPortInformation, &assoc)?;
        Ok(job)
    }

    pub fn raw(&self) -> HANDLE {
        self.handle.raw()
    }

    fn set_info<T>(&self, class: i32, info: &T) -> io::Result<()> {
        // SAFETY: `info` is a live value of the size passed along; callers pair each
        // class with its documented struct.
        check(unsafe {
            SetInformationJobObject(
                self.handle.raw(),
                class,
                (info as *const T).cast(),
                size_of::<T>() as u32,
            )
        })
    }

    /// With `true`, the whole tree dies if lagtree itself is killed.
    pub fn set_kill_on_close(&self, yes: bool) -> io::Result<()> {
        // SAFETY: an all-zero limit struct is valid and means "no limits".
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        // Leaving the job is not allowed. MSYS programs such as Git Bash start all their
        // children outside of it if they can, which would make those invisible.
        limits.BasicLimitInformation.LimitFlags =
            if yes { JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE } else { 0 };
        self.set_info(JobObjectExtendedLimitInformation, &limits)
    }

    pub fn accounting(&self) -> io::Result<JobAccounting> {
        // SAFETY: plain-old-data struct filled in by the call below.
        let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: the size passed along is the one of the struct for this class.
        check(unsafe {
            QueryInformationJobObject(
                self.handle.raw(),
                JobObjectBasicAccountingInformation,
                (&raw mut info).cast(),
                size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                std::ptr::null_mut(),
            )
        })?;
        Ok(JobAccounting {
            total_processes: info.TotalProcesses,
            active_processes: info.ActiveProcesses,
            cpu_ms: (info.TotalUserTime + info.TotalKernelTime) as f64 / 10_000.0,
        })
    }
}

/// One moment on two clocks.
#[derive(Clone, Copy)]
struct Moment {
    /// Since the run began.
    ms: f64,
    /// What the system clock showed.
    clock_ms: f64,
}

impl Moment {
    /// Now, which is `ms` after the run began.
    fn now(ms: f64) -> Self {
        // SAFETY: fills in a plain struct.
        let clock = unsafe {
            let mut clock: FILETIME = std::mem::zeroed();
            GetSystemTimePreciseAsFileTime(&mut clock);
            clock
        };
        Self { ms, clock_ms: filetime_ms(clock) }
    }

    /// When something happened according to the kernel, which uses the system clock. Going
    /// by how long ago it was, because that clock can be set during a long run.
    fn of_event(self, clock_ms: f64) -> f64 {
        (self.ms - (self.clock_ms - clock_ms).max(0.0)).max(0.0)
    }
}

struct Live {
    index: usize,
    handle: Option<OwnedHandle>,
    /// Taken out when the process or the measurement ends. Nothing counts after that.
    cpu: Option<CpuHistory>,
}

#[derive(Default)]
struct State {
    spans: Vec<ProcessSpan>,
    live: HashMap<u32, Live>,
    /// Processes whose command line was not readable yet.
    unnamed: Vec<(u32, u8)>,
    all_exited: bool,
    /// The command itself has exited. The rest of the tree is none of its time.
    over: bool,
    /// Processes that were started after that.
    late: usize,
}

/// Receives job messages on a background thread and maintains the process list.
pub(super) struct Collector {
    state: Arc<Mutex<State>>,
    port: Arc<OwnedHandle>,
    thread: Option<JoinHandle<()>>,
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

impl Collector {
    pub fn start(job: &Job, start: Instant) -> Self {
        let state = Arc::new(Mutex::new(State::default()));
        let port = Arc::clone(&job.port);
        let thread = {
            let (state, port) = (Arc::clone(&state), Arc::clone(&port));
            std::thread::spawn(move || listen(&port, &state, start))
        };
        Self { state, port, thread: Some(thread) }
    }

    /// Shares the list of running processes with another thread.
    pub fn running(&self) -> Running {
        Running(Arc::clone(&self.state))
    }

    pub fn all_exited(&self) -> bool {
        lock(&self.state).all_exited
    }

    /// Note how much CPU time each running process has used so far.
    pub fn sample(&self, now_ms: f64) {
        lock(&self.state).sample(now_ms);
    }

    /// The command exited at `wall_ms`: what other processes do from now on does not
    /// count. Normally the message about the exit has done this already, or is about to.
    /// Messages can get lost, though.
    pub fn end_run(&self, wall_ms: f64) {
        let begun = Instant::now();
        while begun.elapsed() < LATE_MESSAGE && !lock(&self.state).over {
            std::thread::sleep(Duration::from_millis(1));
        }
        lock(&self.state).end_run(wall_ms);
    }

    /// Stop listening and return all processes the command started until it exited, and
    /// the number of later ones. Those that are still running end at `wall_ms` and keep
    /// `exited == false`.
    pub fn finish(mut self, wall_ms: f64) -> (Vec<ProcessSpan>, usize) {
        self.stop();
        lock(&self.state).finish(wall_ms)
    }

    fn stop(&mut self) {
        if let Some(t) = self.thread.take() {
            // SAFETY: the port is alive as long as `self.port` is.
            unsafe {
                PostQueuedCompletionStatus(self.port.raw(), 0, SHUTDOWN_KEY, std::ptr::null());
            }
            let _ = t.join();
        }
    }
}

impl Drop for Collector {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The processes that are running right now.
pub(super) struct Running(Arc<Mutex<State>>);

impl Running {
    pub fn with<R>(&self, f: impl FnOnce(&mut dyn Iterator<Item = &ProcessSpan>) -> R) -> R {
        f(&mut lock(&self.0).spans.iter().filter(|s| !s.exited))
    }
}

fn listen(port: &OwnedHandle, state: &Mutex<State>, start: Instant) {
    // Late messages are about processes that are gone, and then not even their name is known.
    run_before_others();
    loop {
        let mut message: u32 = 0;
        let mut key: usize = 0;
        let mut overlapped: *mut OVERLAPPED = std::ptr::null_mut();
        let timeout = if lock(state).unnamed.is_empty() { u32::MAX } else { 1 };
        // SAFETY: all out-pointers refer to live locals.
        let ok = unsafe {
            GetQueuedCompletionStatus(port.raw(), &mut message, &mut key, &mut overlapped, timeout)
        };
        let now = Moment::now(start.elapsed().as_secs_f64() * 1000.0);
        let mut st = lock(state);
        if ok != 0 {
            if key != JOB_KEY {
                return;
            }
            // For job messages the "overlapped" pointer carries the process id.
            let pid = overlapped as usize as u32;
            match message {
                MSG_NEW_PROCESS => st.on_start(pid, now),
                MSG_EXIT_PROCESS | MSG_ABNORMAL_EXIT_PROCESS => st.on_exit(pid, now),
                MSG_ACTIVE_PROCESS_ZERO => st.all_exited = true,
                _ => {}
            }
        }
        st.retry_command_lines();
    }
}

impl State {
    fn on_start(&mut self, pid: u32, now: Moment) {
        self.all_exited = false;
        if self.over {
            self.late += 1;
            return;
        }
        // SAFETY: plain call; a null result is handled.
        let handle =
            OwnedHandle::new(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid) })
                .ok();
        let raw = handle.as_ref().map(OwnedHandle::raw);
        let start_ms =
            raw.and_then(process_times).map_or(now.ms, |times| now.of_event(times.created));
        let exe_path = raw.and_then(image_path).unwrap_or_default();
        let ppid = raw.and_then(parent_pid).unwrap_or(0);
        let command_line = raw.and_then(command_line);
        let name = Path::new(&exe_path)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "(exited too fast)".to_string());

        if raw.is_some() && command_line.is_none() {
            self.unnamed.push((pid, 0));
        }
        let index = self.spans.len();
        self.spans.push(ProcessSpan {
            id: index as u64 + 1,
            pid,
            ppid,
            parent_id: self.live.get(&ppid).map(|p| self.spans[p.index].id),
            name,
            exe_path,
            command_line,
            start_ms,
            end_ms: start_ms,
            cpu_user_ms: 0.0,
            cpu_kernel_ms: 0.0,
            cpu_samples: Vec::new(),
            peak_rss_bytes: 0,
            io_bytes: 0,
            exit_code: None,
            exited: false,
            measured: true,
        });
        self.live.insert(pid, Live { index, handle, cpu: Some(CpuHistory::new(start_ms)) });
    }

    fn on_exit(&mut self, pid: u32, now: Moment) {
        let Some(mut entry) = self.live.remove(&pid) else { return };
        let span = &mut self.spans[entry.index];
        let exited = entry.raw().and_then(process_times).and_then(|times| times.exited);
        let end_ms = exited.map_or(now.ms, |exited| now.of_event(exited));
        entry.settle(span, end_ms);
        span.exit_code = entry.raw().and_then(exit_code);
        span.exited = true;
        // Messages arrive in order, so whatever is announced later was started later.
        if entry.index == 0 {
            self.end_run(end_ms);
        }
    }

    fn sample(&mut self, now_ms: f64) {
        for entry in self.live.values_mut() {
            let used = entry.raw().and_then(process_times);
            if let (Some(history), Some(times)) = (&mut entry.cpu, used) {
                history.record(now_ms, times.user + times.kernel);
            }
        }
    }

    fn end_run(&mut self, now_ms: f64) {
        self.over = true;
        for entry in self.live.values_mut() {
            entry.settle(&mut self.spans[entry.index], now_ms);
        }
    }

    fn finish(&mut self, wall_ms: f64) -> (Vec<ProcessSpan>, usize) {
        for (_, entry) in self.live.drain() {
            let span = &mut self.spans[entry.index];
            span.end_ms = wall_ms;
            span.exit_code = entry.raw().and_then(exit_code).filter(|&c| c != STILL_ACTIVE);
            span.exited = span.exit_code.is_some();
        }
        let mut spans = std::mem::take(&mut self.spans);
        for span in &mut spans {
            // Messages can arrive after the end that they were sent before.
            span.start_ms = span.start_ms.min(wall_ms);
            span.end_ms = span.end_ms.min(wall_ms);
        }
        (spans, self.late)
    }

    /// The command line is copied into a new process shortly after it is announced.
    fn retry_command_lines(&mut self) {
        let (live, spans) = (&self.live, &mut self.spans);
        self.unnamed.retain_mut(|(pid, tries)| {
            let Some(entry) = live.get(pid) else { return false };
            let line = entry.handle.as_ref().and_then(|h| command_line(h.raw()));
            *tries += 1;
            let done = line.is_some() || *tries > 20;
            if line.is_some() {
                spans[entry.index].command_line = line;
            }
            !done
        });
    }
}

impl Live {
    fn raw(&self) -> Option<HANDLE> {
        self.handle.as_ref().map(OwnedHandle::raw)
    }

    /// Everything about the process that is measured ends now, if it has not already.
    fn settle(&mut self, span: &mut ProcessSpan, end_ms: f64) {
        let Some(history) = self.cpu.take() else { return };
        span.end_ms = end_ms.max(span.start_ms);
        if let Some(process) = self.raw() {
            read_counters(process, span);
        }
        span.cpu_samples = history.finish(span.end_ms, span.cpu_total_ms());
    }
}

fn parent_pid(process: HANDLE) -> Option<u32> {
    // SAFETY: plain-old-data struct filled in by the call; the size matches.
    unsafe {
        let mut info: PROCESS_BASIC_INFORMATION = std::mem::zeroed();
        let status = NtQueryInformationProcess(
            process,
            ProcessBasicInformation,
            (&raw mut info).cast(),
            size_of::<PROCESS_BASIC_INFORMATION>() as u32,
            std::ptr::null_mut(),
        );
        (status == 0).then_some(info.InheritedFromUniqueProcessId as u32)
    }
}

fn image_path(process: HANDLE) -> Option<String> {
    let mut buf = vec![0u16; 32 * 1024];
    let mut len = buf.len() as u32;
    // SAFETY: `len` is the capacity of `buf` in characters.
    let ok = unsafe { QueryFullProcessImageNameW(process, 0, buf.as_mut_ptr(), &mut len) };
    (ok != 0 && len > 0).then(|| {
        OsString::from_wide(&buf[..(len as usize).min(buf.len())]).to_string_lossy().into_owned()
    })
}

fn command_line(process: HANDLE) -> Option<String> {
    // The result is a UNICODE_STRING followed by its characters. `u64` elements keep
    // the buffer aligned for the struct.
    let mut buf = vec![0u64; 512];
    loop {
        let size = (buf.len() * size_of::<u64>()) as u32;
        let mut needed: u32 = 0;
        // SAFETY: the buffer is writable for `size` bytes.
        let status = unsafe {
            NtQueryInformationProcess(
                process,
                PROCESS_COMMAND_LINE_INFORMATION,
                buf.as_mut_ptr().cast(),
                size,
                &mut needed,
            )
        };
        if status != 0 {
            // Command lines are at most 64 KiB, so one retry with the right size is enough.
            if needed > size && needed <= 128 * 1024 {
                buf = vec![0u64; (needed as usize).div_ceil(size_of::<u64>())];
                continue;
            }
            return None;
        }
        // SAFETY: on success the buffer starts with an initialised UNICODE_STRING.
        let text = unsafe { &*buf.as_ptr().cast::<UNICODE_STRING>() };
        let chars = usize::from(text.Length) / 2;
        let start = (text.Buffer as usize).checked_sub(buf.as_ptr() as usize)?;
        if chars == 0 || start % 2 != 0 || start + chars * 2 > size as usize {
            return None;
        }
        // SAFETY: the range was just checked to lie inside `buf` and to be aligned.
        let wide = unsafe { std::slice::from_raw_parts(text.Buffer, chars) };
        return Some(String::from_utf16_lossy(wide));
    }
}

fn filetime_ms(t: FILETIME) -> f64 {
    ((u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime)) as f64 / 10_000.0
}

/// What the kernel notes down about a process, in ms.
struct Times {
    /// On the system clock, like `exited`.
    created: f64,
    exited: Option<f64>,
    user: f64,
    kernel: f64,
}

fn process_times(process: HANDLE) -> Option<Times> {
    // SAFETY: the structs are plain old data and only used if the call succeeds.
    let times = unsafe {
        let mut times: [FILETIME; 4] = std::mem::zeroed();
        let [created, exited, kernel, user] = &mut times;
        (GetProcessTimes(process, created, exited, kernel, user) != 0).then_some(times)
    };
    let [created, exited, kernel, user] = times?.map(filetime_ms);
    Some(Times { created, exited: Some(exited).filter(|&ms| ms > 0.0), user, kernel })
}

fn exit_code(process: HANDLE) -> Option<i32> {
    let mut code: u32 = 0;
    // SAFETY: the pointer refers to a live local.
    (unsafe { GetExitCodeProcess(process, &mut code) } != 0).then_some(code as i32)
}

/// Read the accumulated counters of a running or exited process.
fn read_counters(process: HANDLE, span: &mut ProcessSpan) {
    if let Some(times) = process_times(process) {
        span.cpu_user_ms = times.user;
        span.cpu_kernel_ms = times.kernel;
    }
    // SAFETY: every struct is plain old data, passed with its own size, and only used
    // if the call reported success.
    unsafe {
        let mut memory: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        memory.cb = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        if K32GetProcessMemoryInfo(process, &mut memory, memory.cb) != 0 {
            span.peak_rss_bytes = memory.PeakWorkingSetSize as u64;
        }
        let mut io: IO_COUNTERS = std::mem::zeroed();
        if GetProcessIoCounters(process, &mut io) != 0 {
            span.io_bytes = io.ReadTransferCount.saturating_add(io.WriteTransferCount);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::process::{Command, Stdio};

    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    use super::*;

    /// User and kernel time of this test program. Uses at least `ms` more before.
    fn cpu_after_using(ms: f64) -> f64 {
        // SAFETY: plain call, the result is always valid.
        let me = unsafe { GetCurrentProcess() };
        let own = || process_times(me).map(|times| times.user + times.kernel).unwrap();
        let enough = own() + ms;
        while own() < enough {}
        own()
    }

    /// The command and one more process, which is really this test program.
    fn command_and_me() -> (State, u32) {
        let mut state = State::default();
        // Nothing can be found out about a process with this number.
        let gone = u32::MAX - 3;
        state.on_start(gone, Moment::now(0.0));
        state.on_start(std::process::id(), Moment::now(0.0));
        (state, gone)
    }

    #[test]
    fn nothing_counts_after_the_command_exited() {
        let (mut state, command) = command_and_me();
        let used_before = cpu_after_using(50.0);
        state.on_exit(command, Moment::now(100.0));
        let used = cpu_after_using(0.0);
        cpu_after_using(100.0);
        state.sample(3_000.0);
        state.on_start(u32::MAX - 7, Moment::now(3_000.0));
        let (spans, late) = state.finish(99.0);
        assert_eq!((spans.len(), late), (2, 1));
        let counted = spans[1].cpu_total_ms();
        assert!((used_before..=used).contains(&counted), "{used_before} {counted} {used}");
        assert!(!spans[1].exited && spans[1].end_ms == 99.0 && spans[0].end_ms == 99.0);
    }

    #[test]
    fn a_process_may_end_shortly_after_the_command() {
        let (mut state, command) = command_and_me();
        state.on_exit(command, Moment::now(100.0));
        state.on_exit(std::process::id(), Moment::now(110.0));
        let (spans, _) = state.finish(100.0);
        assert!(spans[1].exited && spans[1].end_ms == 100.0);
    }

    #[test]
    fn cpu_time_is_sampled() {
        let (mut state, _) = command_and_me();
        // All of it within the first 1000 ms, as far as the samples can tell.
        let used = cpu_after_using(200.0);
        state.sample(1_000.0);
        for i in 2..1_000 {
            state.sample(f64::from(i) * 1_000.0);
        }
        state.end_run(1e6);
        let (spans, _) = state.finish(1e6);
        let first = spans[1].cpu_samples[0];
        assert!(first.0 < 1e6 && first.1 >= used - 1.0, "{:?}", spans[1].cpu_samples);
        assert!(spans[0].cpu_samples.is_empty());
    }

    #[test]
    fn late_messages_do_not_change_the_times() {
        let begun = Instant::now();
        let now = || Moment::now(1e6 + begun.elapsed().as_secs_f64() * 1000.0);
        let pause = || std::thread::sleep(Duration::from_millis(300));
        let mut command = Command::new("cmd");
        command.args(["/c", "pause"]).stdin(Stdio::piped()).stdout(Stdio::null());
        let mut child = command.spawn().unwrap();
        let started = now().ms;
        pause();
        let mut state = State::default();
        state.on_start(child.id(), now());
        // Without input there is no reason to pause any more.
        drop(child.stdin.take());
        child.wait().unwrap();
        let ended = now().ms;
        pause();
        // A reading from between the end and the message about it.
        state.sample(now().ms);
        state.on_exit(child.id(), now());
        let (spans, _) = state.finish(f64::MAX);
        let span = &spans[0];
        assert!(span.start_ms > 0.0 && span.start_ms <= started + 1.0, "{span:?} {started}");
        assert!(span.end_ms >= span.start_ms && span.end_ms <= ended + 1.0, "{span:?} {ended}");
        assert!(span.cpu_samples.iter().all(|s| s.0 <= span.end_ms + 0.1), "{span:?}");
    }

    #[test]
    fn setting_the_clock_back_does_no_harm() {
        let now = Moment::now(500.0);
        assert_eq!(now.of_event(now.clock_ms - 200.0), 300.0);
        assert_eq!(now.of_event(now.clock_ms + 3_600_000.0), 500.0);
        assert_eq!(now.of_event(now.clock_ms - 3_600_000.0), 0.0);
    }

    #[test]
    fn processes_announced_late_are_not_lost() {
        let job = Job::new().unwrap();
        let collector = Collector::start(&job, Instant::now());
        let post = |message, pid: u32| {
            let pid = pid as usize as *const OVERLAPPED;
            // SAFETY: the port is open, and the listener takes the pointer for a number.
            unsafe { PostQueuedCompletionStatus(job.port.raw(), message, JOB_KEY, pid) };
        };
        let (command, other) = (u32::MAX - 3, u32::MAX - 7);
        post(MSG_NEW_PROCESS, command);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(250));
                post(MSG_NEW_PROCESS, other);
                post(MSG_EXIT_PROCESS, command);
            });
            collector.end_run(100.0);
        });
        let (spans, late) = collector.finish(100.0);
        assert_eq!((spans.len(), late), (2, 0));
    }
}

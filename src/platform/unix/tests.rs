//! Runs real commands. Timing is only checked with generous limits, because the machine
//! may be busy.

use std::fs::{self, File};
use std::io::{ErrorKind, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::system::System;
use super::tree::ProcessSource;
use super::{read_clock, run, signals, Readers, Shared, ONE_RUN};
use crate::model::{IoMode, ProcessSpan, RawRunOutcome, RunOptions, StreamKind};
use crate::stream::{OutputHandler, RecordedOutput};

const MODES: [IoMode; 2] = [IoMode::Pipe, IoMode::Pty];

/// Keeps other tests from starting processes meanwhile. A process started at the wrong
/// moment would inherit descriptors that are not marked close-on-exec yet.
pub(super) fn no_other_run() -> MutexGuard<'static, ()> {
    ONE_RUN.lock().unwrap_or_else(|e| e.into_inner())
}

fn options(command: &[&str], mode: IoMode) -> RunOptions {
    RunOptions {
        command: command.iter().map(|a| a.to_string()).collect(),
        mode,
        gutter: true,
        color: false,
        ascii: false,
        summary_only: true,
        amber_ms: 500.0,
        red_ms: 2000.0,
        term_cols: 90,
        term_rows: 33,
        max_recorded_lines: 50_000,
        output_to_stderr: false,
        null_stdin: true,
    }
}

fn shell(script: &str, mode: IoMode) -> RawRunOutcome {
    let outcome = run(&options(&["sh", "-c", script], mode)).unwrap();
    assert_eq!(outcome.io_mode, mode, "{:?}", outcome.warnings);
    outcome
}

fn texts(outcome: &RawRunOutcome) -> Vec<&str> {
    outcome.lines.iter().map(|l| l.text.as_str()).collect()
}

fn by_command_line<'a>(outcome: &'a RawRunOutcome, line: &str) -> &'a ProcessSpan {
    let found = outcome.processes.iter().find(|p| p.command_line.as_deref() == Some(line));
    found.unwrap_or_else(|| panic!("no {line:?} in {:#?}", outcome.processes))
}

/// A directory that is deleted at the end of the test.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("lagtree-{name}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn file(&self, name: &str, content: &[u8], mode: u32) -> String {
        // Nobody can execute a file that another new process still has open for writing.
        let _quiet = no_other_run();
        let path = self.0.join(name);
        fs::write(&path, content).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        path.to_str().unwrap().to_string()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn kill(pid: u32, signal: libc::c_int) -> bool {
    // SAFETY: only used for processes the tests started.
    unsafe { libc::kill(pid as libc::pid_t, signal) == 0 }
}

/// Send SIGTERM to this process once `marker` exists, which proves that a run is going on
/// and the signal will not end the tests.
fn terminate_when_ready(marker: &Path, times: u32) -> JoinHandle<()> {
    let marker = marker.to_path_buf();
    std::thread::spawn(move || {
        let start = Instant::now();
        while !marker.exists() {
            assert!(start.elapsed() < Duration::from_secs(20), "the command did not start");
            std::thread::sleep(Duration::from_millis(10));
        }
        for sent in 0..times {
            // Signals of the same kind count as one while they are pending.
            while signals::interrupts() < sent {
                assert!(start.elapsed() < Duration::from_secs(20), "a signal got lost");
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(kill(std::process::id(), libc::SIGTERM));
        }
    })
}

#[test]
fn exit_code_wall_time_and_child() {
    for mode in MODES {
        let o = shell("sleep 0.2; exit 42", mode);
        assert_eq!((o.exit_code, o.interrupted), (42, false));
        assert!((190.0..20_000.0).contains(&o.wall_ms), "{}", o.wall_ms);
        let root = &o.processes[0];
        assert_eq!((root.id, root.exited, root.exit_code), (1, true, Some(42)));
        assert_eq!((root.start_ms, root.end_ms), (0.0, o.wall_ms));
        assert!(root.peak_rss_bytes > 50_000, "{root:?}");
        let sleep = by_command_line(&o, "sleep 0.2");
        assert_eq!((sleep.name.as_str(), sleep.parent_id), ("sleep", Some(1)));
        assert!(sleep.exited && sleep.exe_path.starts_with('/'), "{sleep:?}");
        assert!(sleep.duration_ms() > 100.0, "{sleep:?}");
    }
}

#[test]
fn commands_that_end_at_once_are_recorded() {
    for mode in MODES {
        for _ in 0..5 {
            let o = run(&options(&["true"], mode)).unwrap();
            assert_eq!((o.exit_code, o.processes.len()), (0, 1));
            let root = &o.processes[0];
            assert!(root.exited && root.peak_rss_bytes > 50_000, "{root:?}");
            assert_eq!(root.name, "true");
        }
    }
}

#[test]
fn nested_shells_form_a_tree() {
    let o = shell("sh -c 'sleep 0.3; :'; :", IoMode::Pipe);
    let sleep = by_command_line(&o, "sleep 0.3");
    let inner = o.processes.iter().find(|p| Some(p.id) == sleep.parent_id).unwrap();
    assert!(inner.command_line.as_ref().unwrap().ends_with("sh -c \"sleep 0.3; :\""));
    assert_eq!((inner.parent_id, inner.ppid), (Some(1), o.processes[0].pid));
    assert_eq!(sleep.ppid, inner.pid);
}

#[test]
fn later_processes_start_later() {
    let o = shell("sleep 0.3; sleep 0.2; :", IoMode::Pipe);
    let second = by_command_line(&o, "sleep 0.2");
    assert!(second.start_ms > 250.0 && second.start_ms < o.wall_ms, "{second:?}");
    assert!(second.start_ms >= by_command_line(&o, "sleep 0.3").start_ms);
}

#[test]
fn exec_is_followed() {
    let o = shell("sleep 0.1; exec sleep 0.3", IoMode::Pipe);
    let root = &o.processes[0];
    assert_eq!((root.name.as_str(), root.command_line.as_deref()), ("sleep", Some("sleep 0.3")));
}

#[test]
fn pipes_keep_streams_apart() {
    let o = shell("echo out; echo err >&2; test -t 1 || echo no terminal", IoMode::Pipe);
    let on = |kind| -> Vec<&str> {
        o.lines.iter().filter(|l| l.stream == kind).map(|l| l.text.as_str()).collect()
    };
    assert_eq!(on(StreamKind::Stdout), ["out", "no terminal"]);
    assert_eq!(on(StreamKind::Stderr), ["err"]);
}

#[test]
fn pty_is_a_controlling_terminal_of_the_right_size() {
    let o = shell("test -t 1 && test -t 2 && stty size </dev/tty", IoMode::Pty);
    assert_eq!((o.exit_code, texts(&o)), (0, vec!["33 90"]));
    assert_eq!(o.lines[0].stream, StreamKind::Pty);
}

#[test]
fn no_output_is_lost() {
    let script = "i=0; while [ $i -lt 3000 ]; do echo \"line $i\"; i=$((i+1)); done; exit 3";
    for mode in MODES {
        let o = shell(script, mode);
        assert_eq!(o.exit_code, 3);
        assert_eq!((o.lines.len(), o.lines[2999].text.as_str()), (3000, "line 2999"));
        assert!(o.total_cpu_ms.unwrap_or(0.0) + o.processes[0].cpu_total_ms() > 0.0);
    }
}

/// Takes its time with the first chunk.
struct SlowHandler {
    go_on: Receiver<()>,
    seen: Arc<Mutex<Vec<u8>>>,
}

impl OutputHandler for SlowHandler {
    fn on_bytes(&mut self, _stream: StreamKind, _now_ms: f64, chunk: &[u8]) {
        self.seen.lock().unwrap().extend_from_slice(chunk);
        let _ = self.go_on.recv();
    }

    fn on_tick(&mut self, _now_ms: f64, _active: &dyn Fn() -> String) {}

    fn finish(&mut self, _now_ms: f64) {}

    fn take_output(&mut self) -> RecordedOutput {
        RecordedOutput::default()
    }
}

#[test]
fn slow_display_does_not_lose_the_end_of_the_output() {
    let _quiet = no_other_run();
    let (theirs, ours) = UnixStream::pair().unwrap();
    let mut command = File::from(OwnedFd::from(theirs));
    let (release, go_on) = mpsc::channel();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let shared = Arc::new(Shared {
        handler: Mutex::new(Box::new(SlowHandler { go_on, seen: Arc::clone(&seen) })),
        start: Instant::now(),
        open_readers: AtomicUsize::new(1),
        last_output: AtomicU64::new(0),
    });
    let mut readers = Readers::prepare().unwrap();
    command.write_all(b"first ").unwrap();
    readers.start(&shared, File::from(OwnedFd::from(ours)), StreamKind::Stdout, None);
    while seen.lock().unwrap().is_empty() {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(shared.idle_handler().is_none(), "the handler is busy");
    command.write_all(b"last").unwrap();
    // The writer stays open, like that of a process left running.
    let stopping = std::thread::spawn(move || readers.stop());
    std::thread::sleep(Duration::from_millis(20));
    drop(release);
    stopping.join().unwrap();
    assert_eq!(*seen.lock().unwrap(), b"first last");
    assert!(shared.readers_done());
}

#[test]
fn terminal_can_be_reopened() {
    // For a moment nothing but lagtree holds the terminal open.
    let o = shell("exec >/dev/null 2>&1; sleep 0.2; echo back >/dev/tty", IoMode::Pty);
    assert_eq!((o.exit_code, texts(&o)), (0, vec!["back"]));
}

#[test]
fn empty_stdin_ends_at_once() {
    for mode in MODES {
        let o = run(&options(&["cat"], mode)).unwrap();
        assert_eq!((o.exit_code, o.lines.len()), (0, 0));
    }
}

#[test]
fn death_by_signal() {
    for mode in MODES {
        let o = shell("kill -KILL $$", mode);
        assert_eq!((o.exit_code, o.interrupted), (137, false));
        assert_eq!(o.processes[0].exit_code, Some(137));
    }
}

#[test]
fn background_process_stays_alive() {
    // The second variant also keeps the output open.
    for redirect in [">/dev/null 2>&1", ""] {
        let began = Instant::now();
        let script = format!("trap '' HUP; sleep 30 {redirect} & sleep 0.3; echo done; exit 5");
        for mode in MODES {
            let o = shell(&script, mode);
            let sleep = by_command_line(&o, "sleep 30");
            assert!(kill(sleep.pid, libc::SIGKILL), "should still be running");
            assert_eq!((sleep.exited, sleep.exit_code, sleep.end_ms), (false, None, o.wall_ms));
            assert_eq!((o.exit_code, texts(&o)), (5, vec!["done"]));
            let warning = "1 background process was still running when the command finished";
            assert!(o.warnings.iter().any(|w| w == warning), "{:?}", o.warnings);
        }
        assert!(began.elapsed() < Duration::from_secs(25));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn orphans_are_adopted_and_collected() {
    let o = shell("(sleep 0.3 &); sleep 1", IoMode::Pipe);
    let orphan = by_command_line(&o, "sleep 0.3");
    assert_eq!((orphan.exited, orphan.exit_code), (true, Some(0)));
    assert!(orphan.end_ms < o.wall_ms);

    let _quiet = no_other_run();
    let mut adopts: libc::c_int = -1;
    // SAFETY: writes one int.
    unsafe { libc::prctl(libc::PR_GET_CHILD_SUBREAPER, &raw mut adopts) };
    assert_eq!(adopts, 0, "the setting is restored");
}

#[test]
fn signals_are_passed_on() {
    for mode in MODES {
        let dir = TempDir::new("signal");
        let marker = dir.0.join("ready");
        let sender = terminate_when_ready(&marker, 1);
        let script = format!("echo > '{}'; exec sleep 30", marker.display());
        let o = shell(&script, mode);
        sender.join().unwrap();
        assert_eq!((o.exit_code, o.interrupted), (143, true));
    }
}

#[test]
fn insisting_kills_the_whole_tree() {
    for mode in MODES {
        let dir = TempDir::new("insist");
        let marker = dir.0.join("ready");
        let sender = terminate_when_ready(&marker, 3);
        let script = format!("trap '' TERM; echo > '{}'; sleep 30; sleep 30", marker.display());
        let o = shell(&script, mode);
        sender.join().unwrap();
        assert_eq!((o.exit_code, o.interrupted), (137, true));
        assert!(o.processes.len() > 1 && o.processes.iter().all(|p| p.exited), "{o:#?}");
    }
}

#[test]
fn start_errors() {
    let dir = TempDir::new("errors");
    let plain = dir.file("plain", b"echo hi\n", 0o644);
    let broken = dir.file("broken", b"\x7fELF\0\0\0\0not really a program", 0o755);
    let lost = dir.file("lost", b"#!/no/such/interpreter -x\n", 0o755);
    let folder = dir.0.to_str().unwrap();
    for mode in MODES {
        for (command, kind, message) in [
            (
                "surely-not-a-command",
                ErrorKind::NotFound,
                "command not found: surely-not-a-command",
            ),
            ("./not/there", ErrorKind::NotFound, "command not found: ./not/there"),
            (&lost, ErrorKind::NotFound, "its interpreter /no/such/interpreter does not exist"),
            (&plain, ErrorKind::PermissionDenied, "plain is not executable"),
            (folder, ErrorKind::PermissionDenied, "is a directory"),
            (&broken, ErrorKind::PermissionDenied, "is not a program this system can run"),
        ] {
            let e = run(&options(&[command, "arg"], mode)).unwrap_err();
            assert_eq!(e.kind(), kind, "{e}");
            assert!(e.to_string().contains(message), "{e}");
        }
    }
}

#[test]
fn script_without_interpreter_line_runs_in_the_shell() {
    let dir = TempDir::new("script");
    let script = dir.file("script", b"echo \"$1\"\nexit 7\n", 0o755);
    for mode in MODES {
        let o = run(&options(&[&script, "a b"], mode)).unwrap();
        assert_eq!((o.exit_code, texts(&o)), (7, vec!["a b"]));
    }
}

/// Catches wrong struct layouts and units by looking at a process we know: ourselves.
#[test]
fn sampling_this_process() {
    let _quiet = no_other_run();
    let mut system = System::prepare();
    // Enough CPU time to be visible in every unit.
    let cpu_time = || read_clock(libc::CLOCK_THREAD_CPUTIME_ID).unwrap();
    while cpu_time() < Duration::from_millis(60) {}
    system.set_root(0, Instant::now(), false);
    let pid = std::process::id();
    let process_time = || read_clock(libc::CLOCK_PROCESS_CPUTIME_ID).unwrap().as_secs_f64() * 1e3;
    let cpu_before = process_time();
    let sample = system.sample(pid, None).unwrap();
    let cpu_after = process_time();
    assert!(!sample.exited && sample.image.is_some());
    // SAFETY: plain query.
    assert_eq!(sample.ppid, unsafe { libc::getppid() } as u32);
    let cpu_ms = sample.cpu_user_ms + sample.cpu_kernel_ms;
    // Apple Silicon counts in units of 125/3 ns, which is easy to get wrong.
    assert!((cpu_before / 2.0 - 10.0..cpu_after * 2.0 + 10.0).contains(&cpu_ms), "{sample:?}");
    assert!((1 << 20..1u64 << 36).contains(&sample.rss_bytes), "{sample:?}");
    let started_ago = -sample.start_ms.unwrap();
    assert!((40.0..3_600_000.0).contains(&started_ago), "{sample:?}");
    assert!(sample.io_bytes.is_some());

    let description = system.describe(pid);
    let exe = std::env::current_exe().unwrap();
    assert_eq!(Path::new(&description.exe_path).file_name(), exe.file_name());
    assert_eq!(description.args, std::env::args().collect::<Vec<_>>());
    assert_eq!(system.sample(u32::MAX >> 1, None), None);
}

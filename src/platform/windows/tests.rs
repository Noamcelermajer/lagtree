//! Runs real programs that every Windows has.

use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

use super::*;
use crate::model::ProcessSpan;
use crate::stream::RecordedOutput;

/// Interrupts are counted for the whole process, so runs must not overlap.
static SERIAL: Mutex<()> = Mutex::new(());

pub(in crate::platform) fn no_other_run() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn options(mode: IoMode, command: &[&str]) -> RunOptions {
    RunOptions {
        command: command.iter().map(|s| s.to_string()).collect(),
        mode,
        gutter: true,
        color: false,
        ascii: false,
        summary_only: true,
        amber_ms: 500.0,
        red_ms: 2000.0,
        term_cols: 100,
        term_rows: 30,
        max_recorded_lines: 1000,
        output_to_stderr: false,
        null_stdin: true,
    }
}

fn run_ok(mode: IoMode, command: &[&str]) -> RawRunOutcome {
    let _quiet = no_other_run();
    run(&options(mode, command)).unwrap()
}

fn error(command: &[&str]) -> io::Error {
    let _quiet = no_other_run();
    match run(&options(IoMode::Pipe, command)) {
        Ok(_) => panic!("{command:?} was started"),
        Err(e) => e,
    }
}

fn system32(name: &str) -> String {
    format!(r"{}\System32\{name}", std::env::var("SystemRoot").unwrap())
}

fn texts(outcome: &RawRunOutcome) -> Vec<&str> {
    outcome.lines.iter().map(|l| l.text.trim_end()).collect()
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("lagtree-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn file(&self, name: &str, content: &str) -> String {
        let path = self.0.join(name);
        std::fs::write(&path, content).unwrap();
        path.to_string_lossy().into_owned()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn exit_codes_are_passed_on() {
    for mode in [IoMode::Pipe, IoMode::Pty] {
        assert_eq!(run_ok(mode, &["cmd", "/c", "exit 0"]).exit_code, 0);
        assert_eq!(run_ok(mode, &["cmd", "/c", "exit 42"]).exit_code, 42);
        // An access violation, 0xC0000005.
        let crashed = run_ok(mode, &["cmd", "/c", "exit -1073741819"]);
        assert_eq!(crashed.exit_code as u32, 0xC000_0005);
        assert!(!crashed.interrupted);
    }
}

#[test]
fn output_is_recorded_in_both_modes() {
    for mode in [IoMode::Pipe, IoMode::Pty] {
        let outcome = run_ok(mode, &["cmd", "/c", "echo one& echo two& echo three"]);
        assert_eq!(texts(&outcome), ["one", "two", "three"]);
        assert_eq!(outcome.io_mode, mode);
        assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
    }
}

#[test]
fn one_pipe_keeps_the_order() {
    let _quiet = no_other_run();
    let script = "for /l %i in (1,1,100) do @(echo out %i& echo err %i>&2)";
    let options = options(IoMode::Pipe, &["cmd", "/c", script]);
    let outcome = run_with(&options, true, |mode| make_handler(&options, mode)).unwrap();
    let expected: Vec<String> =
        (1..=100).flat_map(|i| [format!("out {i}"), format!("err {i}")]).collect();
    assert_eq!(texts(&outcome), expected);
    assert!(outcome.lines.iter().all(|l| l.stream == StreamKind::Stdout));
}

#[test]
fn short_lived_children_are_all_captured() {
    let outcome = run_ok(IoMode::Pipe, &["cmd", "/c", "for /l %i in (1,1,20) do @cmd /c exit %i"]);
    let (root, children) = outcome.processes.split_first().unwrap();
    assert_eq!(children.len(), 20);
    for (i, child) in children.iter().enumerate() {
        assert_eq!(child.parent_id, Some(root.id));
        assert_eq!(child.exit_code, Some(i as i32 + 1));
        assert!(child.exited && child.start_ms <= child.end_ms);
    }
    assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
}

#[test]
fn tree_shows_who_started_whom() {
    let outcome = run_ok(IoMode::Pty, &["cmd", "/c", "cmd", "/c", "cmd", "/c", "exit 3"]);
    assert_eq!(outcome.exit_code, 3);
    let chain: Vec<&ProcessSpan> = outcome.processes.iter().collect();
    assert_eq!(chain.len(), 3);
    assert_eq!(chain[0].parent_id, None);
    assert_eq!(chain[1].parent_id, Some(chain[0].id));
    assert_eq!(chain[2].parent_id, Some(chain[1].id));
    assert!(chain.iter().all(|p| p.name.eq_ignore_ascii_case("cmd.exe")));
}

#[test]
fn background_process_does_not_hold_up_the_end() {
    for mode in [IoMode::Pipe, IoMode::Pty] {
        let _quiet = no_other_run();
        let begun = Instant::now();
        // Runs for about 7 seconds and keeps the output open.
        let command = ["cmd", "/c", "start /b ping -n 8 127.0.0.1 & echo done"];
        let outcome = run(&options(mode, &command)).unwrap();
        assert!(begun.elapsed() < Duration::from_secs(6), "{mode:?}: {:?}", begun.elapsed());
        assert!(texts(&outcome).contains(&"done"));
        assert_eq!(outcome.exit_code, 0);
        assert_eq!(outcome.warnings.len(), 1);
        let warning = &outcome.warnings[0];
        assert!(warning.starts_with("1 background process was still running"));
        assert_eq!(warning.contains("later output is not shown"), mode == IoMode::Pipe);
        assert_eq!(warning.contains("pseudo console was closed"), mode == IoMode::Pty);
        assert!(outcome.processes.iter().all(|p| p.end_ms <= outcome.wall_ms));
        assert_eq!(outcome.processes.iter().filter(|p| !p.exited).count(), 1);
    }
}

#[test]
fn input_ends_when_there_is_none() {
    for mode in [IoMode::Pipe, IoMode::Pty] {
        // Reads everything before it does something. The full path, because Git brings a
        // `sort` of its own that waits for Ctrl+D.
        assert_eq!(run_ok(mode, &[&system32("sort.exe")]).exit_code, 0);
    }
}

/// Interrupts the command when it writes something.
struct InterruptOnce(bool);

impl OutputHandler for InterruptOnce {
    fn on_bytes(&mut self, _stream: StreamKind, _now_ms: f64, _chunk: &[u8]) {
        if !std::mem::replace(&mut self.0, true) {
            count_interrupt();
        }
    }

    fn on_tick(&mut self, _now_ms: f64, _active: &dyn Fn() -> String) {}

    fn finish(&mut self, _now_ms: f64) {}

    fn take_output(&mut self) -> RecordedOutput {
        RecordedOutput::default()
    }
}

#[test]
fn background_processes_survive_an_interrupt() {
    let _quiet = no_other_run();
    let dir = TempDir::new("survivor");
    let marker = dir.0.join("survived");
    dir.file("later.cmd", "@ping -n 4 127.0.0.1 >nul\r\n@echo y> \"%~dp0survived\"\r\n");
    let script = "@echo x\r\n@start /b cmd /c \"%~dp0later.cmd\" >nul 2>&1\r\n\
                  @ping -n 2 127.0.0.1 >nul\r\n@exit 5\r\n";
    let options = options(IoMode::Pipe, &[&dir.file("main.cmd", script)]);
    let outcome = run_with(&options, false, |_| Box::new(InterruptOnce(false))).unwrap();
    assert!(!marker.exists(), "the background process ended too early to tell");
    assert_eq!((outcome.exit_code, outcome.interrupted), (5, true));
    assert!(outcome.warnings[0].contains("still running"), "{:?}", outcome.warnings);
    let begun = Instant::now();
    while !marker.exists() {
        assert!(begun.elapsed() < Duration::from_secs(20), "the background process was ended");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn insisting_ends_a_command_and_its_children() {
    for mode in [IoMode::Pipe, IoMode::Pty] {
        let _quiet = no_other_run();
        let done = Arc::new(AtomicU32::new(0));
        let user = {
            let done = Arc::clone(&done);
            std::thread::spawn(move || {
                while done.load(Ordering::SeqCst) == 0 {
                    std::thread::sleep(Duration::from_millis(100));
                    count_interrupt();
                }
            })
        };
        let begun = Instant::now();
        let outcome = run(&options(mode, &["cmd", "/c", "ping -n 30 127.0.0.1"])).unwrap();
        done.store(1, Ordering::SeqCst);
        user.join().unwrap();
        assert!(begun.elapsed() < Duration::from_secs(10));
        assert!(outcome.interrupted);
        assert_eq!(outcome.exit_code, 130);
        assert!(outcome.processes.iter().all(|p| p.exited));
        assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
    }
}

#[test]
fn start_errors_have_the_right_kind() {
    let dir = TempDir::new("errors");
    assert_eq!(error(&["lagtree-no-such-command"]).kind(), io::ErrorKind::NotFound);
    assert_eq!(error(&[&dir.0.to_string_lossy()]).kind(), io::ErrorKind::NotFound);
    let broken = error(&[&dir.file("broken.exe", "this is not a program")]);
    assert_eq!(broken.kind(), io::ErrorKind::PermissionDenied);
    assert!(broken.to_string().contains("broken.exe"));
    let long = "x".repeat(40_000);
    assert_eq!(error(&["cmd", "/c", &long]).kind(), io::ErrorKind::InvalidInput);
}

#[test]
fn batch_file_arguments_are_not_executed() {
    let dir = TempDir::new("bätch dir");
    let script = dir.file("show args.cmd", "@echo off\r\necho first=%1\r\necho second=%~2\r\n");
    for arg in ["&echo PWNED", "\"&echo PWNED", "a\"&echo PWNED&\"b", "|echo PWNED", "^&echo PWNED"]
    {
        let outcome = run_ok(IoMode::Pipe, &[&script, arg, "two words"]);
        assert!(!texts(&outcome).contains(&"PWNED"), "{arg}: {:?}", texts(&outcome));
        assert_eq!(outcome.exit_code, 0);
    }
    let outcome = run_ok(IoMode::Pipe, &[&script, "%OS%", "(a) b=c; 100%"]);
    assert_eq!(texts(&outcome), ["first=\"%OS%\"", "second=(a) b=c; 100%"]);
}

#[test]
fn long_paths_can_be_started() {
    let dir = TempDir::new("long");
    let mut deep = PathBuf::from(format!(r"\\?\{}", dir.0.display()));
    (0..5).for_each(|_| deep.push("d".repeat(60)));
    std::fs::create_dir_all(&deep).unwrap();
    let exe = deep.join("whoami.exe");
    std::fs::copy(system32("whoami.exe"), &exe).unwrap();
    let plain = exe.to_string_lossy().trim_start_matches(r"\\?\").to_string();
    assert!(plain.len() > 260);
    assert_eq!(run_ok(IoMode::Pipe, &[&plain]).exit_code, 0);
    let _ = std::fs::remove_dir_all(format!(r"\\?\{}", dir.0.display()));
}

/// Stands for a terminal that is paused, or whose reader has left.
#[derive(Default)]
struct Trouble {
    /// Showing anything takes until this file exists, and a second longer.
    paused_until: Option<PathBuf>,
    gone: Option<StreamKind>,
}

impl Trouble {
    fn wait(&mut self) {
        let Some(file) = self.paused_until.take() else { return };
        let begun = Instant::now();
        while !file.exists() && begun.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

impl OutputHandler for Trouble {
    fn on_bytes(&mut self, _stream: StreamKind, _now_ms: f64, _chunk: &[u8]) {
        self.wait();
    }

    fn on_tick(&mut self, _now_ms: f64, _active: &dyn Fn() -> String) {
        self.wait();
    }

    fn finish(&mut self, _now_ms: f64) {}

    fn reader_gone(&self, stream: StreamKind) -> bool {
        self.gone == Some(stream)
    }

    fn take_output(&mut self) -> RecordedOutput {
        RecordedOutput::default()
    }
}

#[test]
fn a_paused_terminal_does_not_make_the_command_look_slower() {
    for mode in [IoMode::Pipe, IoMode::Pty] {
        let _quiet = no_other_run();
        let dir = TempDir::new("paused");
        let marker = dir.0.join("done");
        let script = format!("echo x& ping -n 2 127.0.0.1 >nul& echo y> {}", marker.display());
        let trouble = Trouble { paused_until: Some(marker), ..Trouble::default() };
        let begun = Instant::now();
        let options = options(mode, &["cmd", "/c", &script]);
        let outcome = run_with(&options, false, |_| Box::new(trouble)).unwrap();
        let hidden_ms = begun.elapsed().as_secs_f64() * 1000.0 - outcome.wall_ms;
        assert!(hidden_ms > 500.0, "{mode:?}: the pause was measured, {hidden_ms}");
    }
}

/// It is closed at the first output, which comes from the console itself. So the command is
/// still starting then and sometimes misses it.
#[test]
fn closing_the_pseudo_console_ends_a_command_nobody_reads() {
    let _quiet = no_other_run();
    let trouble = Trouble { gone: Some(StreamKind::Pty), ..Trouble::default() };
    let begun = Instant::now();
    let options = options(IoMode::Pty, &["ping", "-n", "30", "127.0.0.1"]);
    let outcome = run_with(&options, false, |_| Box::new(trouble)).unwrap();
    assert!(begun.elapsed() < Duration::from_secs(15));
    assert!(outcome.exit_code != 0 && !outcome.interrupted);
}

#[test]
fn a_pipe_nobody_reads_is_closed() {
    let (read, write) = pipe().unwrap();
    let trouble = Trouble { gone: Some(StreamKind::Stdout), ..Trouble::default() };
    let pump = Pump::start(Instant::now(), Box::new(trouble), no_display());
    spawn_reader(pump.inlet(StreamKind::Stdout), read);
    let begun = Instant::now();
    while console::write_all(&write, b"x").is_ok() {
        assert!(begun.elapsed() < Duration::from_secs(20), "the writer never finds out");
    }
    assert!(pump.reader_gone(StreamKind::Stdout));
}

fn no_display() -> Display {
    let running = Collector::start(&Job::new().unwrap(), Instant::now()).running();
    Display { opts: options(IoMode::Pipe, &[]), running, pty: None }
}

#[test]
fn batch_files_are_recognised_by_any_name() {
    let dir = TempDir::new("batch-names");
    let script = dir.file("show.cmd", "@echo off\r\necho first=%1\r\n");
    for odd in ["", ".", " ", ". .", r"\x\..", r"\."] {
        let name = format!("{script}{odd}");
        let outcome = run_ok(IoMode::Pipe, &[&name, "a&echo PWNED"]);
        assert_eq!(texts(&outcome), ["first=\"a&echo PWNED\""], "{name:?}");
    }
}

#[test]
fn ordinary_programs_keep_their_name() {
    let target = process::build_target(&[r"C:\Windows\.\System32\cmd.exe".to_string()]).unwrap();
    assert_eq!(target.command_line, r#""C:\Windows\.\System32\cmd.exe""#);
}

#[test]
fn shell_commands_get_a_hint() {
    assert!(error(&["assoc", ".txt"]).to_string().ends_with("/c \"assoc .txt\""));
    assert!(error(&["whoami /all"]).to_string().ends_with(" lagtree -- whoami /all"));
}

#[test]
fn code_page_stays_set_in_the_pseudo_console() {
    let (console, _input, output) = PseudoConsole::open(80, 24).unwrap();
    // On a busy machine this takes longer than a user should have to wait for it.
    console.set_code_page(65001, 60_000).unwrap();
    let chcp = ["cmd", "/c", "chcp"].map(String::from);
    let target = process::build_target(&chcp).unwrap();
    let process = Suspended::create(&target, console.attributes().unwrap(), None).unwrap();
    process::watch_exit(Arc::new(process.launch(None).unwrap())).recv().unwrap();
    console.close_in_background();

    let handler = make_handler(&options(IoMode::Pty, &[]), IoMode::Pty);
    let pump = Pump::start(Instant::now(), handler, no_display());
    spawn_reader(pump.inlet(StreamKind::Pty), output);
    let begun = Instant::now();
    while !pump.inlets_closed() {
        assert!(begun.elapsed() < Duration::from_secs(20), "the output never ends");
        std::thread::sleep(Duration::from_millis(2));
    }
    let lines = pump.finish(&mut || false).unwrap().lines;
    assert!(lines.iter().any(|l| l.text.contains("65001")), "{lines:?}");
}

#[test]
fn warning_tells_which_processes_ended_with_the_console() {
    assert_eq!(closed_with_console(1, 1), "");
    assert_eq!(closed_with_console(1, 0), " and ended when its pseudo console was closed");
    assert_eq!(closed_with_console(3, 0), " and ended when their pseudo console was closed");
    assert!(closed_with_console(3, 1).starts_with(" and 2 of them ended"));
}

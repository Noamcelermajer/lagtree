//! Runs real programs that every Windows has.

use super::*;
use crate::model::ProcessSpan;

/// Interrupts are counted for the whole process, so runs must not overlap.
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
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
    let _serial = serial();
    run(&options(mode, command)).unwrap()
}

fn error(command: &[&str]) -> io::Error {
    let _serial = serial();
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
        let begun = Instant::now();
        // Runs for about 7 seconds and keeps the output open.
        let outcome = run_ok(mode, &["cmd", "/c", "start /b ping -n 8 127.0.0.1 & echo done"]);
        assert!(begun.elapsed() < Duration::from_secs(6), "{mode:?}: {:?}", begun.elapsed());
        assert!(texts(&outcome).contains(&"done"));
        assert_eq!(outcome.exit_code, 0);
        assert_eq!(outcome.warnings.len(), 1);
        assert!(outcome.warnings[0].starts_with("1 background process was still running"));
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

#[test]
fn insisting_ends_a_command_and_its_children() {
    for mode in [IoMode::Pipe, IoMode::Pty] {
        let _serial = serial();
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

#[test]
fn warning_tells_what_happened_to_background_processes() {
    assert_eq!(
        left_running_warning(1, 1),
        "1 background process was still running when the command finished"
    );
    assert_eq!(
        left_running_warning(1, 0),
        "1 background process was still running when the command finished and ended when its \
         pseudo console was closed"
    );
    assert!(left_running_warning(3, 1)
        .ends_with("and 2 of them ended when its pseudo console was closed"));
}

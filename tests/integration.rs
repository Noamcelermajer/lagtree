//! End-to-end tests that run the real `lagtree` binary on real process trees.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use serde_json::Value;

/// A private cache directory and working directory, removed afterwards.
struct Sandbox {
    dir: PathBuf,
}

impl Sandbox {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("lagtree-it-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("work")).expect("create sandbox");
        Self { dir }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    fn work(&self) -> PathBuf {
        self.path("work")
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_lagtree"));
        c.args(args)
            .current_dir(self.work())
            .env("LAGTREE_CACHE_DIR", self.path("cache"))
            .stdin(Stdio::null());
        for var in ["NO_COLOR", "CLICOLOR", "CLICOLOR_FORCE", "FORCE_COLOR"] {
            c.env_remove(var);
        }
        c
    }

    fn lagtree(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("run lagtree")
    }

    /// `lagtree <flags> -- workload <args>`
    fn profile(&self, flags: &[&str], workload_args: &[&str]) -> Output {
        let exe = workload().to_str().expect("utf-8 path").to_string();
        let mut args = flags.to_vec();
        args.push("--");
        args.push(&exe);
        args.extend_from_slice(workload_args);
        self.lagtree(&args)
    }

    fn profile_json(&self, flags: &[&str], workload_args: &[&str]) -> (Output, Value) {
        let mut all = vec!["--json"];
        all.extend_from_slice(flags);
        let out = self.profile(&all, workload_args);
        let json = json(&out);
        (out, json)
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Path of `examples/workload.rs`, built on demand when only this test is compiled.
fn workload() -> &'static Path {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        let bin = Path::new(env!("CARGO_BIN_EXE_lagtree"));
        let exe = bin
            .parent()
            .expect("target directory")
            .join("examples")
            .join(format!("workload{}", std::env::consts::EXE_SUFFIX));
        if !exe.exists() {
            let mut build = Command::new(env!("CARGO"));
            build.args(["build", "--example", "workload"]);
            if !cfg!(debug_assertions) {
                build.arg("--release");
            }
            let status = build.current_dir(env!("CARGO_MANIFEST_DIR")).status();
            assert!(status.is_ok_and(|s| s.success()), "cannot build the workload example");
        }
        exe
    })
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn json(o: &Output) -> Value {
    serde_json::from_slice(&o.stdout).unwrap_or_else(|e| {
        panic!("stdout is not JSON: {e}\nstdout: {}\nstderr: {}", stdout(o), stderr(o))
    })
}

fn processes(trace: &Value) -> &Vec<Value> {
    trace["processes"].as_array().expect("processes")
}

fn workload_processes(trace: &Value) -> usize {
    let named =
        |p: &&Value| p["name"].as_str().is_some_and(|n| n.trim_end_matches(".exe") == "workload");
    processes(trace).iter().filter(named).count()
}

/// Minimal well-formedness check: balanced tags, quoted attributes, known entities.
fn assert_well_formed_xml(xml: &str) {
    let mut open: Vec<String> = Vec::new();
    let mut rest = xml.trim_start_matches('\u{feff}').trim();
    assert!(rest.starts_with('<'), "does not start with a tag");
    while let Some(lt) = rest.find('<') {
        let text = &rest[..lt];
        assert!(!text.contains('>'), "stray '>' in {text:?}");
        for (i, _) in text.match_indices('&') {
            let entity = text[i..].split(';').next().unwrap_or_default();
            let known = ["&amp", "&lt", "&gt", "&quot", "&apos"].contains(&entity);
            assert!(known || entity.starts_with("&#"), "bad entity {entity:?}");
        }
        rest = &rest[lt + 1..];
        if let Some(r) = rest.strip_prefix("!--") {
            rest = &r[r.find("-->").expect("comment end") + 3..];
            continue;
        }
        let gt = rest.find('>').expect("tag end");
        let tag = &rest[..gt];
        rest = &rest[gt + 1..];
        if tag.starts_with(['?', '!']) {
            continue;
        }
        assert_eq!(tag.matches('"').count() % 2, 0, "unbalanced quotes in <{tag}>");
        if let Some(name) = tag.strip_prefix('/') {
            assert_eq!(open.pop().as_deref(), Some(name.trim()), "mismatched </{name}>");
        } else if !tag.ends_with('/') {
            open.push(tag.split_whitespace().next().unwrap_or_default().to_string());
        }
    }
    assert!(open.is_empty(), "unclosed tags: {open:?}");
}

#[test]
fn preserves_exit_codes() {
    let s = Sandbox::new("exit");
    for mode in ["--pipe", "--pty"] {
        for code in [0, 1, 42, 255] {
            let out = s.profile(&[mode], &["exit", &code.to_string()]);
            assert_eq!(out.status.code(), Some(code), "{mode}: {}", stderr(&out));
        }
    }
}

#[test]
fn records_nested_processes_with_their_parents() {
    let s = Sandbox::new("chain");
    let (_, trace) = s.profile_json(&["--pipe"], &["chain", "4", "300"]);
    assert_eq!(workload_processes(&trace), 5, "{trace:#}");
    // Every process hangs below the one started before it.
    let mut chain: Vec<&Value> = processes(&trace)
        .iter()
        .filter(|p| p["name"].as_str().is_some_and(|n| n.starts_with("workload")))
        .collect();
    chain.sort_by_key(|p| p["id"].as_u64());
    for pair in chain.windows(2) {
        assert_eq!(pair[1]["parent_id"], pair[0]["id"]);
    }
}

#[test]
fn captures_a_burst_of_children() {
    let s = Sandbox::new("burst");
    let (_, trace) = s.profile_json(&["--pipe"], &["burst", "20", "150"]);
    assert_eq!(workload_processes(&trace), 21);
    assert!(processes(&trace).iter().all(|p| p["exited"] == true));
}

#[test]
fn collapses_the_burst_into_one_lane() {
    let s = Sandbox::new("collapse");
    let out = s.profile(&["--pipe"], &["burst", "20", "150"]);
    assert!(stderr(&out).contains("workload ×20"), "{}", stderr(&out));
    let out = s.lagtree(&["last", "--no-collapse", "--top", "0"]);
    assert!(!(stdout(&out) + &stderr(&out)).contains("×20"));
}

#[test]
fn attributes_a_silent_wait_to_the_child() {
    let s = Sandbox::new("stall");
    for mode in ["--pipe", "--pty"] {
        let (_, trace) = s.profile_json(&[mode], &["stall", "800"]);
        let stall = &trace["stalls"][0];
        assert_eq!(stall["after_line"], "before the wait", "{mode}: {trace:#}");
        assert_eq!(stall["before_line"], "after the wait", "{mode}");
        let ms = stall["duration_ms"].as_f64().unwrap();
        assert!((700.0..5_000.0).contains(&ms), "{mode}: {ms}");
        let culprit = stall["active_processes"][0]["name"].as_str().unwrap();
        assert!(culprit.contains("workload"), "{mode}: {culprit}");
    }
}

#[test]
fn gutter_prefixes_every_line() {
    let s = Sandbox::new("gutter");
    for mode in ["--pipe", "--pty"] {
        let out = s.profile(&[mode], &["lines", "120"]);
        let text = stdout(&out);
        let shown: Vec<&str> = text.lines().filter(|l| l.contains("line ")).collect();
        assert_eq!(shown.len(), 120, "{mode}: {text}");
        for (i, l) in shown.iter().enumerate() {
            let (gutter, line) = l.split_once('│').expect("gutter");
            assert!(gutter.trim().starts_with('+') && gutter.trim().ends_with('s'), "{l}");
            assert_eq!(line.trim(), format!("line {i:05}"), "{mode}");
        }
    }
}

#[test]
fn no_gutter_passes_output_through_unchanged() {
    let s = Sandbox::new("raw");
    let direct = Command::new(workload()).args(["lines", "50"]).output().unwrap();
    let out = s.profile(&["--pipe", "--no-gutter"], &["lines", "50"]);
    assert_eq!(out.stdout, direct.stdout);
}

#[test]
fn keeps_stdout_and_stderr_apart() {
    let s = Sandbox::new("streams");
    let out = s.profile(&["--pipe"], &["both-streams"]);
    assert!(stdout(&out).contains("to stdout") && !stdout(&out).contains("to stderr"));
    assert!(stderr(&out).contains("to stderr"));
}

#[test]
fn progress_bars_become_one_line() {
    let s = Sandbox::new("progress");
    for mode in ["--pipe", "--pty"] {
        let (_, trace) = s.profile_json(&[mode], &["progress"]);
        let texts: Vec<&str> =
            trace["lines"].as_array().unwrap().iter().filter_map(|l| l["text"].as_str()).collect();
        assert_eq!(texts, ["downloading 100%", "green line"], "{mode}");
        assert!(trace["lines"][0]["redraws"].as_u64().unwrap() >= 2, "{mode}");
    }
}

#[test]
fn full_screen_programs_do_not_end_up_in_the_log() {
    let s = Sandbox::new("alt");
    let out = s.profile(&["--pty"], &["alt-screen"]);
    let text = stdout(&out);
    assert!(text.contains("before tui") && text.contains("after tui"), "{text}");
    assert!(!text.contains("full screen content"), "{text}");
}

#[test]
fn last_line_without_newline_is_kept() {
    let s = Sandbox::new("nonl");
    for mode in ["--pipe", "--pty"] {
        let out = s.profile(&[mode], &["no-newline"]);
        assert!(stdout(&out).contains("no newline at the end"), "{mode}");
    }
}

#[test]
fn stdin_reaches_the_command() {
    let s = Sandbox::new("stdin");
    let exe = workload().to_str().unwrap();
    let mut child = s
        .command(&["--pipe", "--no-gutter", "--", exe, "cat"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all("héllo שלום\n".as_bytes()).unwrap();
    assert_eq!(stdout(&child.wait_with_output().unwrap()), "héllo שלום\n");
}

#[test]
fn arguments_arrive_intact() {
    let s = Sandbox::new("args");
    let tricky =
        ["", "two words", "quo\"te", "back\\slash\\", "a\\\"b", "%PATH%", "$HOME", "*", "ünï"];
    let mut args = vec!["args"];
    args.extend_from_slice(&tricky);
    let out = s.profile(&["--pipe", "--no-gutter"], &args);
    let got: Vec<String> = stdout(&out).lines().map(str::to_string).collect();
    let want: Vec<String> = tricky.iter().map(|a| format!("arg={a}")).collect();
    assert_eq!(got, want);
}

#[test]
fn background_processes_do_not_block_the_report() {
    let s = Sandbox::new("background");
    let start = Instant::now();
    let (_, trace) = s.profile_json(&["--pipe"], &["leave-behind", "8000"]);
    assert!(start.elapsed() < Duration::from_secs(7), "waited for the background process");
    assert!(trace["wall_ms"].as_f64().unwrap() < 5_000.0);
    assert!(processes(&trace).iter().any(|p| p["exited"] == false), "{trace:#}");
    assert!(trace["warnings"][0].as_str().unwrap().contains("still running"));
}

#[test]
fn missing_commands_are_reported() {
    let s = Sandbox::new("missing");
    let out = s.lagtree(&["--", "lagtree-no-such-command"]);
    assert_eq!(out.status.code(), Some(127));
    assert!(stderr(&out).contains("lagtree-no-such-command"), "{}", stderr(&out));
    assert!(!stderr(&out).contains("panicked"));
}

#[test]
fn usage_errors_are_helpful() {
    let s = Sandbox::new("usage");
    let out = s.lagtree(&["cargo", "build"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("lagtree -- cargo build"), "{}", stderr(&out));
    for bad in [&["--runs", "0", "--", "x"][..], &["--threshold", "abc", "--", "x"], &["--"]] {
        let out = s.lagtree(bad);
        assert_eq!(out.status.code(), Some(2), "{bad:?}: {}", stderr(&out));
    }
}

#[test]
fn history_commands_work_together() {
    let s = Sandbox::new("history");
    let empty = s.lagtree(&["last"]);
    assert_eq!(empty.status.code(), Some(1));
    assert!(stderr(&empty).contains("no saved runs"), "{}", stderr(&empty));

    s.profile(&["--pipe"], &["stall", "700"]);
    let one = s.lagtree(&["diff"]);
    assert_eq!(one.status.code(), Some(1), "{}", stdout(&one));

    s.profile(&["--pipe"], &["lines", "3"]);
    s.profile(&["--pipe"], &["stall", "100"]);

    let list = json(&s.lagtree(&["list", "--json"]));
    assert_eq!(list.as_array().unwrap().len(), 3);

    // Without arguments the two `stall` runs differ in their arguments, so there is
    // nothing comparable; named explicitly they can be compared.
    let id = |i: usize| list[i]["id"].as_str().unwrap().to_string();
    let diff = s.lagtree(&["diff", &id(2), &id(0), "--json"]);
    assert_eq!(diff.status.code(), Some(0), "{}", stderr(&diff));
    let diff = json(&diff);
    assert_eq!(diff["before"]["id"], list[2]["id"]);
    assert!(diff["wall_ms"]["after"].as_f64() < diff["wall_ms"]["before"].as_f64());

    // The same command twice is found without naming anything.
    s.profile(&["--pipe"], &["stall", "100"]);
    let auto = s.lagtree(&["diff", "--json"]);
    assert_eq!(auto.status.code(), Some(0), "{}", stderr(&auto));
    assert_eq!(json(&auto)["same_command"], true);
}

#[test]
fn exports_are_written_and_valid() {
    let s = Sandbox::new("export");
    let out = s.profile(
        &["--pipe", "-o", "trace.json", "--md", "report.md", "--svg", "report.svg"],
        &["burst", "5", "100"],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let read = |n: &str| std::fs::read_to_string(s.work().join(n)).unwrap();

    let trace: Value = serde_json::from_str(&read("trace.json")).unwrap();
    assert_eq!(trace["schema_version"], 1);
    assert!(read("report.md").contains("```"));
    let svg = read("report.svg");
    assert!(svg.contains("<svg") && svg.contains("viewBox"));
    assert_well_formed_xml(&svg);

    // A saved trace renders the same way again.
    let replay = s.lagtree(&["replay", "trace.json", "--svg"]);
    assert_eq!(stdout(&replay).trim(), svg.trim());
    let replay = s.lagtree(&["replay", "trace.json", "--json"]);
    assert_eq!(json(&replay)["id"], trace["id"]);

    s.profile(&["--pipe"], &["burst", "5", "300"]);
    let diff = s.lagtree(&["diff", "trace.json", "last", "--svg"]);
    assert_well_formed_xml(&stdout(&diff));
    let diff = s.lagtree(&["diff", "trace.json", "last", "--md"]);
    assert!(stdout(&diff).contains('|'), "{}", stdout(&diff));
}

#[test]
fn nothing_is_written_to_the_working_directory_unasked() {
    let s = Sandbox::new("clean");
    s.profile(&["--pipe"], &["lines", "1"]);
    s.lagtree(&["last"]);
    assert_eq!(std::fs::read_dir(s.work()).unwrap().count(), 0);
}

#[test]
fn unwritable_output_is_detected_before_the_run() {
    let s = Sandbox::new("unwritable");
    let start = Instant::now();
    let out = s.profile(&["--pipe", "-o", "no/such/dir/trace.json"], &["sleep", "3000"]);
    assert_ne!(out.status.code(), Some(0));
    assert!(start.elapsed() < Duration::from_secs(2), "the command was started anyway");
}

#[test]
fn damaged_traces_are_rejected() {
    let s = Sandbox::new("damaged");
    for (name, content) in
        [("empty.json", ""), ("cut.json", "{\"schema_version\":1,"), ("other.json", "[1,2,3]")]
    {
        std::fs::write(s.work().join(name), content).unwrap();
        let out = s.lagtree(&["replay", name]);
        assert_eq!(out.status.code(), Some(1), "{name}");
        assert!(stderr(&out).contains(name), "{}", stderr(&out));
        assert!(!stderr(&out).contains("panicked"));
    }
}

#[test]
fn repeated_runs_report_a_median() {
    let s = Sandbox::new("runs");
    let (out, trace) =
        s.profile_json(&["--pipe", "--runs", "3", "--warmup", "1"], &["sleep", "60"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let stats = &trace["multi_run"];
    assert_eq!((stats["runs"].as_u64(), stats["warmup"].as_u64()), (Some(3), Some(1)));
    assert_eq!(stats["wall_ms_samples"].as_array().unwrap().len(), 3);
    let get = |k: &str| stats[k].as_f64().unwrap();
    assert!(get("min_ms") <= get("median_ms") && get("median_ms") <= get("max_ms"));
}

#[test]
fn repeated_runs_stop_at_the_first_failure() {
    let s = Sandbox::new("runs-fail");
    let out = s.profile(&["--pipe", "--runs", "3"], &["exit", "7"]);
    assert_eq!(out.status.code(), Some(7));
}

/// What a real terminal shows: the outer lagtree provides a pseudo terminal and passes
/// on everything the inner one draws.
#[test]
fn live_terminal_shows_all_lines_once() {
    let s = Sandbox::new("live");
    let me = env!("CARGO_BIN_EXE_lagtree");
    let exe = workload().to_str().unwrap();
    let out = s.lagtree(&["--pty", "--no-gutter", "--", me, "--", exe, "lines", "100"]);
    let mut screen = vt100::Parser::new(
        std::num::NonZeroU16::new(30).unwrap(),
        std::num::NonZeroU16::new(100).unwrap(),
        1_000,
    );
    screen.process(&out.stdout);
    let mut text = String::new();
    screen.screen_mut().set_scrollback(1_000);
    let top = screen.screen().scrollback();
    for offset in (0..=top).rev() {
        screen.screen_mut().set_scrollback(offset);
        let rows = if offset == 0 { 30 } else { 1 };
        for row in screen.screen().rows(0, 100).take(rows) {
            text.push_str(&row);
            text.push('\n');
        }
    }
    let shown: Vec<&str> =
        text.lines().filter_map(|l| l.split_once("│ line ")).map(|(_, n)| n.trim()).collect();
    let want: Vec<String> = (0..100).map(|i| format!("{i:05}")).collect();
    assert_eq!(shown, want, "{text}");
}

#[cfg(windows)]
mod windows {
    use super::*;

    /// MSYS programs start their children outside of the job if the job lets them.
    #[test]
    fn children_of_git_bash_are_captured() {
        let bash = Path::new("C:/Program Files/Git/bin/bash.exe");
        if !bash.exists() {
            return;
        }
        let s = Sandbox::new("git-bash");
        let script = format!("'{}' sleep 50; true", workload().display()).replace('\\', "/");
        let trace = json(&s.lagtree(&["--json", "--", bash.to_str().unwrap(), "-c", &script]));
        assert_eq!(workload_processes(&trace), 1, "{:#?}", processes(&trace));
    }

    /// A batch file that hands its arguments on to the workload.
    fn batch(s: &Sandbox) -> String {
        let dir = s.path("dir with space & more");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("echo args.cmd");
        let body = format!("@echo off\r\n\"{}\" args %*\r\n", workload().display());
        std::fs::write(&file, body).unwrap();
        file.to_str().unwrap().to_string()
    }

    #[test]
    fn batch_arguments_cannot_inject_commands() {
        let s = Sandbox::new("batch");
        let file = batch(&s);
        let tricky = [
            "two words",
            "a&echo INJECTED",
            "x\"&echo INJECTED&\"",
            "%TEMP%",
            "!TEMP!",
            "a|b",
            "a^b",
            "(x)",
            "<in",
            ">out",
            "a=b;c,d",
            "trailing\\",
        ];
        let mut args = vec!["--pipe", "--no-gutter", "--", &file];
        args.extend_from_slice(&tricky);
        let out = s.lagtree(&args);
        let got: Vec<String> = stdout(&out).lines().map(|l| l.trim_end().to_string()).collect();
        let want: Vec<String> = tricky.iter().map(|a| format!("arg={a}")).collect();
        assert_eq!(got, want, "{}", stderr(&out));
        assert!(!s.work().join("out").exists());
    }

    #[test]
    fn batch_arguments_with_line_breaks_are_refused() {
        let s = Sandbox::new("batch-nl");
        let file = batch(&s);
        let out = s.lagtree(&["--pipe", "--", &file, "a\nb"]);
        assert_ne!(out.status.code(), Some(0));
        assert!(stderr(&out).contains("line break"), "{}", stderr(&out));
    }

    #[test]
    fn large_exit_codes_survive() {
        let s = Sandbox::new("exit-big");
        let out = s.lagtree(&["--pipe", "--", "cmd", "/c", "exit", "-1073741819"]);
        assert_eq!(out.status.code(), Some(-1_073_741_819));
    }
}

#[cfg(unix)]
mod unix {
    use super::*;

    #[test]
    fn signals_map_to_shell_exit_codes() {
        let s = Sandbox::new("signal");
        let out = s.lagtree(&["--pipe", "--", "sh", "-c", "kill -TERM $$"]);
        assert_eq!(out.status.code(), Some(128 + 15));
    }

    #[test]
    fn an_interrupt_still_produces_a_report() {
        let s = Sandbox::new("sigint");
        let exe = workload().to_str().unwrap();
        let child = s
            .command(&["--pipe", "-o", "t.json", "--", exe, "sleep", "20000"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(700));
        let pid = child.id().to_string();
        assert!(Command::new("kill").args(["-INT", &pid]).status().unwrap().success());
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(130), "{}", stderr(&out));
        let trace: Value =
            serde_json::from_slice(&std::fs::read(s.work().join("t.json")).unwrap()).unwrap();
        assert_eq!(trace["interrupted"], true);
    }
}

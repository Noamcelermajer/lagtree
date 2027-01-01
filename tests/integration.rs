//! End-to-end tests that run the real `lagtree` binary on real process trees.

use std::io::{BufRead, BufReader, Write};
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
        // The result must not depend on who runs the tests, and where.
        for var in [
            "NO_COLOR",
            "CLICOLOR",
            "CLICOLOR_FORCE",
            "FORCE_COLOR",
            "TERM",
            "LC_ALL",
            "LC_CTYPE",
            "LANG",
            "MSYSTEM",
        ] {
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
            // Built for the default target, which is another directory.
            assert!(exe.exists(), "`cargo test --target` does not work with --all-targets");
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

/// End a process that a test has left behind.
fn stop(pid: u64) {
    let pid = pid.to_string();
    let mut kill = Command::new(if cfg!(windows) { "taskkill" } else { "kill" });
    kill.args(if cfg!(windows) { &["/F", "/PID"][..] } else { &["-KILL"] }).arg(pid);
    assert!(kill.output().is_ok_and(|o| o.status.success()));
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
    // On a busy machine the burst takes long enough to be a stall, which names groups.
    let out = s.profile(&["--pipe", "--threshold", "600000"], &["burst", "20", "150"]);
    assert!(stderr(&out).contains("workload ×20"), "{}", stderr(&out));
    let out = s.lagtree(&["last", "--no-collapse", "--top", "0"]);
    assert!(stdout(&out).contains("workload") && !stdout(&out).contains("×20"), "{}", stdout(&out));
}

#[test]
fn attributes_a_silent_wait_to_the_child() {
    let s = Sandbox::new("stall");
    for mode in ["--pipe", "--pty"] {
        let (_, trace) = s.profile_json(&[mode], &["stall", "800"]);
        let stall = &trace["stalls"][0];
        assert_eq!(stall["previous_line"], "before the wait", "{mode}: {trace:#}");
        assert_eq!(stall["next_line"], "after the wait", "{mode}");
        let ms = stall["duration_ms"].as_f64().unwrap();
        assert!(ms >= 700.0, "{mode}: {ms}");
        // Only the child: the parent has the same name, but merely waited for it.
        let active = stall["active_processes"].as_array().unwrap();
        assert_eq!(active.len(), 1, "{mode}: {stall:#}");
        assert!(active[0]["name"].as_str().unwrap().contains("workload"), "{mode}: {stall:#}");
        assert_eq!(active[0]["count"], 1, "{mode}: {stall:#}");
    }
}

#[test]
fn a_wait_after_hard_work_is_not_blamed_on_the_cpu() {
    let s = Sandbox::new("burn-sleep");
    for mode in ["--pipe", "--pty"] {
        let (_, trace) = s.profile_json(&[mode], &["burn-sleep", "1500", "700"]);
        let stalls = trace["stalls"].as_array().unwrap();
        let find = |next: &str| {
            let found = stalls.iter().find(|s| s["next_line"] == next);
            found.unwrap_or_else(|| panic!("{mode}: no wait before {next:?}: {trace:#}"))
        };
        assert!(find("work done")["previous_line"].is_null(), "{mode}");
        let sleep = find("sleep done");
        let share = sleep["cpu_ms"].as_f64().unwrap() / sleep["duration_ms"].as_f64().unwrap();
        assert!(share < 0.3, "{mode}: the sleep used {share} cores: {trace:#}");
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

/// `lagtree -- x | head` ends like `x | head`.
/// As in `lagtree -- cmd > log 2>&1`.
#[test]
fn a_log_of_both_streams_keeps_their_order() {
    let s = Sandbox::new("order");
    let log = s.work().join("log");
    let file = std::fs::File::create(&log).unwrap();
    let status = s
        .command(&["--no-gutter", "--", workload().to_str().unwrap(), "alternate", "200"])
        .stdout(file.try_clone().unwrap())
        .stderr(file)
        .status()
        .unwrap();
    assert!(status.success());
    let log = std::fs::read_to_string(log).unwrap();
    let got: Vec<&str> = log.lines().take(400).collect();
    let want: Vec<String> =
        (0..200).flat_map(|i| [format!("out {i:03}"), format!("err {i:03}")]).collect();
    assert_eq!(got, want);
}

#[test]
fn a_closed_pipe_stops_the_command() {
    let s = Sandbox::new("closed-pipe");
    for flags in [&["--pipe"][..], &["--pipe", "--no-gutter"]] {
        let exe = workload().to_str().unwrap();
        let args = [flags, &["--", exe, "endless", "20000"]].concat();
        let mut child =
            s.command(&args).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
        assert!(line.contains("more"), "{flags:?}: {line}");
        // The pipe is closed now. 3 means that the command noticed, 0 that time ran out.
        assert_eq!(child.wait().unwrap().code(), Some(3), "{flags:?}");
    }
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
    // Building it on demand must not count.
    workload();
    let start = Instant::now();
    let (_, trace) = s.profile_json(&["--pipe"], &["leave-behind", "20000"]);
    assert!(start.elapsed() < Duration::from_secs(18), "waited for the background process");
    let left = processes(&trace).iter().find(|p| p["exited"] == false);
    // It would keep the next build from replacing the workload on Windows.
    stop(left.unwrap_or_else(|| panic!("{trace:#}"))["pid"].as_u64().unwrap());
    let warnings = trace["warnings"].as_array().unwrap();
    assert!(warnings.iter().any(|w| w.as_str().unwrap().contains("still running")), "{trace:#}");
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
fn quoted_command_lines_get_a_hint() {
    let s = Sandbox::new("quoted");
    let shell = if cfg!(windows) { "lagtree -- cmd /c" } else { "lagtree -- sh -c" };
    // A program that exists everywhere.
    for (command, hint) in [("sort a.txt", "lagtree -- sort a.txt"), ("sort a.txt | sort", shell)] {
        let out = s.lagtree(&["--", command]);
        assert_eq!(out.status.code(), Some(127), "{command}");
        assert!(stderr(&out).contains(hint), "{command}: {}", stderr(&out));
    }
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
    assert_eq!(list["schema_version"], 1);
    let list = list["runs"].as_array().unwrap();
    assert_eq!(list.len(), 3);

    // Without arguments the two `stall` runs differ in their arguments, so there is
    // nothing comparable; named explicitly they can be compared.
    let id = |i: usize| list[i]["id"].as_str().unwrap().to_string();
    let diff = s.lagtree(&["diff", &id(2), &id(0), "--json"]);
    assert_eq!(diff.status.code(), Some(0), "{}", stderr(&diff));
    let diff = json(&diff);
    assert_eq!(diff["before"]["id"], list[2]["id"]);
    assert_eq!(diff["wall_ms"]["before"], list[2]["wall_ms"]);
    assert_eq!(diff["wall_ms"]["after"], list[0]["wall_ms"]);

    // The same command twice is found without naming anything.
    s.profile(&["--pipe"], &["stall", "100"]);
    let auto = s.lagtree(&["diff", "--json"]);
    assert_eq!(auto.status.code(), Some(0), "{}", stderr(&auto));
    assert_eq!(json(&auto)["same_command"], true);

    let list = s.lagtree(&["list", "--limit", "1"]);
    assert_eq!(stdout(&list).lines().count(), 2, "{}", stdout(&list));
    assert!(stderr(&list).contains("3 older runs are not shown"), "{}", stderr(&list));
    assert_eq!(stderr(&s.lagtree(&["list"])), "");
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
    let last = s.lagtree(&["last", "-o", "last.json"]);
    assert_eq!(last.status.code(), Some(0), "{}", stderr(&last));
    assert_eq!(read("last.json"), read("trace.json"));

    s.profile(&["--pipe"], &["burst", "5", "300"]);
    let diff = s.lagtree(&["diff", "trace.json", "last", "--svg"]);
    assert_well_formed_xml(&stdout(&diff));
    let diff = s.lagtree(&["diff", "trace.json", "last", "--md"]);
    assert!(stdout(&diff).contains('|'), "{}", stdout(&diff));
}

/// What a script or a coding agent gets to read.
#[test]
fn a_report_on_stdout_is_the_only_one() {
    let s = Sandbox::new("one-report");
    for (format, start) in [("--md", "**"), ("--json", "{"), ("--svg", "<svg")] {
        let out = s.profile(&["--summary-only", format], &["both-streams"]);
        assert!(stdout(&out).starts_with(start), "{format}: {}", stdout(&out));
        assert_eq!(stderr(&out), "", "{format}");
    }
    // The command's own output moves out of the way.
    let out = s.profile(&["--pipe", "--no-gutter", "--md"], &["both-streams"]);
    assert!(stdout(&out).starts_with("**"), "{}", stdout(&out));
    let mut lines: Vec<String> = stderr(&out).lines().map(str::to_string).collect();
    lines.sort();
    assert_eq!(lines, ["to stderr", "to stdout"]);
    // A report in a file is no reason to hide the card.
    let out = s.profile(&["--summary-only", "--md", "report.md"], &["both-streams"]);
    assert!(stdout(&out).is_empty() && stderr(&out).contains("exit 0"), "{}", stderr(&out));
}

#[test]
fn json_on_stdout_survives_a_redirection() {
    let s = Sandbox::new("redirect");
    let text = "héllo שלום 👩";
    let out = s.profile(&["--pipe", "--json"], &["args", text]);
    assert!(out.stdout.is_ascii(), "{}", stdout(&out));
    let trace = json(&out);
    assert_eq!(trace["lines"][0]["text"], format!("arg={text}"));
    let list = s.lagtree(&["list", "--json"]);
    assert!(list.stdout.is_ascii());
    assert_eq!(json(&list)["runs"][0]["command"], trace["command"]);
    // Windows PowerShell 5.1 writes UTF-16 with a byte order mark.
    let utf16: Vec<u8> =
        format!("\u{feff}{}", stdout(&out)).encode_utf16().flat_map(u16::to_le_bytes).collect();
    std::fs::write(s.work().join("redirected.json"), utf16).unwrap();
    let replay = s.lagtree(&["replay", "redirected.json", "--json"]);
    assert_eq!(json(&replay), trace, "{}", stderr(&replay));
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
    let mut names = vec!["no/such/dir/trace.json", "."];
    if cfg!(windows) {
        names.extend(["x?.json", "a|b.json", "con"]);
    }
    for name in names {
        let out = s.profile(&["--pipe", "-o", name], &["mkdir", "started"]);
        assert_eq!(out.status.code(), Some(125), "{name}: {}", stderr(&out));
        assert!(!s.work().join("started").exists(), "{name}: the command was started anyway");
    }
}

#[test]
fn a_run_survives_a_failed_export() {
    let s = Sandbox::new("failed-export");
    // The command puts a directory where the report should go.
    let out = s.profile(&["--pipe", "-o", "trace.json"], &["mkdir", "trace.json"]);
    assert_eq!(out.status.code(), Some(125), "{}", stderr(&out));
    let list = json(&s.lagtree(&["list", "--json"]));
    let id = list["runs"][0]["id"].as_str().unwrap();
    assert!(stderr(&out).contains(&format!("lagtree replay {id} ")), "{}", stderr(&out));
    assert_eq!(s.lagtree(&["replay", id]).status.code(), Some(0));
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

    /// Windows drops dots and spaces at the end of a name, so these run the batch file too
    /// (CVE-2024-43402).
    #[test]
    fn other_spellings_of_a_batch_file_are_just_as_safe() {
        let s = Sandbox::new("batch-dot");
        let file = batch(&s);
        for suffix in [".", " ", ". ."] {
            let name = format!("{file}{suffix}");
            let out = s.lagtree(&["--pipe", "--no-gutter", "--", &name, "a&echo INJECTED"]);
            let got = stdout(&out);
            assert_eq!(got.trim_end(), "arg=a&echo INJECTED", "{name:?}: {}", stderr(&out));
        }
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
    use std::os::unix::process::CommandExt;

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
        let mut child = s
            .command(&["--pipe", "-o", "t.json", "--", "sh", "-c", "echo ready; exec sleep 20"])
            // In the foreground of a terminal, macOS makes lagtree take the signal for a
            // Ctrl+C that the command has received as well.
            .process_group(0)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.as_mut().unwrap()).read_line(&mut line).unwrap();
        assert!(line.contains("ready"), "{line}");
        let pid = child.id().to_string();
        assert!(Command::new("kill").args(["-INT", &pid]).status().unwrap().success());
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(130), "{}", stderr(&out));
        let trace: Value =
            serde_json::from_slice(&std::fs::read(s.work().join("t.json")).unwrap()).unwrap();
        assert_eq!(trace["interrupted"], true);
    }
}

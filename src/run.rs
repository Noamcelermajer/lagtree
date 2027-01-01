//! `lagtree -- <command>`: measure, save, report.

use std::io::{self, Write};
use std::time::SystemTime;

use crate::analyze;
use crate::app::{announce, report_options, say, Failure};
use crate::cli::RunRequest;
use crate::export::{Exports, Subject};
use crate::model::{IoMode, MultiRunStats, RawRunOutcome, RunOptions, Trace, TRACE_SCHEMA_VERSION};
use crate::platform;
use crate::render::format;
use crate::storage::Store;
use crate::term::{self, Env, Terminals};
use crate::time;

/// Lines of output kept per run, and for all repeated runs together. Lines around
/// stalls are kept beyond that.
const MAX_LINES: usize = 50_000;
const MAX_LINES_ALL_RUNS: usize = 500_000;
const MAX_STALLS: usize = 50;
/// Lines of hidden output shown when one of several runs fails.
const TAIL_LINES: usize = 10;

const COMMAND_NOT_FOUND: i32 = 127;
const COMMAND_NOT_EXECUTABLE: i32 = 126;
const INTERRUPTED: i32 = 130;
/// Any other failure of lagtree itself, as in `env` and `timeout`.
const LAGTREE_FAILED: i32 = 125;

/// Returns the exit code for lagtree.
pub fn execute(request: &RunRequest) -> Result<i32, Failure> {
    let failed = |message| Failure { code: LAGTREE_FAILED, message };
    let exports = &request.output.exports;
    exports.check_files().map_err(failed)?;

    let terminals = Terminals::detect();
    let opts = run_options(request, terminals, &term::process_env);
    let mut measure = || measure_once(&opts);
    let trace = if is_repeated(request) {
        let plan = Plan {
            runs: request.runs,
            warmup: request.warmup,
            in_place: terminals.stderr && !term::is_dumb(&term::process_env),
        };
        repeat(&plan, &mut measure, &mut io::stderr())
    } else {
        measure()
    };
    let trace = trace.map_err(|e| start_failure(&request.command[0], &e))?;

    // Saved first: whatever goes wrong with the reports, the measurement is not lost.
    let saved = Store::open_default().and_then(|store| store.save(&trace));
    let report = report_options(&request.output, terminals.stderr, &term::process_env);
    let subject = Subject::Trace(&trace);
    if shows_card(exports, terminals) {
        announce(&subject.terminal(&report));
    }
    let errors = exports.write(subject, &report);
    for error in &errors {
        say(error);
    }
    match &saved {
        Err(e) => say(&format!("warning: this run could not be saved: {e}")),
        Ok(_) if !errors.is_empty() => {
            say(&format!("the run itself is saved, lagtree replay {} can export it", trace.id))
        }
        Ok(_) => {}
    }
    Ok(if trace.exit_code == 0 && !errors.is_empty() { LAGTREE_FAILED } else { trace.exit_code })
}

/// Scripts, CI logs and coding agents read both streams. They should not get the same
/// report twice.
fn shows_card(exports: &Exports, terminals: Terminals) -> bool {
    terminals.stderr || !exports.use_stdout()
}

fn is_repeated(request: &RunRequest) -> bool {
    request.runs > 1 || request.warmup > 0
}

fn run_options(request: &RunRequest, terminals: Terminals, env: Env) -> RunOptions {
    let stdout_taken = request.output.exports.use_stdout();
    let live_terminal = if stdout_taken { terminals.stderr } else { terminals.stdout };
    let (term_cols, term_rows) = platform::terminal_size();
    let repeated = is_repeated(request);
    RunOptions {
        command: request.command.clone(),
        mode: match request.mode {
            // Nobody can answer a prompt that is not shown. With a pipe and no input,
            // programs do not ask in the first place.
            None if repeated => IoMode::Pipe,
            mode => term::io_mode(mode, terminals, stdout_taken, env),
        },
        gutter: request.gutter,
        color: term::use_color(request.output.color, env, live_terminal),
        ascii: term::use_ascii(request.output.ascii, env),
        summary_only: request.summary_only || repeated,
        amber_ms: request.amber_ms,
        red_ms: request.red_ms,
        term_cols,
        term_rows,
        max_recorded_lines: MAX_LINES.min(MAX_LINES_ALL_RUNS / request.runs),
        output_to_stderr: stdout_taken,
        // The first run would consume the input and leave nothing for the others.
        null_stdin: repeated,
    }
}

fn start_failure(program: &str, error: &io::Error) -> Failure {
    let code = match error.kind() {
        io::ErrorKind::NotFound => COMMAND_NOT_FOUND,
        io::ErrorKind::PermissionDenied => COMMAND_NOT_EXECUTABLE,
        io::ErrorKind::Interrupted => INTERRUPTED,
        _ => LAGTREE_FAILED,
    };
    let reason = error.to_string();
    let says_it_all = reason.contains(program) || code == INTERRUPTED;
    let message = if says_it_all { reason } else { format!("cannot run {program}: {reason}") };
    Failure { code, message }
}

fn measure_once(opts: &RunOptions) -> io::Result<Trace> {
    let cwd = std::env::current_dir().map_or(String::new(), |d| d.display().to_string());
    let started = time::unix_seconds(SystemTime::now());
    let outcome = platform::run_command(opts)?;
    Ok(build_trace(outcome, opts, cwd, started))
}

fn build_trace(outcome: RawRunOutcome, opts: &RunOptions, cwd: String, started: u64) -> Trace {
    let totals = analyze::totals(&outcome.processes);
    let stalls = analyze::find_stalls(
        &outcome.lines,
        &outcome.processes,
        outcome.wall_ms,
        opts.amber_ms,
        MAX_STALLS,
    );
    Trace {
        schema_version: TRACE_SCHEMA_VERSION,
        tool_version: env!("CARGO_PKG_VERSION").to_string(),
        id: time::run_id(started, time::random_salt()),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        cpus: std::thread::available_parallelism().map_or(1, |n| n.get() as u32),
        capture_method: outcome.capture_method,
        io_mode: outcome.io_mode,
        command: opts.command.clone(),
        cwd,
        started_at_utc: time::rfc3339(started),
        wall_ms: outcome.wall_ms,
        exit_code: outcome.exit_code,
        interrupted: outcome.interrupted,
        total_cpu_ms: outcome.total_cpu_ms.unwrap_or(totals.cpu_ms),
        peak_rss_bytes: totals.peak_rss_bytes,
        total_io_bytes: totals.io_bytes,
        processes: outcome.processes,
        lines: outcome.lines,
        dropped_lines: outcome.dropped_lines,
        stall_threshold_ms: opts.amber_ms,
        stalls,
        multi_run: None,
        warnings: outcome.warnings,
    }
}

/// How to repeat a measurement.
struct Plan {
    runs: usize,
    warmup: usize,
    /// Progress can be redrawn with escape sequences.
    in_place: bool,
}

/// Measure `plan.warmup + plan.runs` times and return the run closest to the median, or
/// the first one that failed.
fn repeat(
    plan: &Plan,
    measure: &mut dyn FnMut() -> io::Result<Trace>,
    progress: &mut dyn Write,
) -> io::Result<Trace> {
    // A closed stderr must not stop the measurement.
    let mut show = |text: &str| {
        let _ = progress.write_all(text.as_bytes()).and_then(|()| progress.flush());
    };
    let mut traces = Vec::new();
    for i in 0..plan.warmup + plan.runs {
        let is_warmup = i < plan.warmup;
        let label = if is_warmup {
            numbered("warmup", i + 1, plan.warmup)
        } else {
            numbered("run", i + 1 - plan.warmup, plan.runs)
        };
        if plan.in_place {
            show(&format!("{label}  ..."));
        }
        let trace = measure();
        if plan.in_place {
            show("\r\x1b[K");
        }
        let trace = trace?;
        show(&format!("{label}  {}\n", format::duration(trace.wall_ms)));
        if trace.exit_code != 0 || trace.interrupted {
            show(&describe_failure(&label, &trace));
            if trace.exit_code == 0 {
                // The command took the interrupt well, but the series is incomplete.
                return Ok(Trace { exit_code: INTERRUPTED, ..trace });
            }
            return Ok(trace);
        }
        if !is_warmup {
            traces.push(trace);
        }
    }
    let samples: Vec<f64> = traces.iter().map(|t| t.wall_ms).collect();
    let mut trace = traces.swap_remove(closest_to(&samples, median(&samples)));
    // A single run after a warmup is no statistic.
    trace.multi_run = (samples.len() > 1).then(|| statistics(samples, plan.warmup));
    Ok(trace)
}

/// `run  2/10`, so that the times of all runs line up.
fn numbered(what: &str, i: usize, of: usize) -> String {
    let width = of.to_string().len();
    format!("{what} {i:>width$}/{of}")
}

fn describe_failure(label: &str, trace: &Trace) -> String {
    let what = if trace.interrupted {
        "was interrupted".to_string()
    } else {
        format!("failed with exit code {}", trace.exit_code)
    };
    let tail = &trace.lines[trace.lines.len().saturating_sub(TAIL_LINES)..];
    if tail.is_empty() {
        return format!("{label} {what} and printed nothing\n");
    }
    let lines: String = tail.iter().map(|l| format!("  {}\n", l.text)).collect();
    format!("{label} {what}, its output ended with:\n{lines}")
}

/// `samples` must not be empty.
fn median(samples: &[f64]) -> f64 {
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    let middle = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        sorted[middle]
    } else {
        (sorted[middle - 1] + sorted[middle]) / 2.0
    }
}

/// Index of the sample closest to `value`, the first one if there are several.
fn closest_to(samples: &[f64], value: f64) -> usize {
    let distance = |i: &usize| (samples[*i] - value).abs();
    (0..samples.len()).min_by(|a, b| distance(a).total_cmp(&distance(b))).unwrap_or(0)
}

fn statistics(samples: Vec<f64>, warmup: usize) -> MultiRunStats {
    MultiRunStats {
        runs: samples.len(),
        warmup,
        median_ms: median(&samples),
        min_ms: samples.iter().copied().fold(f64::INFINITY, f64::min),
        max_ms: samples.iter().copied().fold(0.0, f64::max),
        wall_ms_samples: samples,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{self, Request};
    use crate::model::CaptureMethod;
    use crate::testdata;

    fn request(line: &str) -> RunRequest {
        let words = ["lagtree"].into_iter().chain(line.split_whitespace());
        match cli::parse(words.map(Into::into).collect()) {
            Ok(Request::Run(run)) => run,
            other => panic!("{line}: {other:?}"),
        }
    }

    const TERMINAL: Terminals = Terminals { stdin: true, stdout: true, stderr: true };

    fn options(line: &str, terminals: Terminals) -> RunOptions {
        run_options(&request(line), terminals, &|_| None)
    }

    /// Runs the plan with fake measurements given as `(wall_ms, exit_code)`.
    fn repeat_with(plan: &Plan, results: &[(f64, i32)]) -> (Trace, String, usize) {
        let mut progress = Vec::new();
        let mut done = 0;
        let mut measure = || {
            let (wall_ms, exit_code) = results[done];
            done += 1;
            let mut trace = testdata::build_trace();
            (trace.wall_ms, trace.exit_code) = (wall_ms, exit_code);
            Ok(trace)
        };
        let trace = repeat(plan, &mut measure, &mut progress).unwrap();
        (trace, String::from_utf8(progress).unwrap(), done)
    }

    fn plan(runs: usize, warmup: usize) -> Plan {
        Plan { runs, warmup, in_place: false }
    }

    #[test]
    fn medians() {
        assert_eq!(median(&[3.0]), 3.0);
        assert_eq!(median(&[9.0, 1.0, 5.0]), 5.0);
        assert_eq!(median(&[8.0, 1.0, 2.0, 4.0]), 3.0);
        assert_eq!(closest_to(&[9.0, 1.0, 5.0], 5.0), 2);
        assert_eq!(closest_to(&[8.0, 1.0, 2.0, 4.5], 3.25), 2);
        // Both middle samples are equally close, the earlier run wins.
        assert_eq!(closest_to(&[8.0, 4.0, 1.0, 2.0], 3.0), 1);
    }

    #[test]
    fn reports_the_run_closest_to_the_median() {
        let results = [(9000.0, 0), (400.0, 0), (100.0, 0), (300.0, 0)];
        let (trace, progress, done) = repeat_with(&plan(3, 1), &results);
        assert_eq!((trace.wall_ms, done), (300.0, 4));
        let stats = trace.multi_run.unwrap();
        assert_eq!((stats.runs, stats.warmup), (3, 1));
        assert_eq!(stats.wall_ms_samples, [400.0, 100.0, 300.0]);
        assert_eq!((stats.median_ms, stats.min_ms, stats.max_ms), (300.0, 100.0, 400.0));
        let labels: Vec<&str> = progress.lines().map(|l| l.split("  ").next().unwrap()).collect();
        assert_eq!(labels, ["warmup 1/1", "run 1/3", "run 2/3", "run 3/3"]);
    }

    #[test]
    fn a_single_run_after_a_warmup_has_no_statistics() {
        let (trace, _, done) = repeat_with(&plan(1, 1), &[(900.0, 0), (400.0, 0)]);
        assert_eq!((trace.wall_ms, trace.multi_run, done), (400.0, None, 2));
    }

    #[test]
    fn stops_at_the_first_failure() {
        let results = [(1.0, 0), (2.0, 7), (3.0, 0)];
        let (trace, progress, done) = repeat_with(&plan(3, 0), &results);
        assert_eq!((trace.exit_code, trace.wall_ms, done), (7, 2.0, 2));
        assert_eq!(trace.multi_run, None);
        assert!(progress.contains("run 2/3 failed with exit code 7, its output ended with:\n"));
        assert!(progress.ends_with("    Finished `dev` profile in 11.98s\n"), "{progress}");
        let (_, progress, done) = repeat_with(&plan(3, 1), &[(1.0, 1)]);
        assert!(progress.contains("warmup 1/1 failed") && done == 1);
    }

    #[test]
    fn failure_descriptions() {
        let mut trace = testdata::build_trace();
        trace.lines =
            (0..30).map(|i| testdata::line(f64::from(i), 1.0, &format!("l{i}"))).collect();
        trace.exit_code = 2;
        let text = describe_failure("run 1/2", &trace);
        assert_eq!(text.lines().count(), 1 + TAIL_LINES);
        assert!(text.contains("  l20\n") && !text.contains("l19"));
        trace.lines.clear();
        assert!(describe_failure("run 1/2", &trace).ends_with("exit code 2 and printed nothing\n"));
        trace.interrupted = true;
        assert!(describe_failure("run 1/2", &trace).contains("was interrupted"));
    }

    #[test]
    fn progress_is_redrawn_on_a_terminal() {
        let plan = Plan { in_place: true, ..plan(2, 0) };
        let (_, progress, _) = repeat_with(&plan, &[(1.0, 0), (2.0, 0)]);
        assert!(progress.starts_with("run 1/2  ...\r\x1b[Krun 1/2  "));
        assert_eq!(progress.matches('\n').count(), 2);
        assert_eq!(numbered("run", 2, 10), "run  2/10");
    }

    #[test]
    fn start_errors_are_passed_on_by_repeat() {
        let mut progress = Vec::new();
        let mut fail = || Err(io::ErrorKind::NotFound.into());
        let error = repeat(&plan(2, 0), &mut fail, &mut progress).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(progress.is_empty());
    }

    #[test]
    fn exit_codes_of_start_failures() {
        let failure = |kind, text: &str| start_failure("foo", &io::Error::new(kind, text));
        let missing = failure(io::ErrorKind::NotFound, "command not found: foo");
        assert_eq!((missing.code, missing.message.as_str()), (127, "command not found: foo"));
        let denied = failure(io::ErrorKind::PermissionDenied, "access denied");
        assert_eq!((denied.code, denied.message.as_str()), (126, "cannot run foo: access denied"));
        assert_eq!(failure(io::ErrorKind::InvalidInput, "contains NUL").code, 125);
        let stopped = failure(io::ErrorKind::Interrupted, "interrupted");
        assert_eq!((stopped.code, stopped.message.as_str()), (130, "interrupted"));
    }

    #[test]
    fn live_output_moves_away_from_an_export_on_stdout() {
        let plain = options("-- x", TERMINAL);
        assert_eq!(plain.mode, IoMode::Pty);
        assert!(plain.color && plain.gutter && !plain.output_to_stderr);
        assert!(!plain.summary_only && !plain.null_stdin);

        let piped = Terminals { stdout: false, ..TERMINAL };
        let without_export = options("-- x", piped);
        assert!(!without_export.color && without_export.mode == IoMode::Pipe);
        let export = options("--json -- x", piped);
        assert!(export.color && export.output_to_stderr && export.mode == IoMode::Pty);
        let to_file = options("--md out.md -- x", piped);
        assert!(!to_file.color && !to_file.output_to_stderr);
    }

    #[test]
    fn nobody_reads_the_same_report_twice() {
        let shown = |line: &str, stderr| {
            shows_card(&request(line).output.exports, Terminals { stderr, ..TERMINAL })
        };
        for line in ["--md -- x", "--json -- x", "--svg - -- x"] {
            assert!(shown(line, true) && !shown(line, false), "{line}");
        }
        for line in ["-- x", "--md a.md -o b.json -- x"] {
            assert!(shown(line, true) && shown(line, false), "{line}");
        }
    }

    #[test]
    fn repeated_runs_are_quiet_and_bounded() {
        for line in ["--runs 2 -- x", "--warmup 1 -- x"] {
            let opts = options(line, TERMINAL);
            assert!(opts.summary_only && opts.null_stdin, "{line}");
            assert_eq!(opts.mode, IoMode::Pipe, "{line}");
        }
        assert_eq!(options("-- x", TERMINAL).max_recorded_lines, MAX_LINES);
        assert_eq!(options("--runs 5 -- x", TERMINAL).max_recorded_lines, MAX_LINES);
        assert_eq!(options("--runs 1000 -- x", TERMINAL).max_recorded_lines, 500);
    }

    #[test]
    fn traces_combine_outcome_and_environment() {
        let sample = testdata::build_trace();
        let outcome = |total_cpu_ms| RawRunOutcome {
            capture_method: CaptureMethod::LinuxProcfsPoll,
            io_mode: IoMode::Pipe,
            wall_ms: 12_000.0,
            exit_code: -1_073_741_510,
            interrupted: true,
            processes: sample.processes.clone(),
            lines: sample.lines.clone(),
            dropped_lines: 3,
            total_cpu_ms,
            warnings: vec!["careful".into()],
        };
        let opts = options("-- cargo build", TERMINAL);
        let trace = build_trace(outcome(Some(5.0)), &opts, "/work".into(), 1_798_813_530);
        assert!(trace.id.starts_with("20270101-142530-") && time::is_run_id(&trace.id));
        assert_eq!(trace.started_at_utc, "2027-01-01T14:25:30Z");
        assert_eq!((trace.total_cpu_ms, trace.exit_code), (5.0, -1_073_741_510));
        assert_eq!(trace.peak_rss_bytes, 812 * 1024 * 1024);
        assert_eq!((trace.command, trace.cwd), (opts.command.clone(), "/work".to_string()));
        assert!(trace.cpus >= 1 && trace.interrupted && trace.dropped_lines == 3);
        let summed = build_trace(outcome(None), &opts, String::new(), 0);
        assert_eq!(summed.total_cpu_ms, analyze::totals(&sample.processes).cpu_ms);
    }
}

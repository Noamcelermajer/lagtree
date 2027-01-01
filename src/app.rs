//! Ties the command line to the measurement, the store and the reports.

use std::ffi::OsString;
use std::io::{self, Write};
use std::time::SystemTime;

use crate::cli::{self, OutputRequest, Request};
use crate::diff::diff;
use crate::export::{print, Subject};
use crate::model::Trace;
use crate::platform;
use crate::render::ReportOptions;
use crate::run;
use crate::storage::{self, Store, StoredRun};
use crate::term::{self, Env, Terminals};
use crate::{list, time};

const NO_RUNS: &str = "no saved runs yet, start with lagtree -- <command>";
/// Runs listed when `lagtree diff` finds nothing to compare with.
const MAX_ALTERNATIVES: usize = 10;

/// An error that ends lagtree.
#[derive(Debug)]
pub struct Failure {
    pub code: i32,
    pub message: String,
}

/// Commands that only read saved runs fail with exit code 1.
impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        Self::from(error.to_string())
    }
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self { code: 1, message }
    }
}

/// Run lagtree and return its exit code. `args` includes the program name.
pub fn main(args: Vec<OsString>) -> i32 {
    platform::prepare_terminal();
    let request = match cli::parse(args) {
        Ok(request) => request,
        Err(e) => {
            // Includes --help and --version.
            let _ = e.print();
            return e.exit_code();
        }
    };
    let result = match request {
        Request::Run(request) => run::execute(&request),
        Request::Show { reference, output } => show(&reference, &output).map(|()| 0),
        Request::List { limit, json } => list_runs(limit, json).map(|()| 0),
        Request::Diff { before, after, output } => {
            compare(before.as_deref(), after.as_deref(), &output).map(|()| 0)
        }
    };
    result.unwrap_or_else(|failure| {
        say(&failure.message);
        failure.code
    })
}

/// Print a message of lagtree itself. Unlike `eprintln!` this cannot panic if stderr is
/// closed.
pub fn say(message: &str) {
    let _ = writeln!(io::stderr(), "lagtree: {message}");
}

/// Show a report on stderr, set apart from the output above it by an empty line.
pub fn announce(report: &str) {
    let _ = io::stderr().write_all(set_apart(report).as_bytes());
}

fn set_apart(report: &str) -> String {
    if report.is_empty() {
        return String::new();
    }
    let before = if report.starts_with('\n') { "" } else { "\n" };
    let after = if report.ends_with('\n') { "" } else { "\n" };
    format!("{before}{report}{after}")
}

pub fn report_options(output: &OutputRequest, is_terminal: bool, env: Env) -> ReportOptions {
    ReportOptions {
        color: term::use_color(output.color, env, is_terminal),
        ascii: term::use_ascii(output.ascii, env),
        width: term::report_width(is_terminal),
        collapse: output.collapse,
        max_lanes: output.max_lanes,
        max_stalls: output.max_stalls,
    }
}

/// Show a report about saved runs: on stdout, unless an export goes there.
fn present(subject: Subject, output: &OutputRequest) -> Result<(), Failure> {
    output.exports.check_files()?;
    let opts = report_options(output, Terminals::detect().stdout, &term::process_env);
    if !output.exports.use_stdout() {
        print(&subject.terminal(&opts))?;
    }
    let errors = output.exports.write(subject, &opts);
    if errors.is_empty() {
        Ok(())
    } else {
        Err(Failure::from(errors.join("\nlagtree: ")))
    }
}

fn show(reference: &str, output: &OutputRequest) -> Result<(), Failure> {
    let trace = storage::load(reference)?;
    present(Subject::Trace(&trace), output)
}

fn list_runs(limit: Option<usize>, json: bool) -> Result<(), Failure> {
    let store = Store::open_default()?;
    let (runs, unreadable) = collect_runs(&store, limit)?;
    if json {
        let text = serde_json::to_string_pretty(&runs).map_err(io::Error::from)?;
        print(&text)?;
    } else if !runs.is_empty() {
        let is_terminal = Terminals::detect().stdout;
        let width = is_terminal.then(|| term::report_width(is_terminal));
        let now = time::unix_seconds(SystemTime::now());
        print(&list::table(&runs, now, width, term::use_ascii(false, &term::process_env)))?;
    } else if unreadable.is_empty() {
        say(NO_RUNS);
    }
    match unreadable.as_slice() {
        [] => {}
        [only] => say(&format!("skipped {only}")),
        [first, ..] => say(&format!("skipped {} files, the first is {first}", unreadable.len())),
    }
    Ok(())
}

/// Up to `limit` runs, and the errors of files that had to be skipped on the way.
fn collect_runs(
    store: &Store,
    limit: Option<usize>,
) -> io::Result<(Vec<StoredRun>, Vec<io::Error>)> {
    let (mut runs, mut errors) = (Vec::new(), Vec::new());
    for run in store.runs()? {
        match run {
            Ok(run) => runs.push(run),
            Err(e) => errors.push(e),
        }
        if limit.is_some_and(|limit| runs.len() >= limit) {
            break;
        }
    }
    Ok((runs, errors))
}

fn compare(
    before: Option<&str>,
    after: Option<&str>,
    output: &OutputRequest,
) -> Result<(), Failure> {
    let (before, after) = match (before, after) {
        (Some(before), Some(after)) => (storage::load(before)?, storage::load(after)?),
        (Some(name), None) => {
            let (before, last) = (storage::load(name)?, storage::load("last")?);
            if before.id == last.id {
                return Err(Failure::from(format!(
                    "'{name}' is the last run itself. Name the run to compare it with: \
                     lagtree diff <BEFORE> {name}"
                )));
            }
            (before, last)
        }
        (None, _) => {
            let store = Store::open_default()?;
            let last = store.load("last")?;
            (previous_run(&store, &last)?, last)
        }
    };
    present(Subject::Diff(&diff(&before, &after)), output)
}

/// The most recent run before `last` of the same command in the same directory.
fn previous_run(store: &Store, last: &Trace) -> Result<Trace, Failure> {
    let mut elsewhere = Vec::new();
    let earlier = store.runs()?.flatten().skip_while(|r| r.id != last.id).skip(1);
    for run in earlier.filter(|r| r.command == last.command) {
        if same_directory(&run.cwd, &last.cwd) {
            return Ok(store.load(&run.id)?);
        }
        elsewhere.push(run);
    }
    let command = cli::shell_words(&last.command);
    let mut message = format!("there is no earlier run of `{command}` in {}", last.cwd);
    if elsewhere.is_empty() {
        message.push_str(
            ".\nRun it again, or name two runs from lagtree list: lagtree diff <BEFORE> <AFTER>",
        );
    } else {
        message.push_str(", only in other directories:\n");
        for run in elsewhere.iter().take(MAX_ALTERNATIVES) {
            message.push_str(&format!("  {}  {}\n", run.id, run.cwd));
        }
        message.push_str("Compare with one of them: lagtree diff <ID>");
    }
    Err(Failure::from(message))
}

fn same_directory(a: &str, b: &str) -> bool {
    // Shells on Windows disagree about the case of drive letters.
    a == b || (cfg!(windows) && a.to_lowercase() == b.to_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::tests::{store_in, TestDir};
    use crate::testdata::build_trace;

    /// Saves a run that started `minute` minutes after noon.
    fn save(store: &Store, minute: u32, command: &str, cwd: &str) -> Trace {
        let mut trace = build_trace();
        trace.id = format!("20270101-12{minute:02}00-0000");
        trace.command = command.split(' ').map(String::from).collect();
        trace.cwd = cwd.into();
        store.save(&trace).unwrap();
        trace
    }

    #[test]
    fn previous_run_has_the_same_command_and_directory() {
        let dir = TestDir::new();
        let store = store_in(&dir);
        let first = save(&store, 1, "make all", "/a");
        let second = save(&store, 2, "make all", "/a");
        save(&store, 3, "make", "/a");
        save(&store, 4, "make all", "/b");
        let last = save(&store, 5, "make all", "/a");
        assert_eq!(previous_run(&store, &last).unwrap().id, second.id);
        // Runs after the given one do not count.
        assert_eq!(previous_run(&store, &second).unwrap().id, first.id);
    }

    #[test]
    fn a_missing_previous_run_is_explained() {
        let dir = TestDir::new();
        let store = store_in(&dir);
        let elsewhere = save(&store, 1, "make all", "/b");
        save(&store, 2, "make", "/a");
        let message = |last: &Trace| previous_run(&store, last).unwrap_err().message;
        let last = save(&store, 3, "make all", "/a");
        let text = message(&last);
        assert!(text.contains("`make all` in /a, only in other directories"), "{text}");
        assert!(text.contains(&format!("{}  /b\n", elsewhere.id)), "{text}");
        let text = message(&save(&store, 4, "ninja", "/a"));
        assert!(text.contains("no earlier run of `ninja` in /a.\nRun it again"), "{text}");
    }

    #[test]
    fn damaged_files_are_skipped_in_lists() {
        let dir = TestDir::new();
        let store = store_in(&dir);
        for minute in 1..=4 {
            save(&store, minute, "make", "/a");
        }
        std::fs::write(dir.0.join("20270101-120300-0000.json"), "{").unwrap();
        let (runs, errors) = collect_runs(&store, None).unwrap();
        assert_eq!((runs.len(), errors.len()), (3, 1));
        let (runs, errors) = collect_runs(&store, Some(1)).unwrap();
        assert_eq!((runs.len(), errors.len()), (1, 0));
        let (runs, _) = collect_runs(&store, Some(2)).unwrap();
        assert_eq!(runs[1].id, "20270101-120200-0000");
    }

    #[test]
    fn reports_are_set_apart() {
        assert_eq!(set_apart("card"), "\ncard\n");
        assert_eq!(set_apart("\ncard\n"), "\ncard\n");
        assert_eq!(set_apart(""), "");
    }

    #[test]
    fn directories_are_compared_like_the_system_does() {
        assert!(same_directory("/a/b", "/a/b"));
        assert!(!same_directory("/a/b", "/a/c"));
        assert_eq!(same_directory("c:\\Work", "C:\\work"), cfg!(windows));
    }
}

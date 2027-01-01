//! The command line: parsing, validation, and help for common mistakes.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use clap::error::{ContextKind, ContextValue, ErrorKind};
use clap::{value_parser, Arg, Args, CommandFactory, Parser, Subcommand};

use crate::export::{Exports, Format, Target};
use crate::model::IoMode;
use crate::term::ColorChoice;
use crate::time;

const DEFAULT_AMBER_MS: f64 = 500.0;
const DEFAULT_RED_MS: f64 = 2000.0;
const DEFAULT_LANES: usize = 12;
const DEFAULT_STALLS: usize = 5;
/// Stands for "no limit" where a report has no value for it. Leaves room for arithmetic.
const NO_LIMIT: usize = i32::MAX as usize;

const USAGE: &str = "lagtree [OPTIONS] -- <CMD> [ARGS]...\n       lagtree <COMMAND> [OPTIONS]";

const EXAMPLES: &str = "\
Examples:
  lagtree -- npm run build            Run a build and see where the time goes
  lagtree --runs 5 -- cargo check     Report the median of five runs
  lagtree --md timing.md -- make      Write a Markdown report
  lagtree last --svg build.svg        Export the last run
  lagtree diff                        Compare the last run with the one before it

Reports go to stderr, below the command's output. If --md, --svg or --json write to
stdout instead, the command's output moves to stderr, and the usual report is only added
there if stderr is a terminal.

The exit status is that of the command. lagtree's own failures are 127 (command not
found), 126 (command cannot be executed), 125 (other errors) and 2 (wrong usage).
last, list, diff and replay exit with 1 if they fail.";

/// Show where a slow command spends its time: between output lines, and in which
/// subprocesses.
#[derive(Debug, Parser)]
#[command(name = "lagtree", bin_name = "lagtree", version, override_usage = USAGE, after_help = EXAMPLES)]
struct Cli {
    #[command(subcommand)]
    action: Option<Action>,
    #[command(flatten)]
    run: RunArgs,
}

#[derive(Debug, Subcommand)]
enum Action {
    /// Run a command and measure it, same as `lagtree -- <CMD>`
    #[command(override_usage = "lagtree run [OPTIONS] -- <CMD> [ARGS]...")]
    Run(RunArgs),
    /// Show the report of the last run again
    Last(ReportArgs),
    /// List saved runs
    List(ListArgs),
    /// Compare two runs
    #[command(after_help = DIFF_HELP)]
    Diff(DiffArgs),
    /// Show the report of a trace file or of an older run
    Replay(ReplayArgs),
}

/// Subcommands other than `run`, which takes the same options as no subcommand at all.
const SAVED_RUN_COMMANDS: [&str; 4] = ["last", "list", "diff", "replay"];

const DIFF_HELP: &str = "\
Runs are named by a trace file, `last`, `last~1` for the run before it, or an id from
`lagtree list` (its beginning or end is enough).

  lagtree diff                  Last run and the one before it with the same command
  lagtree diff base.json        A file and the last run
  lagtree diff last~3 last~1    Any two runs";

#[derive(Debug, Args)]
struct RunArgs {
    /// Connect the command through pipes, which keeps stdout and stderr apart
    #[arg(long, conflicts_with = "pty")]
    pipe: bool,

    /// Connect the command to a pseudo terminal [default: if lagtree runs in a terminal and
    /// the command runs only once]
    #[arg(long)]
    pty: bool,

    /// Show the command's output without timings in front of it
    #[arg(long)]
    no_gutter: bool,

    /// Hide the command's output, show only the report
    #[arg(long)]
    summary_only: bool,

    /// Measure N runs and report the one closest to the median
    #[arg(long, value_name = "N", default_value_t = 1, value_parser = value_parser!(u32).range(1..=1000))]
    runs: u32,

    /// Run the command W times before measuring
    #[arg(long, value_name = "W", default_value_t = 0, value_parser = value_parser!(u32).range(0..=1000))]
    warmup: u32,

    /// Pauses from this length on are amber and count as stalls [default: 500]
    #[arg(long, value_name = "MS", value_parser = milliseconds, allow_negative_numbers = true)]
    threshold: Option<f64>,

    /// Pauses from this length on are red [default: 2000]
    #[arg(long, value_name = "MS", value_parser = milliseconds, allow_negative_numbers = true)]
    red_threshold: Option<f64>,

    #[command(flatten)]
    report: ReportArgs,

    /// The command to run, with its arguments
    #[arg(last = true, value_name = "CMD")]
    command: Vec<String>,
}

#[derive(Debug, Args)]
struct ExportArgs {
    /// Write a Markdown report to FILE or stdout
    #[arg(long, value_name = "FILE")]
    md: Option<Option<PathBuf>>,

    /// Write an SVG card to FILE or stdout
    #[arg(long, value_name = "FILE")]
    svg: Option<Option<PathBuf>>,

    /// Write all data as JSON to stdout
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct ViewArgs {
    /// Show up to N processes and N stalls, 0 for all [default: 12 and 5]
    #[arg(long, value_name = "N")]
    top: Option<u32>,

    /// Use only ASCII characters
    #[arg(long)]
    ascii: bool,

    /// When to use colours
    #[arg(long, value_enum, value_name = "WHEN", default_value_t)]
    color: ColorChoice,
}

#[derive(Debug, Args)]
struct LaneArgs {
    /// Show every process on its own line instead of folding similar ones
    #[arg(long)]
    no_collapse: bool,
}

/// Options for the report about one run.
#[derive(Debug, Args)]
struct ReportArgs {
    /// Write the trace as JSON, for `lagtree replay` and `lagtree diff`
    #[arg(short, long, value_name = "FILE")]
    output: Option<PathBuf>,

    #[command(flatten)]
    exports: ExportArgs,
    #[command(flatten)]
    view: ViewArgs,
    #[command(flatten)]
    lanes: LaneArgs,
}

#[derive(Debug, Args)]
struct ListArgs {
    /// Show up to N runs, 0 for all
    #[arg(long, value_name = "N", default_value_t = 20)]
    limit: u32,

    /// Print the list as JSON
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct DiffArgs {
    /// The run to compare with [default: the previous run of the same command]
    before: Option<String>,

    /// The run to judge [default: last]
    after: Option<String>,

    #[command(flatten)]
    exports: ExportArgs,
    #[command(flatten)]
    view: ViewArgs,
}

#[derive(Debug, Args)]
struct ReplayArgs {
    /// A trace file, or a saved run such as `last~1` or an id from `lagtree list`
    #[arg(value_name = "TRACE")]
    trace: String,

    #[command(flatten)]
    report: ReportArgs,
}

/// A validated command line.
#[derive(Debug, PartialEq)]
pub enum Request {
    Run(RunRequest),
    /// Show a saved run. `last` is just another name for a run.
    Show {
        reference: String,
        output: OutputRequest,
    },
    List {
        /// `None` means all.
        limit: Option<usize>,
        json: bool,
    },
    Diff {
        before: Option<String>,
        after: Option<String>,
        output: OutputRequest,
    },
}

#[derive(Debug, PartialEq)]
pub struct RunRequest {
    pub command: Vec<String>,
    /// `None` decides by what lagtree itself is connected to.
    pub mode: Option<IoMode>,
    pub gutter: bool,
    pub summary_only: bool,
    pub runs: usize,
    pub warmup: usize,
    pub amber_ms: f64,
    pub red_ms: f64,
    pub output: OutputRequest,
}

/// How to present a trace or a comparison.
#[derive(Debug, Clone, PartialEq)]
pub struct OutputRequest {
    pub exports: Exports,
    /// 0 means all.
    pub max_lanes: usize,
    pub max_stalls: usize,
    pub collapse: bool,
    pub ascii: bool,
    pub color: ColorChoice,
}

/// Parse the arguments of the process, including the program name.
pub fn parse(args: Vec<OsString>) -> Result<Request, clap::Error> {
    let words: Vec<String> =
        args.iter().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();
    if words.is_empty() {
        // Only here: for `lagtree --` there is a better message than the whole help.
        Cli::command().arg_required_else_help(true).try_get_matches_from(&args)?;
    }
    let cli = Cli::try_parse_from(args).map_err(|e| explain(e, &words))?;
    let (run, explicit) = match cli.action {
        None => (cli.run, false),
        Some(_) if words[0].starts_with('-') => return Err(options_first(&words)),
        Some(Action::Run(run)) => (run, true),
        Some(Action::Last(args)) => {
            let output = report_request(args)?;
            return Ok(Request::Show { reference: "last".to_string(), output });
        }
        Some(Action::Replay(args)) => {
            let output = report_request(args.report)?;
            return Ok(Request::Show { reference: args.trace, output });
        }
        Some(Action::List(args)) => {
            let limit = (args.limit > 0).then_some(args.limit as usize);
            return Ok(Request::List { limit, json: args.json });
        }
        Some(Action::Diff(args)) => {
            if let (None, Some(mistake)) = (&args.after, swallowed_run(&words)) {
                return Err(mistake);
            }
            let output = output_request(args.exports, None, args.view, true)?;
            return Ok(Request::Diff { before: args.before, after: args.after, output });
        }
    };
    if run.command.is_empty() {
        return Err(missing_command(&words, explicit));
    }
    run_request(run).map(Request::Run)
}

fn run_request(args: RunArgs) -> Result<RunRequest, clap::Error> {
    let (amber_ms, red_ms) = thresholds(args.threshold, args.red_threshold).map_err(usage)?;
    let mode = match (args.pipe, args.pty) {
        (true, _) => Some(IoMode::Pipe),
        (_, true) => Some(IoMode::Pty),
        _ => None,
    };
    Ok(RunRequest {
        command: args.command,
        mode,
        gutter: !args.no_gutter,
        summary_only: args.summary_only,
        runs: args.runs as usize,
        warmup: args.warmup as usize,
        amber_ms,
        red_ms,
        output: report_request(args.report)?,
    })
}

fn report_request(args: ReportArgs) -> Result<OutputRequest, clap::Error> {
    output_request(args.exports, args.output, args.view, !args.lanes.no_collapse)
}

fn output_request(
    exports: ExportArgs,
    trace_file: Option<PathBuf>,
    view: ViewArgs,
    collapse: bool,
) -> Result<OutputRequest, clap::Error> {
    let target = |path: Option<PathBuf>| path.map_or(Target::Stdout, |p| Target::from_path(&p));
    let list = [
        exports.json.then_some((Format::Json, Target::Stdout)),
        trace_file.map(|p| (Format::Json, Target::from_path(&p))),
        exports.md.map(|p| (Format::Markdown, target(p))),
        exports.svg.map(|p| (Format::Svg, target(p))),
    ];
    let exports = Exports::new(list.into_iter().flatten().collect()).map_err(usage)?;
    let (max_lanes, max_stalls) = match view.top {
        None => (DEFAULT_LANES, DEFAULT_STALLS),
        Some(0) => (0, NO_LIMIT),
        Some(n) => (n as usize, n as usize),
    };
    let ViewArgs { ascii, color, .. } = view;
    Ok(OutputRequest { exports, max_lanes, max_stalls, collapse, ascii, color })
}

fn milliseconds(text: &str) -> Result<f64, String> {
    match text.parse::<f64>() {
        Ok(ms) if ms.is_finite() && ms >= 0.0 => Ok(ms),
        _ => Err("expected a number of milliseconds, 0 or more".to_string()),
    }
}

/// The amber and the red level. Red is never below amber.
fn thresholds(amber: Option<f64>, red: Option<f64>) -> Result<(f64, f64), String> {
    let amber_ms = amber.unwrap_or(DEFAULT_AMBER_MS);
    let red_ms = red.unwrap_or(DEFAULT_RED_MS.max(amber_ms));
    if red_ms < amber_ms {
        let default = if amber.is_none() { " (the default)" } else { "" };
        return Err(format!(
            "--red-threshold {red_ms} is below --threshold {amber_ms}{default}, \
             it must be the larger one"
        ));
    }
    Ok((amber_ms, red_ms))
}

fn usage(message: impl std::fmt::Display) -> clap::Error {
    clap::Error::raw(ErrorKind::ValueValidation, format!("{message}\n"))
}

/// Replace errors that are typical for a forgotten `--` with the command that works.
fn explain(mut error: clap::Error, words: &[String]) -> clap::Error {
    // Recommends `-- --option`, which makes no sense for a mistyped option of ours.
    error.remove(ContextKind::Suggested);
    let saved_run_command = SAVED_RUN_COMMANDS.contains(&words[0].as_str());
    match error.kind() {
        ErrorKind::MissingRequiredArgument if saved_run_command => {
            swallowed_run(words).unwrap_or(error)
        }
        ErrorKind::UnknownArgument | ErrorKind::InvalidSubcommand if !saved_run_command => {
            let unknown_option = error
                .context()
                .any(|(_, value)| matches!(value, ContextValue::String(s) if s.starts_with('-')));
            match first_plain_word(words) {
                Some(at) if !unknown_option => forgotten_separator(words, at),
                _ => error,
            }
        }
        _ => error,
    }
}

/// The first argument before `--` that is neither an option nor the value of one.
fn first_plain_word(words: &[String]) -> Option<usize> {
    let mut cli = Cli::command();
    cli.build();
    let mut at = usize::from(words.first().is_some_and(|w| w == "run"));
    while let Some(word) = words.get(at).filter(|w| *w != "--") {
        if !word.starts_with('-') {
            return Some(at);
        }
        at += 1;
        let values = cli.get_arguments().find(|a| is_option(a, word)).and_then(Arg::get_num_args);
        let takes_next = match values.map(|v| (v.min_values(), v.max_values())) {
            None | Some((_, 0)) => false,
            // An optional file name. `npm` in `--md npm run build` is none.
            Some((0, _)) => words.get(at).is_some_and(|next| next.contains(['.', '/', '\\'])),
            Some(_) => true,
        };
        at += usize::from(takes_next);
    }
    None
}

fn is_option(arg: &Arg, word: &str) -> bool {
    match word.strip_prefix("--") {
        Some(long) => arg.get_long() == Some(long),
        None => word.strip_prefix('-').is_some_and(|s| {
            let mut chars = s.chars();
            chars.next() == arg.get_short() && arg.get_short().is_some() && chars.next().is_none()
        }),
    }
}

fn forgotten_separator(words: &[String], at: usize) -> clap::Error {
    let word = &words[at];
    let mut fixed = words.to_vec();
    fixed.insert(at, "--".to_string());
    let mut message = format!(
        "'{word}' is not a lagtree command. To run it as a program, put -- in front of it:\n\n  \
         {}\n",
        command_line(&fixed)
    );
    let close = SAVED_RUN_COMMANDS.iter().find(|c| one_typo_apart(c, word));
    if let Some(close) = close {
        message.push_str(&format!("\nOr did you mean `lagtree {close}`?\n"));
    } else if names_a_run(word) {
        message.push_str(&format!("\nOr did you mean `lagtree replay {word}`?\n"));
    }
    clap::Error::raw(ErrorKind::InvalidSubcommand, message)
}

/// `lagtree --md last` instead of `lagtree last --md`.
fn options_first(words: &[String]) -> clap::Error {
    let known = |w: &String| w == "run" || SAVED_RUN_COMMANDS.contains(&w.as_str());
    let at = first_plain_word(words).filter(|&i| known(&words[i]));
    let at = at.or_else(|| words.iter().position(known)).unwrap_or(0);
    let (options, rest) = words.split_at(at);
    let fixed = [&rest[..1], options, &rest[1..]].concat();
    let message =
        format!("options go after the subcommand '{}':\n\n  {}\n", rest[0], command_line(&fixed));
    clap::Error::raw(ErrorKind::ArgumentConflict, message)
}

fn missing_command(words: &[String], explicit: bool) -> clap::Error {
    // `lagtree --md npm`: the program was taken for a file name.
    if let Some(at) = first_plain_word(words) {
        return match SAVED_RUN_COMMANDS.contains(&words[at].as_str()) {
            true => options_first(words),
            false => forgotten_separator(words, at),
        };
    }
    let place = if words.iter().any(|w| w == "--") { "after --" } else { "to run" };
    let run = if explicit { "run " } else { "" };
    clap::Error::raw(
        ErrorKind::MissingRequiredArgument,
        format!("no command {place}, expected for example:\n\n  lagtree {run}-- npm run build\n"),
    )
}

/// `lagtree diff --md last~1 last` would write a report to a file called `last~1`.
fn swallowed_run(words: &[String]) -> Option<clap::Error> {
    let (option, value) = words
        .windows(2)
        .map(|w| (&w[0], &w[1]))
        .take_while(|(option, _)| *option != "--")
        .find(|(option, value)| {
            matches!(option.as_str(), "--md" | "--svg" | "-o" | "--output") && names_a_run(value)
        })?;
    Some(clap::Error::raw(
        ErrorKind::ArgumentConflict,
        format!(
            "{option} takes '{value}' as the file to write. Put runs in front of the options:\n\n  \
             lagtree {} {value} ... {option}\n",
            words[0]
        ),
    ))
}

fn names_a_run(text: &str) -> bool {
    let hex_or_dash = |b: u8| b.is_ascii_hexdigit() || b == b'-';
    text == "last"
        || text.starts_with("last~")
        || time::is_run_id(text)
        || (text.len() >= 4 && text.bytes().all(hex_or_dash))
        || Path::new(text).extension().is_some_and(|e| e.eq_ignore_ascii_case("json"))
}

fn one_typo_apart(a: &str, b: &str) -> bool {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let same_start = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let (a, b) = (&a[same_start..], &b[same_start..]);
    let same_end = a.iter().rev().zip(b.iter().rev()).take_while(|(x, y)| x == y).count();
    let (a, b) = (&a[..a.len() - same_end], &b[..b.len() - same_end]);
    match (a, b) {
        ([x1, x2], [y1, y2]) => x1 == y2 && x2 == y1,
        _ => a.len() <= 1 && b.len() <= 1,
    }
}

/// A lagtree command line that can be pasted into a shell.
fn command_line(words: &[String]) -> String {
    format!("lagtree {}", shell_words(words))
}

/// Join arguments and quote those that a shell would not pass on as they are.
pub fn shell_words(words: &[String]) -> String {
    let safe = |c: char| c.is_alphanumeric() || "-_./:=,+@%~^".contains(c);
    let quote = |w: &String| {
        if !w.is_empty() && w.chars().all(|c| safe(c) || (cfg!(windows) && c == '\\')) {
            w.clone()
        } else if cfg!(windows) {
            format!("\"{}\"", w.replace('"', "\\\""))
        } else {
            format!("'{}'", w.replace('\'', "'\\''"))
        }
    };
    words.iter().map(quote).collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_line(line: &str) -> Result<Request, clap::Error> {
        let words = ["lagtree"].into_iter().chain(line.split_whitespace());
        parse(words.map(OsString::from).collect())
    }

    fn run(line: &str) -> RunRequest {
        match parse_line(line) {
            Ok(Request::Run(run)) => run,
            other => panic!("{line}: {other:?}"),
        }
    }

    fn output(line: &str) -> OutputRequest {
        match parse_line(line) {
            Ok(Request::Show { output, .. } | Request::Diff { output, .. }) => output,
            other => panic!("{line}: {other:?}"),
        }
    }

    fn error(line: &str) -> String {
        let error = parse_line(line).expect_err(line);
        assert_eq!(error.exit_code(), 2, "{line}");
        error.to_string()
    }

    fn exports(list: &[(Format, Target)]) -> Exports {
        Exports::new(list.to_vec()).unwrap()
    }

    #[test]
    fn definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn plain_run_with_defaults() {
        let r = run("-- cargo build --release");
        assert_eq!(r.command, ["cargo", "build", "--release"]);
        assert_eq!((r.mode, r.gutter, r.summary_only), (None, true, false));
        assert_eq!((r.runs, r.warmup, r.amber_ms, r.red_ms), (1, 0, 500.0, 2000.0));
        assert_eq!((r.output.max_lanes, r.output.max_stalls), (12, 5));
        assert!(r.output.collapse && !r.output.ascii && !r.output.exports.use_stdout());
    }

    #[test]
    fn run_is_optional() {
        for options in ["", "--pipe --no-gutter", "--runs 3 --warmup 1", "--md a.md --json"] {
            let line = format!("{options} -- x --pty -- y");
            assert_eq!(run(&line), run(&format!("run {line}")));
        }
    }

    #[test]
    fn everything_after_the_separator_belongs_to_the_command() {
        for program in ["last", "list", "run", "diff", "help", "--help", "--version", "--"] {
            assert_eq!(run(&format!("-- {program} --json")).command, [program, "--json"]);
            assert_eq!(run(&format!("run -- {program} --json")).command, [program, "--json"]);
        }
        assert_eq!(run("-- make -- -j4").command, ["make", "--", "-j4"]);
    }

    #[test]
    fn options_with_optional_values() {
        let md = |line: &str| run(line).output.exports;
        assert_eq!(md("--md -- x"), exports(&[(Format::Markdown, Target::Stdout)]));
        assert_eq!(md("--md - -- x"), exports(&[(Format::Markdown, Target::Stdout)]));
        let file = exports(&[(Format::Markdown, Target::File("a.md".into()))]);
        assert_eq!(md("--md a.md -- x"), file);
        assert_eq!(md("--md=a.md -- x"), file);
        assert_eq!(md("-o t.json -- x"), exports(&[(Format::Json, Target::File("t.json".into()))]));
        assert_eq!(md("-o - -- x"), md("--json -- x"));
    }

    #[test]
    fn one_export_on_stdout() {
        for line in ["--md --svg -- x", "--json --md -- x", "last --svg --json", "diff --md --svg"]
        {
            assert!(error(line).contains("only one of --json, --md and --svg"), "{line}");
        }
        assert!(error("--json -o - -- x").contains("only one of"));
        assert!(error("--md a --svg a -- x").contains("overwrite a"));
        assert!(run("--md a.md --svg b.svg --json -- x").output.exports.use_stdout());
    }

    #[test]
    fn top_sets_both_limits() {
        let limits = |line: &str| (output(line).max_lanes, output(line).max_stalls);
        assert_eq!(limits("last --top 3"), (3, 3));
        assert_eq!(limits("diff --top 0"), (0, NO_LIMIT));
        assert_eq!(limits("replay x.json"), (12, 5));
    }

    #[test]
    fn modes_exclude_each_other() {
        assert_eq!(run("--pipe -- x").mode, Some(IoMode::Pipe));
        assert_eq!(run("--pty -- x").mode, Some(IoMode::Pty));
        assert!(error("--pipe --pty -- x").contains("cannot be used with"));
    }

    #[test]
    fn numbers_are_validated() {
        for line in [
            "--runs 0 -- x",
            "--runs 1001 -- x",
            "--runs -1 -- x",
            "--runs two -- x",
            "--warmup -1 -- x",
            "--threshold -1 -- x",
            "--threshold nan -- x",
            "--threshold inf -- x",
            "--red-threshold 1e999 -- x",
            "--threshold= -- x",
            "--top -1 -- x",
            "list --limit x",
        ] {
            error(line);
        }
        assert_eq!(run("--runs 1000 --warmup 0 -- x").runs, 1000);
        assert_eq!(run("--threshold 0.5 -- x").amber_ms, 0.5);
    }

    #[test]
    fn red_is_never_below_amber() {
        assert_eq!(thresholds(None, None), Ok((500.0, 2000.0)));
        assert_eq!(thresholds(Some(100.0), None), Ok((100.0, 2000.0)));
        assert_eq!(thresholds(Some(3000.0), None), Ok((3000.0, 3000.0)));
        assert_eq!(thresholds(Some(700.0), Some(700.0)), Ok((700.0, 700.0)));
        assert!(thresholds(Some(700.0), Some(600.0)).is_err());
        assert!(thresholds(None, Some(300.0)).unwrap_err().contains("500 (the default)"));
    }

    #[test]
    fn no_arguments_show_the_help() {
        let e = parse_line("").unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.use_stderr() && e.to_string().starts_with("Show where"), "{e}");
        assert!(e.to_string().contains("Examples:"));
        assert_eq!(parse_line("--help").unwrap_err().exit_code(), 0);
        let version = parse_line("--version").unwrap_err();
        assert_eq!(version.to_string(), format!("lagtree {}\n", env!("CARGO_PKG_VERSION")));
    }

    #[test]
    fn a_forgotten_separator_is_suggested() {
        for (line, suggestion) in [
            ("cargo build", "lagtree -- cargo build"),
            ("cargo", "lagtree -- cargo"),
            ("run cargo build", "lagtree run -- cargo build"),
            ("cargo test -- --nocapture", "lagtree -- cargo test -- --nocapture"),
            ("cargo build --release", "lagtree -- cargo build --release"),
            ("--pipe make all", "lagtree --pipe -- make all"),
            ("--runs 5 5", "lagtree --runs 5 -- 5"),
            ("--runs=5 make", "lagtree --runs=5 -- make"),
            ("-o out.json make", "lagtree -o out.json -- make"),
            ("--md npm run build", "lagtree --md -- npm run build"),
            ("--md npm", "lagtree --md -- npm"),
            ("--md out.md npm test", "lagtree --md out.md -- npm test"),
        ] {
            let text = error(line);
            assert!(text.contains(&format!("\n  {suggestion}\n")), "{line}: {text}");
        }
        assert!(error("lsit").contains("did you mean `lagtree list`"));
        assert!(error("last~1").contains("did you mean `lagtree replay last~1`"));
        assert!(error("trace.json").contains("did you mean `lagtree replay trace.json`"));
        assert!(!error("make").contains("did you mean"));
    }

    #[test]
    fn suggestions_are_quoted() {
        let words = ["sh", "-c", "a b", ""].map(String::from);
        let text = command_line(&words);
        let expected =
            if cfg!(windows) { "lagtree sh -c \"a b\" \"\"" } else { "lagtree sh -c 'a b' ''" };
        assert_eq!(text, expected);
    }

    #[test]
    fn unknown_options_are_not_taken_for_programs() {
        let text = error("--frobnicate -- x");
        assert!(text.contains("'--frobnicate'") && !text.contains("tip:"), "{text}");
        assert!(error("--run 2 -- x").contains("'--runs'"));
        assert!(error("--pipe --frobnicate -- x").contains("unexpected argument '--frobnicate'"));
        assert!(error("last --pipe").contains("'--pipe'"));
        assert!(error("last extra").contains("'extra'"));
    }

    #[test]
    fn a_missing_command_is_explained() {
        assert!(error("--").contains("no command after --"));
        assert!(error("run --").contains("lagtree run -- npm run build"));
        assert!(error("run").contains("no command to run"));
        assert!(error("--pipe").contains("no command to run"));
    }

    #[test]
    fn options_belong_behind_the_subcommand() {
        assert!(error("--ascii last").contains("\n  lagtree last --ascii\n"));
        assert!(error("--md last").contains("\n  lagtree last --md\n"));
        assert!(error("--top 3 diff a b").contains("\n  lagtree diff --top 3 a b\n"));
    }

    #[test]
    fn saved_runs() {
        match parse_line("replay a.json --no-collapse --ascii --color never").unwrap() {
            Request::Show { reference, output } => {
                assert_eq!(reference, "a.json");
                assert!(!output.collapse && output.ascii);
                assert_eq!(output.color, ColorChoice::Never);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(parse_line("list").unwrap(), Request::List { limit: Some(20), json: false });
        assert_eq!(
            parse_line("list --limit 0 --json").unwrap(),
            Request::List { limit: None, json: true }
        );
        for (line, expected) in [
            ("diff", (None, None)),
            ("diff a", (Some("a"), None)),
            ("diff a b --md", (Some("a"), Some("b"))),
        ] {
            let Request::Diff { before, after, .. } = parse_line(line).unwrap() else { panic!() };
            assert_eq!((before.as_deref(), after.as_deref()), expected);
        }
        assert!(error("replay").contains("<TRACE>"));
    }

    #[test]
    fn saved_runs_can_be_written_to_a_file() {
        let file = exports(&[(Format::Json, Target::File("a.json".into()))]);
        for line in ["last -o a.json", "replay 3f9a --output a.json", "replay b.json -o a.json"] {
            assert_eq!(output(line).exports, file, "{line}");
        }
        assert_eq!(output("last -o -").exports, output("last --json").exports);
        assert!(error("last -o a --md a").contains("overwrite a"));
        assert!(error("diff -o a.json").contains("'-o'"));
    }

    #[test]
    fn exports_do_not_swallow_runs() {
        for line in [
            "diff --md last~1 last",
            "diff --svg a.json b.json",
            "diff last~1 --md last",
            "diff --md 3f9a",
            "replay --md trace.json",
            "replay -o trace.json",
        ] {
            assert!(error(line).contains("Put runs in front of the options"), "{line}");
        }
        assert!(parse_line("diff last~1 last --md feed").is_ok());
        assert!(parse_line("diff --md=last").is_ok());
        assert!(parse_line("diff --md report.md").is_ok());
        assert!(parse_line("replay a.json --md b.md").is_ok());
    }

    #[test]
    fn typos() {
        assert!(one_typo_apart("list", "lsit"));
        assert!(one_typo_apart("list", "lst"));
        assert!(one_typo_apart("last", "lasst"));
        assert!(one_typo_apart("diff", "dift"));
        assert!(!one_typo_apart("list", "ls"));
        assert!(!one_typo_apart("diff", "make"));
    }
}

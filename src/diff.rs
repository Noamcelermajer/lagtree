//! Comparison of two traces.

use std::collections::{BTreeMap, HashMap, VecDeque};

use serde::Serialize;

use crate::analyze::{self, lanes_by_name, Lane, NamedLane};
use crate::model::{CaptureMethod, IoMode, StallEvent, Trace};
use crate::render::format;

/// Of the comparison as JSON. The field conventions are those of [`crate::model`].
pub const DIFF_SCHEMA_VERSION: u32 = 1;
/// Changes below this are noise in any comparison.
pub const MIN_CHANGE_MS: f64 = 10.0;
/// Without a limit, a tiny stall threshold would turn every line of output into a wait.
const MAX_STALLS: usize = 100;

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct BeforeAfter<T> {
    pub before: T,
    pub after: T,
}

pub type Delta = BeforeAfter<f64>;

impl<T> BeforeAfter<T> {
    pub fn new(before: T, after: T) -> Self {
        Self { before, after }
    }
}

impl Delta {
    /// Positive means "got bigger", i.e. slower or heavier.
    pub fn change(&self) -> f64 {
        self.after - self.before
    }

    /// Relative change in percent, `None` if there is nothing to compare against.
    pub fn percent(&self) -> Option<f64> {
        (self.before.abs() > f64::EPSILON).then(|| self.change() / self.before * 100.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Range {
    pub min: f64,
    pub max: f64,
}

/// How much the wall time change can be trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Confidence {
    /// At least one side is a single run, so normal variance cannot be ruled out.
    SingleRun,
    /// Repeated runs on both sides and their ranges overlap.
    WithinNoise,
    /// The ranges are apart, but with so few runs that happens by chance as well.
    FewRuns,
    /// Repeated runs on both sides and every run of one side beats the other.
    Clear,
}

/// All processes with the same label, before and after.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GroupDiff {
    pub name: String,
    pub count: BeforeAfter<usize>,
    /// Time during which at least one process of the group was running.
    pub busy_ms: Delta,
    pub cpu_ms: Delta,
    pub peak_rss_bytes: Delta,
    pub io_bytes: Delta,
    /// The processes did next to nothing but wait for others, in both traces, and the time
    /// they did not wait does not explain the change either. The reports leave them out,
    /// because the others say where the time changed.
    pub only_waited: bool,
}

/// Summary of one side.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Side {
    pub id: String,
    pub started_at_utc: String,
    pub command: String,
    pub exit_code: i32,
    /// Stopped by the user. The exit code does not always tell.
    pub interrupted: bool,
    /// Number of measured runs behind the wall time.
    pub runs: usize,
    /// Fastest and slowest of several runs, `None` for a single run.
    pub wall_range_ms: Option<Range>,
    pub os: String,
    pub arch: String,
    pub cpus: u32,
    pub io_mode: IoMode,
    pub capture_method: CaptureMethod,
}

/// A wait for output that was long on at least one side.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StallDiff {
    /// The line it waited for, `None` for the exit of the command.
    pub waiting_for: Option<String>,
    /// `None` on a side that has no such line.
    pub duration_ms: BeforeAfter<Option<f64>>,
    /// The side without a duration did not record all of its lines, so nobody knows
    /// whether the wait is really missing there.
    pub incomplete: bool,
    /// Name of the main process active during the longer one of the two waits.
    pub culprit: Option<String>,
}

impl StallDiff {
    pub fn change_ms(&self) -> f64 {
        self.duration_ms.after.unwrap_or(0.0) - self.duration_ms.before.unwrap_or(0.0)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TraceDiff {
    pub schema_version: u32,
    pub before: Side,
    pub after: Side,
    pub same_command: bool,
    /// Median wall time where several runs exist.
    pub wall_ms: Delta,
    pub confidence: Confidence,
    pub cpu_ms: Delta,
    pub peak_rss_bytes: Delta,
    pub io_bytes: Delta,
    pub processes: BeforeAfter<usize>,
    /// Sorted by the size of the busy time change, largest first. Complete; renderers cut.
    pub groups: Vec<GroupDiff>,
    /// Sorted by the size of the change, largest first. At most [`MAX_STALLS`].
    pub stalls: Vec<StallDiff>,
}

impl TraceDiff {
    /// One honest sentence about how reliable the comparison is.
    pub fn confidence_note(&self) -> String {
        let (Some(before), Some(after)) = (self.before.wall_range_ms, self.after.wall_range_ms)
        else {
            let sides = match (self.before.wall_range_ms, self.after.wall_range_ms) {
                (Some(_), None) => "after the change",
                (None, Some(_)) => "before the change",
                _ => "on each side",
            };
            return format!(
                "Single run {sides}: differences of a few percent are usually noise. \
                 Use --runs 5 on both sides for a median."
            );
        };
        let range =
            |r: Range| format!("{} to {}", format::duration(r.min), format::duration(r.max));
        let ranges = format!("before {}, after {}", range(before), range(after));
        let doubt = match self.confidence {
            Confidence::Clear => "",
            Confidence::FewRuns => ", but with so few runs that can still be chance",
            Confidence::WithinNoise | Confidence::SingleRun => {
                return format!(
                    "The run times overlap ({ranges}), so the difference may be nothing but noise."
                )
            }
        };
        let word = if after.max < before.min { "faster" } else { "slower" };
        format!("Every run after the change was {word} than every run before it ({ranges}){doubt}.")
    }

    /// How the two runs were recorded differently, and what that does to the numbers.
    pub fn unlike_conditions(&self) -> Vec<String> {
        let (before, after) = (&self.before, &self.after);
        let mut notes = Vec::new();
        if before.io_mode != after.io_mode {
            notes.push(
                "one run used a terminal and the other one pipes, which changes how fast output \
                 is; add --pty or --pipe to both"
                    .to_string(),
            );
        }
        if (&before.os, &before.arch) != (&after.os, &after.arch) {
            notes.push(format!(
                "the runs are from different systems, {} {} and {} {}",
                before.os, before.arch, after.os, after.arch
            ));
        }
        if before.cpus != after.cpus {
            notes
                .push(format!("the number of CPUs changed from {} to {}", before.cpus, after.cpus));
        }
        if before.capture_method != after.capture_method {
            notes.push(format!(
                "the processes were captured by {} and by {}: I/O is not counted in the same way, \
                 and polling can miss short processes",
                before.capture_method.label(),
                after.capture_method.label()
            ));
        }
        notes
    }
}

/// How likely `n` and `m` runs of the very same program end up in two separate groups.
fn chance_of_separation(n: usize, m: usize) -> f64 {
    2.0 * (1..=n).fold(1.0, |p, i| p * i as f64 / (m + i) as f64)
}

pub fn diff(before: &Trace, after: &Trace) -> TraceDiff {
    let (before_side, after_side) = (side(before), side(after));
    TraceDiff {
        schema_version: DIFF_SCHEMA_VERSION,
        same_command: before.command == after.command,
        wall_ms: Delta::new(before.typical_wall_ms(), after.typical_wall_ms()),
        confidence: confidence(&before_side, &after_side),
        cpu_ms: Delta::new(before.total_cpu_ms, after.total_cpu_ms),
        peak_rss_bytes: Delta::new(before.peak_rss_bytes as f64, after.peak_rss_bytes as f64),
        io_bytes: Delta::new(before.total_io_bytes as f64, after.total_io_bytes as f64),
        processes: BeforeAfter::new(before.processes.len(), after.processes.len()),
        groups: diff_groups(before, after),
        stalls: diff_stalls(before, after),
        before: before_side,
        after: after_side,
    }
}

fn side(trace: &Trace) -> Side {
    let repeated = trace.multi_run.as_ref().filter(|m| m.runs > 1);
    Side {
        id: trace.id.clone(),
        started_at_utc: trace.started_at_utc.clone(),
        command: trace.command_line(),
        exit_code: trace.exit_code,
        interrupted: trace.interrupted,
        runs: repeated.map_or(1, |m| m.runs),
        wall_range_ms: repeated.map(|m| Range { min: m.min_ms, max: m.max_ms }),
        os: trace.os.clone(),
        arch: trace.arch.clone(),
        cpus: trace.cpus,
        io_mode: trace.io_mode,
        capture_method: trace.capture_method,
    }
}

fn confidence(before: &Side, after: &Side) -> Confidence {
    let (Some(b), Some(a)) = (before.wall_range_ms, after.wall_range_ms) else {
        return Confidence::SingleRun;
    };
    if a.max >= b.min && b.max >= a.min {
        Confidence::WithinNoise
    } else if chance_of_separation(before.runs, after.runs) > 0.05 {
        Confidence::FewRuns
    } else {
        Confidence::Clear
    }
}

fn diff_groups(before: &Trace, after: &Trace) -> Vec<GroupDiff> {
    let mut pairs: BTreeMap<String, [Option<NamedLane>; 2]> = BTreeMap::new();
    for (i, trace) in [before, after].into_iter().enumerate() {
        for named in lanes_by_name(trace) {
            let pair = pairs.entry(named.lane.name.clone()).or_default();
            pair[i] = Some(named);
        }
    }
    let mut groups: Vec<GroupDiff> = pairs
        .into_iter()
        .map(|(name, [before, after])| {
            let own = |side: &Option<NamedLane>| side.as_ref().map_or(0.0, |n| n.own_ms);
            let own_change = own(&after) - own(&before);
            let only_waited = before.iter().chain(&after).all(|n| n.only_waited);
            let (before, after) = (before.map(|b| b.lane), after.map(|a| a.lane));
            let delta = |value: fn(&Lane) -> f64| {
                Delta::new(before.as_ref().map_or(0.0, value), after.as_ref().map_or(0.0, value))
            };
            let count = |lane: &Option<Lane>| lane.as_ref().map_or(0, |l| l.count);
            let busy_ms = delta(|l| l.busy_ms);
            // Own time that changed the other way explains nothing.
            let explained = own_change * busy_ms.change().signum();
            GroupDiff {
                name,
                count: BeforeAfter::new(count(&before), count(&after)),
                busy_ms,
                cpu_ms: delta(|l| l.cpu_ms),
                peak_rss_bytes: delta(|l| l.peak_rss_bytes as f64),
                io_bytes: delta(|l| l.io_bytes as f64),
                only_waited: only_waited
                    && explained <= (busy_ms.change().abs() / 2.0).max(MIN_CHANGE_MS),
            }
        })
        .collect();
    let size = |d: &Delta| d.change().abs();
    groups.sort_by(|a, b| {
        size(&b.busy_ms)
            .total_cmp(&size(&a.busy_ms))
            .then_with(|| size(&b.cpu_ms).total_cmp(&size(&a.cpu_ms)))
    });
    groups
}

/// A line of output or the exit, and how long the command was silent before it.
struct Wait<'a> {
    /// The line without blanks around it, `None` for the exit.
    line: Option<&'a str>,
    /// The line as [`normalise`] leaves it, empty for the exit.
    words: String,
    ms: f64,
    is_long: bool,
    /// Only there if the trace lists it as a stall.
    stall: Option<&'a StallEvent>,
}

/// All waits of a run in the order of time. Long are those of at least `min_ms`.
fn waits(trace: &Trace, min_ms: f64) -> Vec<Wait<'_>> {
    // The stalls end with one of the lines, or with the exit. The tolerance is for the
    // last digit, which JSON does not always keep.
    let ended_by = |s: &StallEvent| trace.lines.partition_point(|l| l.ts_ms < s.end_ms - 1e-3);
    let stalls: HashMap<usize, &StallEvent> =
        trace.stalls.iter().map(|s| (ended_by(s), s)).collect();

    let mut waits = Vec::new();
    // Blank lines are not worth showing, so a wait for one counts for the text below it.
    let mut longest: Option<analyze::Window> = None;
    for window in analyze::windows(&trace.lines, trace.wall_ms) {
        let line = trace.lines.get(window.line).map(|l| l.text.trim());
        let window = match longest.take() {
            Some(longest) if longest.duration_ms() >= window.duration_ms() => longest,
            _ => window,
        };
        if line == Some("") {
            longest = Some(window);
            continue;
        }
        waits.push(Wait {
            line,
            words: line.map_or(String::new(), normalise),
            ms: window.duration_ms(),
            is_long: window.lasts(min_ms),
            stall: stalls.get(&window.line).copied(),
        });
    }
    waits
}

/// Compares the waits that are long enough for a stall on at least one side. The other
/// side is looked up in the recorded lines, because a wait that only dropped below the
/// threshold is not gone.
fn diff_stalls(before: &Trace, after: &Trace) -> Vec<StallDiff> {
    // With different thresholds, only the higher one treats both sides alike.
    let min_ms = before.stall_threshold_ms.max(after.stall_threshold_ms);
    let (waits_before, waits_after) = (waits(before, min_ms), waits(after, min_ms));
    let mut stalls: Vec<StallDiff> = match_waits(&waits_before, &waits_after)
        .into_iter()
        .filter(|(b, a)| [b, a].into_iter().flatten().any(|w| w.is_long))
        .filter_map(|(b, a)| {
            // The longer one of a pair says more about what the time was spent on.
            let (main, other) = match (b, a) {
                (Some(b), Some(a)) if b.ms > a.ms => (b, Some(a)),
                (b, Some(a)) => (a, b),
                (b, None) => (b?, None),
            };
            let stall = main.stall.or(other.and_then(|w| w.stall));
            Some(StallDiff {
                waiting_for: main.line.map(str::to_string),
                duration_ms: BeforeAfter::new(b.map(|w| w.ms), a.map(|w| w.ms)),
                incomplete: (b.is_none() && before.dropped_lines > 0)
                    || (a.is_none() && after.dropped_lines > 0),
                culprit: stall.and_then(|s| s.active_processes.first()).map(|c| c.name.clone()),
            })
        })
        .collect();
    stalls.sort_by(|a, b| b.change_ms().abs().total_cmp(&a.change_ms().abs()));
    stalls.truncate(MAX_STALLS);
    stalls
}

type WaitPair<'a> = (Option<&'a Wait<'a>>, Option<&'a Wait<'a>>);

/// Pair up the waits for the same line, one to one. Those without a counterpart are
/// returned alone.
fn match_waits<'a>(before: &'a [Wait], after: &'a [Wait]) -> Vec<WaitPair<'a>> {
    // From strict to lenient. The line before the silence tells apart several waits for
    // the same text.
    let keys: [fn(&[Wait], usize) -> String; 5] = [
        |waits, i| format!("{}\n{}", waits[i].line.unwrap_or_default(), words_before(waits, i)),
        |waits, i| waits[i].line.unwrap_or_default().to_string(),
        |waits, i| format!("{}\n{}", waits[i].words, words_before(waits, i)),
        |waits, i| waits[i].words.clone(),
        |waits, i| without_digits(&format!("{}\n{}", waits[i].words, words_before(waits, i))),
    ];
    let mut partners: Vec<Option<usize>> = vec![None; before.len()];
    let mut taken = vec![false; after.len()];
    for key in keys {
        // If a text shows up many times, the long waits for it belong together.
        for only_long in [true, false] {
            let mut candidates: HashMap<String, VecDeque<usize>> = HashMap::new();
            for (i, wait) in after.iter().enumerate() {
                if !taken[i] && (wait.is_long || !only_long) {
                    candidates.entry(key(after, i)).or_default().push_back(i);
                }
            }
            for (i, partner) in partners.iter_mut().enumerate() {
                if partner.is_none() && (before[i].is_long || !only_long) {
                    *partner = candidates.get_mut(&key(before, i)).and_then(VecDeque::pop_front);
                    partner.iter().for_each(|&i| taken[i] = true);
                }
            }
        }
    }
    let pairs = before.iter().zip(partners).map(|(b, a)| (Some(b), a.map(|i| &after[i])));
    let alone = after.iter().zip(taken).filter(|(_, taken)| !taken).map(|(a, _)| (None, Some(a)));
    pairs.chain(alone).collect()
}

/// [`Wait::words`] of the line before this one, empty at the start.
fn words_before<'a>(waits: &'a [Wait], i: usize) -> &'a str {
    i.checked_sub(1).map_or("", |previous| &waits[previous].words)
}

fn without_digits(text: &str) -> String {
    text.chars().filter(|c| !c.is_ascii_digit()).collect()
}

/// Reduce a line of output to what stays the same from run to run. Numbers, versions,
/// durations, sizes and hashes become `#`, paths shrink to their last component, and
/// punctuation disappears. Digits inside a word stay: `sha1` is not `sha2`.
fn normalise(text: &str) -> String {
    let mut words: Vec<String> = Vec::new();
    for token in text.split_whitespace() {
        let token = token.trim_end_matches(['/', '\\']);
        let token = token.rsplit(['/', '\\']).next().unwrap_or(token);
        let token = token.trim_matches(|c: char| !c.is_alphanumeric());
        let parts: Vec<&str> = if is_long_id(token) {
            vec!["0"]
        } else {
            token.split(|c: char| !c.is_alphanumeric() && c != '_').collect()
        };
        for part in parts.into_iter().filter(|p| !p.is_empty()) {
            let after_number = words.last().is_some_and(|w| w == "#");
            if is_variable(part) {
                if !after_number {
                    words.push("#".to_string());
                }
            } else if !(after_number && is_unit(part)) {
                words.push(part.to_lowercase());
            }
        }
    }
    if words.is_empty() {
        // Nothing but punctuation: better compare that than nothing.
        return text.trim().to_string();
    }
    words.join(" ")
}

/// Hashes and UUIDs, which may contain groups that look like ordinary words.
fn is_long_id(token: &str) -> bool {
    token.len() >= 16
        && token.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
        && token.bytes().any(|b| b.is_ascii_digit())
}

fn is_variable(word: &str) -> bool {
    let has = |class: fn(&u8) -> bool| word.as_bytes().iter().any(class);
    if !has(u8::is_ascii_digit) {
        return false;
    }
    let version = word.strip_prefix(['v', 'V']).unwrap_or(word);
    let hex = word.strip_prefix("0x").unwrap_or(word);
    version.bytes().all(|b| b.is_ascii_digit())
        || is_quantity(word)
        || ((word.len() >= 7 || hex != word) && hex.bytes().all(|b| b.is_ascii_hexdigit()))
        // Random identifiers, as in the file names that bundlers generate.
        || (word.len() >= 8 && has(u8::is_ascii_lowercase) && has(u8::is_ascii_uppercase))
}

/// Numbers with units such as `98s`, `3m12s` or `14kB`.
fn is_quantity(word: &str) -> bool {
    let mut rest = word;
    while !rest.is_empty() {
        let unit = rest.trim_start_matches(|c: char| c.is_ascii_digit());
        let end = unit.find(|c: char| c.is_ascii_digit()).unwrap_or(unit.len());
        if unit.len() == rest.len() || !(unit.is_empty() || is_unit(&unit[..end])) {
            return false;
        }
        rest = &unit[end..];
    }
    true
}

fn is_unit(word: &str) -> bool {
    const UNITS: &[&str] = &[
        "ns", "us", "µs", "ms", "s", "sec", "secs", "second", "seconds", "m", "min", "mins",
        "minute", "minutes", "h", "hr", "hrs", "hour", "hours", "b", "kb", "mb", "gb", "kib",
        "mib", "gib", "bytes",
    ];
    UNITS.iter().any(|unit| word.eq_ignore_ascii_case(unit))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analyze::find_stalls;
    use crate::model::{MultiRunStats, ProcessSpan};
    use crate::testdata::{build_trace, faster_build_trace, idle, line, random_trace, span};

    /// A run that printed these lines after the given waits, and then exited.
    fn run(threshold_ms: f64, output: &[(f64, &str)]) -> Trace {
        let mut t = build_trace();
        t.wall_ms = 0.0;
        t.lines.clear();
        for (wait, text) in output {
            t.wall_ms += wait;
            t.lines.push(line(t.wall_ms, *wait, text));
        }
        t.processes = vec![span(1, None, "app", 0.0, t.wall_ms)];
        t.stall_threshold_ms = threshold_ms;
        t.stalls = find_stalls(&t.lines, &t.processes, t.wall_ms, threshold_ms, 50);
        t
    }

    fn with_runs(mut trace: Trace, samples: &[f64]) -> Trace {
        let mut sorted = samples.to_vec();
        sorted.sort_by(f64::total_cmp);
        trace.multi_run = Some(MultiRunStats {
            runs: samples.len(),
            warmup: 1,
            wall_ms_samples: samples.to_vec(),
            median_ms: sorted[sorted.len() / 2],
            min_ms: sorted[0],
            max_ms: sorted[sorted.len() - 1],
        });
        trace
    }

    /// `(waiting_for, before, after)`
    fn summary(stalls: &[StallDiff]) -> Vec<(&str, Option<f64>, Option<f64>)> {
        let round = |ms: Option<f64>| ms.map(f64::round);
        stalls
            .iter()
            .map(|s| {
                let text = s.waiting_for.as_deref().unwrap_or("(exit)");
                (text, round(s.duration_ms.before), round(s.duration_ms.after))
            })
            .collect()
    }

    #[test]
    fn compares_two_builds() {
        let (before, after) = (build_trace(), faster_build_trace());
        let d = diff(&before, &after);
        assert!(d.same_command);
        assert_eq!(d.wall_ms, Delta::new(12_000.0, 7_600.0));
        assert_eq!(d.processes, BeforeAfter::new(20, 19));
        assert_eq!((d.before.runs, d.after.runs), (1, 1));

        let group = |name: &str| d.groups.iter().find(|g| g.name == name).unwrap();
        assert_eq!(d.groups.len(), 4);
        assert_eq!(d.groups[0].name, "cargo");
        assert_eq!(group("rustc").count, BeforeAfter::new(17, 17));
        let fetch = group("git fetch");
        assert_eq!(fetch.count, BeforeAfter::new(1, 0));
        assert_eq!(fetch.busy_ms, Delta::new(2_480.0, 0.0));
        assert_eq!(fetch.busy_ms.percent(), Some(-100.0));
        assert!(d
            .groups
            .windows(2)
            .all(|g| { g[0].busy_ms.change().abs() >= g[1].busy_ms.change().abs() }));

        assert_eq!(
            summary(&d.stalls),
            [
                ("Compiling crate_0 v0.1.0", Some(2_540.0), Some(150.0)),
                ("Finished `dev` profile in 11.98s", Some(3_590.0), Some(1_690.0)),
                ("Compiling crate_9 v0.1.0", Some(2_600.0), Some(2_750.0)),
                ("Compiling app v0.1.0 (/work/app)", Some(2_990.0), Some(2_990.0)),
            ]
        );
        assert_eq!(d.stalls[0].culprit.as_deref(), Some("git fetch"));
        assert_eq!(d.stalls[1].culprit.as_deref(), Some("rustc"));
    }

    #[test]
    fn identical_traces_show_no_change() {
        let d = diff(&build_trace(), &build_trace());
        assert_eq!(d.wall_ms.change(), 0.0);
        assert!(d
            .groups
            .iter()
            .all(|g| g.busy_ms.change() == 0.0 && g.count.before == g.count.after));
        assert_eq!(d.stalls.len(), 4);
        assert!(d.stalls.iter().all(|s| s.change_ms() == 0.0 && !s.incomplete));
        assert!(d.unlike_conditions().is_empty());
    }

    #[test]
    fn groups_add_up_over_the_whole_tree() {
        let mut before = build_trace();
        before.processes = vec![
            span(1, None, "sh", 0.0, 100.0),
            span(2, Some(1), "cc", 0.0, 50.0),
            span(3, Some(2), "cc", 25.0, 75.0),
        ];
        let mut after = before.clone();
        after.processes.clear();
        let d = diff(&before, &after);
        let cc = d.groups.iter().find(|g| g.name == "cc").unwrap();
        assert_eq!(cc.count, BeforeAfter::new(2, 0));
        assert_eq!(cc.busy_ms, Delta::new(75.0, 0.0));
        assert!((cc.cpu_ms.before - 80.0).abs() < 1e-9);
        assert_eq!(cc.peak_rss_bytes.before, before.processes[2].peak_rss_bytes as f64);
        assert_eq!(cc.io_bytes.before, 5.0 * 300.0 * 1024.0);
    }

    #[test]
    fn wrappers_are_recognised() {
        let mut before = build_trace();
        before.processes = vec![
            idle(span(1, None, "npm", 0.0, 1_000.0)),
            idle(span(2, Some(1), "sh", 10.0, 990.0)),
            span(3, Some(2), "cc", 20.0, 980.0),
            // Waited for something else than its short child.
            idle(span(4, Some(2), "curl", 20.0, 900.0)),
            idle(span(5, Some(4), "helper", 30.0, 60.0)),
        ];
        let mut after = before.clone();
        // Here `sh` worked itself.
        after.processes[1] = span(2, Some(1), "sh", 10.0, 990.0);
        let waited = |d: &TraceDiff| -> Vec<String> {
            d.groups.iter().filter(|g| g.only_waited).map(|g| g.name.clone()).collect()
        };
        assert_eq!(waited(&diff(&before, &before)), ["npm", "sh"]);
        assert_eq!(waited(&diff(&before, &after)), ["npm"]);
        after.processes.clear();
        assert_eq!(waited(&diff(&before, &after)), ["npm", "sh"]);
    }

    /// `(name, only_waited)` of the groups whose running time changed, largest change first.
    fn changes(before: Vec<ProcessSpan>, after: Vec<ProcessSpan>) -> Vec<(String, bool)> {
        let trace = |processes: Vec<ProcessSpan>| {
            let wall_ms = processes.iter().map(|p| p.end_ms).fold(0.0, f64::max);
            Trace { processes, wall_ms, ..build_trace() }
        };
        let changed = |g: &GroupDiff| g.busy_ms.change().abs() >= MIN_CHANGE_MS;
        let groups = diff(&trace(before), &trace(after)).groups;
        groups.into_iter().filter(changed).map(|g| (g.name, g.only_waited)).collect()
    }

    #[test]
    fn a_service_left_behind_is_not_what_its_parent_waited_for() {
        // `up` takes a while, then starts a server and exits at once.
        let run = |up_ms: f64| {
            let end_ms = up_ms + 5_000.0;
            vec![
                idle(span(1, None, "ci", 0.0, end_ms)),
                idle(span(2, Some(1), "up", 50.0, up_ms)),
                idle(span(3, Some(2), "server", up_ms - 5.0, end_ms)),
                span(4, Some(1), "lint", up_ms, end_ms - 10.0),
            ]
        };
        assert_eq!(
            changes(run(1_000.0), run(4_000.0)),
            [("ci".to_string(), true), ("up".to_string(), false)]
        );
    }

    #[test]
    fn a_client_waited_for_the_daemon_it_left_behind() {
        let run = |build_ms: f64, cpu_ms: f64| {
            let daemon = ProcessSpan {
                exited: false,
                cpu_user_ms: cpu_ms,
                ..idle(span(2, Some(1), "daemon", 100.0, build_ms + 110.0))
            };
            vec![idle(span(1, None, "client", 0.0, build_ms + 110.0)), daemon]
        };
        let (client, daemon) = ("client".to_string(), "daemon".to_string());
        let names = |cpu_share: f64| {
            let mut names =
                changes(run(1_000.0, 1_000.0 * cpu_share), run(3_000.0, 3_000.0 * cpu_share));
            names.sort();
            names
        };
        assert_eq!(names(0.8), [(client.clone(), true), (daemon.clone(), false)]);
        // Nobody waited for one that idled.
        assert_eq!(names(0.01), [(client, false), (daemon, false)]);
    }

    #[test]
    fn a_wrapper_waits_for_what_its_short_lived_child_started() {
        // Git Bash starts programs through a process that exits at once.
        let run = |ms: f64| {
            vec![
                idle(span(1, None, "bash", 0.0, ms + 20.0)),
                idle(span(2, Some(1), "bash", 5.0, 20.0)),
                idle(span(3, Some(2), "sleep", 15.0, ms)),
            ]
        };
        let names = changes(run(1_000.0), run(3_000.0));
        assert_eq!(names.iter().map(|(_, waited)| *waited).collect::<Vec<_>>(), [true, false]);
    }

    #[test]
    fn a_wrapper_that_got_slower_itself_is_shown() {
        let run = |own_ms: f64, child_ms: f64| {
            vec![
                idle(span(1, None, "step", 0.0, own_ms + child_ms)),
                span(2, Some(1), "cc", own_ms, own_ms + child_ms),
            ]
        };
        let (step, cc) = ("step".to_string(), "cc".to_string());
        // The child still covers more than 80% of its time.
        assert_eq!(
            changes(run(50.0, 8_000.0), run(1_850.0, 7_800.0)),
            [(step.clone(), false), (cc.clone(), false)]
        );
        // Here the child explains it, and a wrapper never starts equally fast.
        assert_eq!(changes(run(50.0, 1_000.0), run(58.0, 1_004.0)), [(step.clone(), true)]);
        let mut names = changes(run(50.0, 1_000.0), run(80.0, 1_200.0));
        names.sort();
        assert_eq!(names, [(cc.clone(), false), (step.clone(), true)]);
        // It got faster itself, only the child made it slower, and the other way round.
        let (quick, slow) = (run(100.0, 4_300.0), run(600.0, 3_000.0));
        let expected = [(cc, false), (step, true)];
        assert_eq!(changes(slow.clone(), quick.clone()), expected);
        assert_eq!(changes(quick, slow), expected);
    }

    #[test]
    fn a_console_host_is_nothing_to_wait_for() {
        let run = |ms: f64| {
            vec![
                idle(span(1, None, "curl", 0.0, ms)),
                idle(span(2, Some(1), "conhost.exe", 0.0, ms - 1.0)),
            ]
        };
        assert!(changes(run(1_000.0), run(2_000.0)).contains(&("curl".to_string(), false)));
    }

    #[test]
    fn single_runs_are_never_trusted() {
        let (before, after) = (build_trace(), faster_build_trace());
        let note = diff(&before, &after).confidence_note();
        assert!(note.starts_with("Single run on each side:"), "{note}");
        assert!(note.contains("--runs 5"), "{note}");

        let repeated = with_runs(before.clone(), &[12_000.0, 12_100.0, 12_200.0]);
        let d = diff(&repeated, &after);
        assert_eq!(d.confidence, Confidence::SingleRun);
        assert!(d.confidence_note().starts_with("Single run after the change:"));
        let d = diff(&with_runs(before, &[12_000.0]), &repeated);
        assert_eq!((d.confidence, d.before.runs), (Confidence::SingleRun, 1));
        assert!(d.confidence_note().starts_with("Single run before the change:"));
    }

    #[test]
    fn repeated_runs_are_compared_by_their_ranges() {
        let t = build_trace();
        let compare =
            |a: &[f64], b: &[f64]| diff(&with_runs(t.clone(), a), &with_runs(t.clone(), b));
        let five = [100.0, 110.0, 120.0, 130.0, 140.0];
        let shifted = |by: f64| five.map(|v| v + by);

        let d = compare(&five, &shifted(20.0));
        assert_eq!(d.confidence, Confidence::WithinNoise);
        assert_eq!(d.wall_ms, Delta::new(120.0, 140.0));
        let note = d.confidence_note();
        assert!(note.contains(&format::duration(100.0)) && note.contains("noise"), "{note}");
        // Ranges that touch still overlap.
        assert_eq!(compare(&five, &shifted(40.0)).confidence, Confidence::WithinNoise);

        let d = compare(&five, &shifted(41.0));
        assert_eq!(d.confidence, Confidence::Clear);
        let note = d.confidence_note();
        assert!(note.contains("slower") && note.contains(&format::duration(181.0)), "{note}");
        assert!(!note.contains("chance"), "{note}");
        assert!(compare(&shifted(50.0), &five).confidence_note().contains("faster"));

        let d = compare(&[100.0, 110.0], &[50.0, 60.0]);
        assert_eq!(d.confidence, Confidence::FewRuns);
        let note = d.confidence_note();
        assert!(note.contains("faster") && note.contains("chance"), "{note}");
        let (four, three) = ([1.0, 2.0, 3.0, 4.0], [5.0, 6.0, 7.0]);
        assert_eq!(compare(&four, &three).confidence, Confidence::FewRuns);
        assert_eq!(compare(&four, &four.map(|v| v + 4.0)).confidence, Confidence::Clear);
    }

    #[test]
    fn separation_by_chance() {
        assert_eq!(chance_of_separation(1, 1), 1.0);
        assert!((chance_of_separation(2, 2) - 1.0 / 3.0).abs() < 1e-12);
        assert!((chance_of_separation(3, 3) - 0.1).abs() < 1e-12);
        assert!(chance_of_separation(5, 5) < 0.01);
    }

    #[test]
    fn normalised_lines_ignore_what_varies() {
        for (a, b) in [
            ("Finished `dev` profile in 11.98s", "Finished `dev` profile in 1m 02s"),
            ("built in 980ms", "built in 1.2 s"),
            ("[12/340] Building CXX object a.o", "[7/9] Building CXX object a.o"),
            ("[====>     ]  45%", "[==========] 100%"),
            ("dist/index-a1b2c3d4.js  14.2 kB", "dist/index-00ff00aa.js  1,410.77 kB"),
            ("dist/index-BkL2x9Qz.js", "dist/index-Zz81aQwe.js"),
            ("Compiling app v0.1.0 (/work/app)", r"Compiling app v0.12.0 (C:\other\app)"),
            ("wrote /tmp/x1/out.txt", "wrote /var/folders/zz/out.txt"),
            ("id 550e8400-e29b-41d4-a716-446655440000", "id 0e37df36-f698-11e6-8dd4-cb9ced3df976"),
            ("2027-01-01 12:00:00 ready", "2027-01-02 08:30:59 ready"),
        ] {
            assert_eq!(normalise(a), normalise(b), "{a} / {b}");
        }
        for (a, b) in [
            ("Compiling sha1 v0.10.5", "Compiling sha2 v0.10.5"),
            ("Compiling syn v2.0.1", "Compiling quote v2.0.1"),
            ("3 modules", "3 tests"),
            ("-----", "====="),
        ] {
            assert_ne!(normalise(a), normalise(b), "{a} / {b}");
        }
    }

    #[test]
    fn waits_are_matched_one_to_one() {
        let before = [
            (100.0, "test 1 of 3"),
            (1.0, "linking"),
            (300.0, "test 2 of 3"),
            (50.0, "only before"),
        ];
        let after = [
            (80.0, "test 5 of 9"),
            (1.0, "linking"),
            (250.0, "test 7 of 9"),
            (10.0, "test 9 of 9"),
        ];
        assert_eq!(
            summary(&diff_stalls(&run(10.0, &before), &run(10.0, &after))),
            [
                ("test 2 of 3", Some(300.0), Some(250.0)),
                ("only before", Some(50.0), None),
                ("test 1 of 3", Some(100.0), Some(80.0)),
                ("test 9 of 9", None, Some(10.0)),
            ]
        );
    }

    #[test]
    fn exact_matches_win_over_similar_lines() {
        let before = run(10.0, &[(1.0, "a"), (10.0, "step 1"), (1.0, "a"), (20.0, "step 2")]);
        let after = run(10.0, &[(1.0, "a"), (21.0, "step 2")]);
        assert_eq!(
            summary(&diff_stalls(&before, &after)),
            [("step 1", Some(10.0), None), ("step 2", Some(20.0), Some(21.0))]
        );
        // Also over another long wait for a similar line.
        let before = run(100.0, &[(600.0, "test 1"), (5.0, "test 2")]);
        let after = run(100.0, &[(5.0, "test 1"), (600.0, "test 2")]);
        assert_eq!(
            summary(&diff_stalls(&before, &after)),
            [("test 1", Some(600.0), Some(5.0)), ("test 2", Some(5.0), Some(600.0))]
        );
        // Numbers inside words only match if the context agrees.
        let pairs = |a: &str, b: &str| {
            let (x, y) = ([(1.0, a), (50.0, "worker1 up")], [(1.0, b), (50.0, "worker2 up")]);
            diff_stalls(&run(10.0, &x), &run(10.0, &y)).len()
        };
        assert_eq!((pairs("ready", "ready"), pairs("ready", "steady")), (1, 2));
    }

    #[test]
    fn a_wait_below_the_threshold_is_not_gone() {
        let before = run(500.0, &[(5.0, "start"), (620.0, "built in 620ms"), (300.0, "done")]);
        let after = run(500.0, &[(5.0, "start"), (480.0, "built in 480ms"), (300.0, "done")]);
        let want = [("built in 620ms", Some(620.0), Some(480.0))];
        assert_eq!(summary(&diff_stalls(&before, &after)), want);
        let back = [("built in 620ms", Some(480.0), Some(620.0))];
        assert_eq!(summary(&diff_stalls(&after, &before)), back);

        let without = run(500.0, &[(5.0, "start"), (300.0, "done")]);
        let gone = diff_stalls(&before, &without);
        assert_eq!(summary(&gone), [("built in 620ms", Some(620.0), None)]);
        assert!(!gone[0].incomplete);
    }

    #[test]
    fn different_thresholds_are_not_a_difference() {
        let output = [(5.0, "start"), (620.0, "built"), (300.0, "done")];
        let (high, low) = (run(500.0, &output), run(200.0, &output));
        assert_eq!((high.stalls.len(), low.stalls.len()), (1, 2));
        for (a, b) in [(&high, &low), (&low, &high)] {
            let want = [("built", Some(620.0), Some(620.0))];
            assert_eq!(summary(&diff_stalls(a, b)), want);
        }
    }

    #[test]
    fn stalls_beyond_the_recorded_ones_are_found() {
        let output: Vec<(f64, String)> =
            (0..60).map(|i| (600.0 + f64::from(i), format!("part{i} ok"))).collect();
        let output: Vec<(f64, &str)> = output.iter().map(|(ms, t)| (*ms, t.as_str())).collect();
        let before = run(500.0, &output);
        // One more wait pushes the shortest one out of the list.
        let after = run(500.0, &[&[(9_000.0, "extra")], &output[..]].concat());
        assert_eq!((before.stalls.len(), after.stalls.len()), (50, 50));
        let stalls = diff_stalls(&before, &after);
        assert_eq!(stalls.len(), 61);
        assert_eq!(summary(&stalls[..1]), [("extra", None, Some(9_000.0))]);
        assert!(stalls[1..].iter().all(|s| s.change_ms().abs() < 1e-6));
    }

    #[test]
    fn missing_lines_prove_nothing_if_some_were_dropped() {
        let incomplete = |dropped_before, dropped_after| {
            let mut before = run(500.0, &[(5.0, "start"), (620.0, "built")]);
            let mut after = run(500.0, &[(5.0, "start")]);
            (before.dropped_lines, after.dropped_lines) = (dropped_before, dropped_after);
            let flag = |a: &Trace, b: &Trace| diff_stalls(a, b).remove(0).incomplete;
            (flag(&before, &after), flag(&after, &before))
        };
        assert_eq!(incomplete(0, 3), (true, true));
        // Only the side without the line matters.
        assert_eq!(incomplete(3, 0), (false, false));
    }

    #[test]
    fn repeated_lines_are_matched_in_order() {
        let output =
            |third: f64| [(1.0, "ok"), (2.0, "ok"), (third, "ok"), (4.0, "ok"), (5.0, "ok")];
        let stalls = diff_stalls(&run(500.0, &output(600.0)), &run(500.0, &output(450.0)));
        assert_eq!(summary(&stalls), [("ok", Some(600.0), Some(450.0))]);
    }

    #[test]
    fn a_long_wait_finds_the_other_one_among_repeated_lines() {
        let before = run(500.0, &[(1.0, "ok"), (600.0, "ok"), (2.0, "ok")]);
        let after = run(500.0, &[(1.0, "ok"), (2.0, "ok"), (610.0, "ok"), (2.0, "ok")]);
        let want = [("ok", Some(600.0), Some(610.0))];
        assert_eq!(summary(&diff_stalls(&before, &after)), want);
    }

    #[test]
    fn the_number_of_waits_is_limited() {
        let t = run(0.0, &[(1.0, "ok"); 150]);
        assert_eq!(diff_stalls(&t, &t).len(), MAX_STALLS);
    }

    #[test]
    fn blank_lines_belong_to_the_text_below() {
        let before = run(500.0, &[(5.0, "a"), (600.0, ""), (1.0, "  "), (2.0, "b"), (1.0, "")]);
        let after = run(500.0, &[(5.0, "a"), (1.0, ""), (400.0, "b"), (900.0, "")]);
        assert_eq!(
            summary(&diff_stalls(&before, &after)),
            [("(exit)", Some(1.0), Some(900.0)), ("b", Some(600.0), Some(400.0))]
        );
    }

    #[test]
    fn output_cannot_pass_for_the_start_or_the_exit() {
        let before = run(10.0, &[(50.0, "(exit)"), (0.0, "(start)"), (50.0, "x")]);
        let after = run(10.0, &[(0.0, "x"), (50.0, "")]);
        let stalls = diff_stalls(&before, &after);
        let texts: Vec<_> = stalls.iter().map(|s| s.waiting_for.as_deref()).collect();
        assert_eq!(texts, [Some("(exit)"), Some("x"), None]);
    }

    #[test]
    fn the_longer_stall_names_the_culprit() {
        let by = |name: &str, ms: f64| {
            let mut t = run(500.0, &[(ms, "x")]);
            t.stalls.iter_mut().for_each(|s| s.active_processes[0].name = name.to_string());
            t
        };
        let culprit = |a: Trace, b: Trace| diff_stalls(&a, &b).remove(0).culprit.unwrap();
        assert_eq!(culprit(by("git", 900.0), by("node", 600.0)), "git");
        assert_eq!(culprit(by("git", 600.0), by("node", 900.0)), "node");
        assert_eq!(culprit(by("git", 600.0), by("node", 100.0)), "git");
        // The longer wait may not be among the recorded stalls.
        let unrecorded = Trace { stalls: Vec::new(), ..by("git", 900.0) };
        assert_eq!(culprit(unrecorded, by("node", 600.0)), "node");
        // After a round trip through JSON, times can differ in the last digit.
        let mut odd = by("git", 700.1);
        odd.stalls[0].end_ms += 1e-9;
        assert_eq!(culprit(odd, by("node", 100.0)), "git");
    }

    #[test]
    fn unlike_runs_are_mentioned() {
        let (before, mut after) = (build_trace(), build_trace());
        after.io_mode = IoMode::Pipe;
        let notes = |after: &Trace| diff(&before, after).unlike_conditions();
        assert_eq!(notes(&after).len(), 1);
        assert!(notes(&after)[0].contains("--pty or --pipe"), "{:?}", notes(&after));
        after.os = "macos".into();
        after.cpus = 2;
        after.capture_method = CaptureMethod::MacosLibprocPoll;
        let text = notes(&after).join("\n");
        for part in ["linux x86_64 and macos x86_64", "from 16 to 2", "I/O", "short processes"] {
            assert!(text.contains(part), "{part:?} is missing in {text}");
        }
    }

    /// Scripts depend on these names.
    #[test]
    fn json_fields() {
        let (before, mut after) = (build_trace(), faster_build_trace());
        after.interrupted = true;
        let d = diff(&with_runs(before, &[1.0, 2.0]), &after);
        let json = serde_json::to_value(&d).unwrap();
        assert_eq!(json["schema_version"], 1);
        assert_eq!(json["processes"], serde_json::json!({"before": 20, "after": 19}));
        assert_eq!(json["before"]["wall_range_ms"], serde_json::json!({"min": 1.0, "max": 2.0}));
        assert!(json["after"].as_object().unwrap()["wall_range_ms"].is_null());
        assert_eq!(json["before"]["io_mode"], "pty");
        assert_eq!(json["before"]["interrupted"], false);
        assert_eq!(json["after"]["interrupted"], true);
        assert_eq!(json["before"]["capture_method"], "win32-job-iocp");
        assert_eq!(json["stalls"][0]["duration_ms"]["after"], 150.0);
        assert_eq!(json["confidence"], "single-run");
    }

    #[test]
    fn random_traces_can_be_compared() {
        for seed in 0..400 {
            let with_stalls = |seed| {
                let mut t = random_trace(seed, seed % 3 == 0);
                t.stall_threshold_ms = 1.0 + (seed % 5) as f64 * 100.0;
                let min_ms = t.stall_threshold_ms;
                t.stalls = find_stalls(&t.lines, &t.processes, t.wall_ms, min_ms, 20);
                t
            };
            let (a, b) = (with_stalls(seed), with_stalls(seed + 1));
            let d = diff(&a, &b);
            let count = |f: fn(&GroupDiff) -> usize| d.groups.iter().map(f).sum::<usize>();
            assert_eq!(count(|g| g.count.before), d.processes.before, "seed {seed}");
            assert_eq!(count(|g| g.count.after), d.processes.after, "seed {seed}");
            assert!(d
                .groups
                .iter()
                .all(|g| { g.busy_ms.before <= a.wall_ms && g.busy_ms.after <= b.wall_ms }));

            let threshold = a.stall_threshold_ms.max(b.stall_threshold_ms);
            assert!(d.stalls.len() <= MAX_STALLS);
            assert!(d.stalls.iter().all(|s| {
                let BeforeAfter { before, after } = s.duration_ms;
                before.unwrap_or(0.0).max(after.unwrap_or(0.0)) >= threshold - 1e-5
            }));
            // No wait is counted twice or left out.
            let long = |t: &Trace| {
                let all = waits(t, threshold);
                all.iter().filter(|w| w.is_long).map(|w| w.ms).sum::<f64>()
            };
            let shown = |side: fn(&StallDiff) -> Option<f64>| {
                let long = |ms: &f64| *ms >= threshold - 1e-6 && *ms > 0.0;
                d.stalls.iter().filter_map(side).filter(long).sum::<f64>()
            };
            if d.stalls.len() < MAX_STALLS {
                assert!((shown(|s| s.duration_ms.before) - long(&a)).abs() < 1e-3, "seed {seed}");
                assert!((shown(|s| s.duration_ms.after) - long(&b)).abs() < 1e-3, "seed {seed}");
            }
            assert!(!d.confidence_note().is_empty());
            let json = serde_json::to_string(&d).unwrap();
            assert!(!json.contains("NaN"));
        }
    }

    #[test]
    fn odd_lines_never_panic() {
        for text in ["", " ", "µ", "0x", "v", "日本 12秒", "//", "\\", "1µs", "0xé", "9é"] {
            normalise(text);
        }
    }
}

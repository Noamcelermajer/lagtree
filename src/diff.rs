//! Comparison of two traces.

use std::collections::{BTreeMap, HashMap, VecDeque};

use crate::analyze::{lanes_by_name, Lane};
use crate::model::{StallEvent, Trace};
use crate::render::format;

#[derive(Debug, Clone, Copy, Default, PartialEq, serde::Serialize)]
pub struct Delta {
    pub before: f64,
    pub after: f64,
}

impl Delta {
    pub fn new(before: f64, after: f64) -> Self {
        Self { before, after }
    }

    /// Positive means "got bigger", i.e. slower or heavier.
    pub fn change(&self) -> f64 {
        self.after - self.before
    }

    /// Relative change in percent, `None` if there is nothing to compare against.
    pub fn percent(&self) -> Option<f64> {
        (self.before.abs() > f64::EPSILON).then(|| self.change() / self.before * 100.0)
    }
}

/// How much the wall time change can be trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Confidence {
    /// At least one side is a single run, so normal variance cannot be ruled out.
    SingleRun,
    /// Repeated runs on both sides and their ranges overlap.
    WithinNoise,
    /// Repeated runs on both sides and every run of one side beats the other.
    Clear,
}

/// All processes with the same label, before and after.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct GroupDiff {
    pub name: String,
    pub count: (usize, usize),
    /// Time during which at least one process of the group was running.
    pub busy_ms: Delta,
    pub cpu_ms: Delta,
    pub peak_rss_bytes: Delta,
    pub io_bytes: Delta,
}

/// Summary of one side.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Side {
    pub id: String,
    pub started_at_utc: String,
    pub command: String,
    pub exit_code: i32,
    /// Number of measured runs behind the wall time.
    pub runs: usize,
    /// Fastest and slowest of several runs, `None` for a single run.
    pub wall_range_ms: Option<(f64, f64)>,
}

/// A stall that exists on both sides, or only on one (`None`).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct StallDiff {
    /// Text that identifies the stall: the line it waited for.
    pub waiting_for: String,
    pub before_ms: Option<f64>,
    pub after_ms: Option<f64>,
    /// Name of the main process active during the stall.
    pub culprit: Option<String>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct TraceDiff {
    pub before: Side,
    pub after: Side,
    pub same_command: bool,
    /// Median wall time where several runs exist.
    pub wall_ms: Delta,
    pub confidence: Confidence,
    pub cpu_ms: Delta,
    pub peak_rss_bytes: Delta,
    pub io_bytes: Delta,
    pub processes: (usize, usize),
    /// Sorted by the size of the busy time change, largest first. Complete; renderers cut.
    pub groups: Vec<GroupDiff>,
    /// Sorted by the size of the change, largest first. Complete; renderers cut.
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
        let range = |(min, max)| format!("{} to {}", format::duration(min), format::duration(max));
        let ranges = format!("before {}, after {}", range(before), range(after));
        if self.confidence != Confidence::Clear {
            return format!(
                "The run times overlap ({ranges}), so the difference may be nothing but noise."
            );
        }
        let word = if after.1 < before.0 { "faster" } else { "slower" };
        let doubt = if chance_of_separation(self.before.runs, self.after.runs) > 0.05 {
            ", but with so few runs that can still be chance"
        } else {
            ""
        };
        format!("Every run after the change was {word} than every run before it ({ranges}){doubt}.")
    }
}

/// How likely `n` and `m` runs of the very same program end up in two separate groups.
fn chance_of_separation(n: usize, m: usize) -> f64 {
    2.0 * (1..=n).fold(1.0, |p, i| p * i as f64 / (m + i) as f64)
}

pub fn diff(before: &Trace, after: &Trace) -> TraceDiff {
    let (before_side, after_side) = (side(before), side(after));
    TraceDiff {
        same_command: before.command == after.command,
        wall_ms: Delta::new(before.typical_wall_ms(), after.typical_wall_ms()),
        confidence: confidence(before_side.wall_range_ms, after_side.wall_range_ms),
        cpu_ms: Delta::new(before.total_cpu_ms, after.total_cpu_ms),
        peak_rss_bytes: Delta::new(before.peak_rss_bytes as f64, after.peak_rss_bytes as f64),
        io_bytes: Delta::new(before.total_io_bytes as f64, after.total_io_bytes as f64),
        processes: (before.processes.len(), after.processes.len()),
        groups: diff_groups(before, after),
        stalls: diff_stalls(&before.stalls, &after.stalls),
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
        runs: repeated.map_or(1, |m| m.runs),
        wall_range_ms: repeated.map(|m| (m.min_ms, m.max_ms)),
    }
}

fn confidence(before: Option<(f64, f64)>, after: Option<(f64, f64)>) -> Confidence {
    match (before, after) {
        (Some(b), Some(a)) if a.1 < b.0 || b.1 < a.0 => Confidence::Clear,
        (Some(_), Some(_)) => Confidence::WithinNoise,
        _ => Confidence::SingleRun,
    }
}

fn diff_groups(before: &Trace, after: &Trace) -> Vec<GroupDiff> {
    let mut pairs: BTreeMap<String, [Option<Lane>; 2]> = BTreeMap::new();
    for (i, trace) in [before, after].into_iter().enumerate() {
        for lane in lanes_by_name(trace) {
            let pair = pairs.entry(lane.name.clone()).or_default();
            pair[i] = Some(lane);
        }
    }
    let mut groups: Vec<GroupDiff> = pairs
        .into_iter()
        .map(|(name, [before, after])| {
            let delta = |value: fn(&Lane) -> f64| {
                Delta::new(before.as_ref().map_or(0.0, value), after.as_ref().map_or(0.0, value))
            };
            let count = |lane: &Option<Lane>| lane.as_ref().map_or(0, |l| l.count);
            GroupDiff {
                name,
                count: (count(&before), count(&after)),
                busy_ms: delta(|l| l.busy_ms),
                cpu_ms: delta(|l| l.cpu_ms),
                peak_rss_bytes: delta(|l| l.peak_rss_bytes as f64),
                io_bytes: delta(|l| l.io_bytes as f64),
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

fn diff_stalls(before: &[StallEvent], after: &[StallEvent]) -> Vec<StallDiff> {
    let mut stalls: Vec<StallDiff> = match_stalls(before, after)
        .into_iter()
        .filter_map(|(b, a)| {
            // The longer one of a pair says more about what the time was spent on.
            let main = match (b, a) {
                (Some(b), Some(a)) if b.duration_ms > a.duration_ms => b,
                _ => a.or(b)?,
            };
            Some(StallDiff {
                waiting_for: main.before_line.clone(),
                before_ms: b.map(|s| s.duration_ms),
                after_ms: a.map(|s| s.duration_ms),
                culprit: main.active_processes.first().map(|c| c.name.clone()),
            })
        })
        .collect();
    let change = |s: &StallDiff| (s.after_ms.unwrap_or(0.0) - s.before_ms.unwrap_or(0.0)).abs();
    stalls.sort_by(|a, b| change(b).total_cmp(&change(a)));
    stalls
}

type StallPair<'a> = (Option<&'a StallEvent>, Option<&'a StallEvent>);

/// Pair up the stalls that waited for the same line, one to one. Stalls without a
/// counterpart are returned alone.
fn match_stalls<'a>(before: &'a [StallEvent], after: &'a [StallEvent]) -> Vec<StallPair<'a>> {
    // From strict to lenient. The line before the silence tells apart several stalls
    // that waited for the same text.
    let keys: [fn(&StallEvent) -> String; 5] = [
        |s| format!("{}\n{}", s.before_line, normalise(&s.after_line)),
        |s| s.before_line.clone(),
        |s| format!("{}\n{}", normalise(&s.before_line), normalise(&s.after_line)),
        |s| normalise(&s.before_line),
        |s| without_digits(&format!("{}\n{}", s.before_line, s.after_line)),
    ];
    let in_order = |stalls: &'a [StallEvent]| {
        let mut sorted: Vec<&StallEvent> = stalls.iter().collect();
        sorted.sort_by(|a, b| a.start_ms.total_cmp(&b.start_ms));
        sorted
    };
    let (mut before, mut after) = (in_order(before), in_order(after));
    let mut pairs: Vec<StallPair> = Vec::new();
    for key in keys {
        let mut candidates: HashMap<String, VecDeque<usize>> = HashMap::new();
        for (i, stall) in after.iter().enumerate() {
            candidates.entry(key(stall)).or_default().push_back(i);
        }
        let mut taken = vec![false; after.len()];
        before.retain(|stall| {
            let Some(i) = candidates.get_mut(&key(stall)).and_then(VecDeque::pop_front) else {
                return true;
            };
            taken[i] = true;
            pairs.push((Some(stall), Some(after[i])));
            false
        });
        let mut taken = taken.into_iter();
        after.retain(|_| !taken.next().unwrap_or(false));
    }
    pairs.extend(before.into_iter().map(|s| (Some(s), None)));
    pairs.extend(after.into_iter().map(|s| (None, Some(s))));
    pairs
}

fn without_digits(text: &str) -> String {
    normalise(text).chars().filter(|c| !c.is_ascii_digit()).collect()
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
    use crate::model::{MultiRunStats, StallContributor};
    use crate::testdata::{build_trace, random_trace, span};

    fn stall(start_ms: f64, duration_ms: f64, after_line: &str, before_line: &str) -> StallEvent {
        StallEvent {
            start_ms,
            end_ms: start_ms + duration_ms,
            duration_ms,
            after_line: after_line.to_string(),
            before_line: before_line.to_string(),
            redraws: 0,
            cpu_ms: 0.0,
            active_processes: Vec::new(),
        }
    }

    /// The sample build without its slow fetch, and with everything else sped up.
    fn build_without_fetch() -> Trace {
        let mut t = build_trace();
        let scale = 7_600.0 / t.wall_ms;
        t.wall_ms = 7_600.0;
        t.processes.retain(|p| p.name != "git");
        for p in &mut t.processes {
            p.start_ms *= scale;
            p.end_ms *= scale;
        }
        t.stalls.truncate(1);
        t.stalls[0].duration_ms = 1_690.0;
        t.stalls[0].before_line = "Finished `dev` profile in 7.58s".to_string();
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

    /// `(waiting_for, before_ms, after_ms)`
    fn summary(stalls: &[StallDiff]) -> Vec<(&str, Option<f64>, Option<f64>)> {
        stalls.iter().map(|s| (s.waiting_for.as_str(), s.before_ms, s.after_ms)).collect()
    }

    #[test]
    fn compares_two_builds() {
        let (before, after) = (build_trace(), build_without_fetch());
        let d = diff(&before, &after);
        assert!(d.same_command);
        assert_eq!(d.wall_ms, Delta::new(12_000.0, 7_600.0));
        assert_eq!(d.processes, (20, 19));
        assert_eq!((d.before.runs, d.after.runs), (1, 1));

        let group = |name: &str| d.groups.iter().find(|g| g.name == name).unwrap();
        assert_eq!(d.groups.len(), 4);
        assert_eq!(d.groups[0].name, "cargo");
        assert_eq!(group("rustc").count, (17, 17));
        let fetch = group("git fetch");
        assert_eq!(fetch.count, (1, 0));
        assert_eq!(fetch.busy_ms, Delta::new(2_480.0, 0.0));
        assert_eq!(fetch.busy_ms.percent(), Some(-100.0));
        assert!(d
            .groups
            .windows(2)
            .all(|g| { g[0].busy_ms.change().abs() >= g[1].busy_ms.change().abs() }));

        assert_eq!(
            summary(&d.stalls),
            [
                ("Compiling crate_0 v0.1.0", Some(2_540.0), None),
                ("Finished `dev` profile in 11.98s", Some(3_590.0), Some(1_690.0)),
            ]
        );
        assert_eq!(d.stalls[0].culprit.as_deref(), Some("git fetch"));
        assert_eq!(d.stalls[1].culprit.as_deref(), Some("rustc"));
    }

    #[test]
    fn identical_traces_show_no_change() {
        let d = diff(&build_trace(), &build_trace());
        assert_eq!(d.wall_ms.change(), 0.0);
        assert!(d.groups.iter().all(|g| g.busy_ms.change() == 0.0 && g.count.0 == g.count.1));
        assert!(d.stalls.iter().all(|s| s.before_ms == s.after_ms));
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
        assert_eq!(cc.count, (2, 0));
        assert_eq!(cc.busy_ms, Delta::new(75.0, 0.0));
        assert!((cc.cpu_ms.before - 80.0).abs() < 1e-9);
        assert_eq!(cc.peak_rss_bytes.before, before.processes[2].peak_rss_bytes as f64);
        assert_eq!(cc.io_bytes.before, 5.0 * 300.0 * 1024.0);
    }

    #[test]
    fn single_runs_are_never_trusted() {
        let (before, after) = (build_trace(), build_without_fetch());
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

        let note = compare(&[100.0, 110.0], &[50.0, 60.0]).confidence_note();
        assert!(note.contains("faster") && note.contains("chance"), "{note}");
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
    fn stalls_are_matched_one_to_one() {
        let before = [
            stall(0.0, 100.0, "(start)", "test 1 of 3"),
            stall(200.0, 300.0, "linking", "test 2 of 3"),
            stall(600.0, 50.0, "x", "only before"),
        ];
        let after = [
            stall(500.0, 250.0, "linking", "test 7 of 9"),
            stall(100.0, 80.0, "(start)", "test 5 of 9"),
            stall(900.0, 10.0, "x", "test 9 of 9"),
        ];
        assert_eq!(
            summary(&diff_stalls(&before, &after)),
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
        let before = [stall(0.0, 10.0, "a", "step 1"), stall(50.0, 20.0, "a", "step 2")];
        let after = [stall(0.0, 21.0, "a", "step 2")];
        assert_eq!(
            summary(&diff_stalls(&before, &after)),
            [("step 1", Some(10.0), None), ("step 2", Some(20.0), Some(21.0))]
        );
        // Numbers inside words only match if the context agrees.
        let matched = |a: &str, b: &str| {
            let (x, y) = ([stall(0.0, 1.0, a, "worker1 up")], [stall(0.0, 1.0, b, "worker2 up")]);
            diff_stalls(&x, &y).len() == 1
        };
        assert!(matched("(start)", "(start)"));
        assert!(!matched("(start)", "ready"));
    }

    #[test]
    fn the_longer_stall_names_the_culprit() {
        let by = |name: &str, ms: f64| {
            let mut s = stall(0.0, ms, "a", "b");
            s.active_processes.push(StallContributor {
                name: name.to_string(),
                detail: None,
                count: 1,
                overlap_ms: ms,
                cpu_ms: 0.0,
            });
            vec![s]
        };
        let culprit = |a: Vec<_>, b: Vec<_>| diff_stalls(&a, &b).remove(0).culprit.unwrap();
        assert_eq!(culprit(by("git", 900.0), by("node", 100.0)), "git");
        assert_eq!(culprit(by("git", 100.0), by("node", 900.0)), "node");
    }

    #[test]
    fn random_traces_can_be_compared() {
        for seed in 0..400 {
            let with_stalls = |seed| {
                let mut t = random_trace(seed, seed % 3 == 0);
                t.stalls = crate::analyze::find_stalls(&t.lines, &t.processes, t.wall_ms, 1.0, 20);
                t
            };
            let (a, b) = (with_stalls(seed), with_stalls(seed + 1));
            let d = diff(&a, &b);
            let counts = d.groups.iter().fold((0, 0), |n, g| (n.0 + g.count.0, n.1 + g.count.1));
            assert_eq!(counts, d.processes, "seed {seed}");
            assert!(d
                .groups
                .iter()
                .all(|g| { g.busy_ms.before <= a.wall_ms && g.busy_ms.after <= b.wall_ms }));
            let sides = |f: fn(&StallDiff) -> Option<f64>| d.stalls.iter().filter_map(f).count();
            assert_eq!(sides(|s| s.before_ms), a.stalls.len(), "seed {seed}");
            assert_eq!(sides(|s| s.after_ms), b.stalls.len(), "seed {seed}");
            assert!(!d.confidence_note().is_empty());
            let json = serde_json::to_string(&d).unwrap();
            assert!(!json.contains("NaN"));
        }
    }

    #[test]
    fn odd_lines_never_panic() {
        for text in ["", " ", "µ", "0x", "v", "日本 12秒", "//", "\\", "1µs", "0xé", "9é"] {
            normalise(text);
            without_digits(text);
        }
    }
}

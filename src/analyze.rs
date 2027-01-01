//! Turns a trace into what the reports show: waterfall lanes, stalls, totals.

use std::collections::HashMap;

use crate::label::{is_console_host, label, Label};
use crate::model::{ProcessSpan, StallContributor, StallEvent, TimedLine, Trace};

/// Siblings with the same name are folded into one lane from this number on.
const FOLD_FROM: usize = 3;
/// A process whose children cover this share of its time merely waited for them.
const WAITED_SHARE: f64 = 0.8;
/// Overlaps that differ by less than this share are ordered by CPU time instead.
const SIMILAR_SHARE: f64 = 0.05;
/// Groups that were active for less than this share of a stall did not cause it.
const NEGLIGIBLE_SHARE: f64 = 0.01;
const MAX_CONTRIBUTORS: usize = 4;

/// One row of the waterfall: a process, or several similar ones folded together.
#[derive(Debug, Clone, PartialEq)]
pub struct Lane {
    /// Group name, see [`crate::label::Label::name`].
    pub name: String,
    /// Detail of a single process, or of the longest member of a folded lane.
    pub detail: Option<String>,
    /// Number of processes in this lane.
    pub count: usize,
    /// Nesting depth, 0 for the root command.
    pub depth: usize,
    pub start_ms: f64,
    pub end_ms: f64,
    /// Time during which at least one process of the lane was running.
    pub busy_ms: f64,
    pub cpu_ms: f64,
    /// Largest peak of a single process in the lane.
    pub peak_rss_bytes: u64,
    pub io_bytes: u64,
    /// `(start_ms, end_ms)` of every process in the lane.
    pub intervals: Vec<(f64, f64)>,
    /// At least one process was still running when the measurement ended.
    pub still_running: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Waterfall {
    /// Depth-first, children after their parent in start order.
    pub lanes: Vec<Lane>,
    pub hidden_lanes: usize,
    pub hidden_processes: usize,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Totals {
    pub cpu_ms: f64,
    pub peak_rss_bytes: u64,
    pub io_bytes: u64,
}

/// Rough character of a stall.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StallHint {
    /// The tree kept at least most of one core busy.
    CpuBound,
    /// Next to no CPU was used: network, disk, a lock, or a sleep.
    Waiting,
    Mixed,
}

/// Build the waterfall. `max_lanes == 0` means no limit.
pub fn waterfall(trace: &Trace, collapse: bool, max_lanes: usize) -> Waterfall {
    if trace.processes.is_empty() {
        return Waterfall::default();
    }
    let tree = Tree::new(&trace.processes, trace.wall_ms);
    let children = tree.children();

    let mut nodes: Vec<Node> = Vec::new();
    // Explicit stack: a chain of thousands of processes must not overflow the real one.
    let mut pending = vec![Pending { members: vec![tree.root], depth: 0, parent: None }];
    while let Some(Pending { members, depth, parent }) = pending.pop() {
        let node = nodes.len();
        nodes.push(Node { parent, ..tree.node(&members, depth) });
        let below = members.iter().flat_map(|&m| children[m].iter().copied()).collect();
        let groups = tree.group_siblings(below, collapse);
        pending.extend(groups.into_iter().rev().map(|members| Pending {
            members,
            depth: depth + 1,
            parent: Some(node),
        }));
    }
    select_lanes(nodes, max_lanes)
}

/// One lane for each name over the whole trace, wherever its processes are in the tree.
pub(crate) fn lanes_by_name(trace: &Trace) -> Vec<Lane> {
    if trace.processes.is_empty() {
        return Vec::new();
    }
    let tree = Tree::new(&trace.processes, trace.wall_ms);
    let mut all: Vec<usize> = (0..trace.processes.len()).collect();
    tree.sort_by_start(&mut all);
    group_by_name(all, |&i| &tree.labels[i].name)
        .into_iter()
        .map(|(_, members)| tree.node(&members, 0).lane)
        .collect()
}

/// Processes that will share a lane.
struct Pending {
    members: Vec<usize>,
    depth: usize,
    parent: Option<usize>,
}

struct Node {
    lane: Lane,
    parent: Option<usize>,
    /// Decides which lanes are shown when there are too many.
    score: f64,
}

/// Keep the most important lanes together with their ancestors.
fn select_lanes(nodes: Vec<Node>, max_lanes: usize) -> Waterfall {
    let unlimited = max_lanes == 0 || nodes.len() <= max_lanes;
    let mut keep = vec![unlimited; nodes.len()];
    if !unlimited {
        keep[0] = true;
        let mut free = max_lanes - 1;
        let mut ranked: Vec<usize> = (1..nodes.len()).collect();
        ranked.sort_by(|&a, &b| nodes[b].score.total_cmp(&nodes[a].score));
        for lane in ranked {
            if free == 0 {
                break;
            }
            let missing: Vec<usize> = std::iter::successors(Some(lane), |&n| nodes[n].parent)
                .take_while(|&n| !keep[n])
                .take(free + 1)
                .collect();
            if missing.len() <= free {
                free -= missing.len();
                missing.into_iter().for_each(|n| keep[n] = true);
            }
        }
    }

    let mut result = Waterfall::default();
    for (node, keep) in nodes.into_iter().zip(keep) {
        if keep {
            result.lanes.push(node.lane);
        } else {
            result.hidden_lanes += 1;
            result.hidden_processes += node.lane.count;
        }
    }
    result
}

/// The processes of a trace with everything that can be wrong in a hand-edited file
/// repaired: a single root, no cycles, times inside the measured range.
struct Tree<'a> {
    processes: &'a [ProcessSpan],
    /// `(start_ms, end_ms)` within `0..=wall_ms`.
    spans: Vec<(f64, f64)>,
    labels: Vec<Label>,
    /// `None` only for the root.
    parents: Vec<Option<usize>>,
    root: usize,
    wall_ms: f64,
}

impl<'a> Tree<'a> {
    /// `processes` must not be empty.
    fn new(processes: &'a [ProcessSpan], wall_ms: f64) -> Self {
        let wall_ms = sane_ms(wall_ms);
        let (parents, root) = parent_links(processes);
        let span = |p: &ProcessSpan| {
            let start = clamp_ms(p.start_ms, wall_ms);
            (start, clamp_ms(p.end_ms, wall_ms).max(start))
        };
        Self {
            processes,
            spans: processes.iter().map(span).collect(),
            labels: processes.iter().map(label).collect(),
            parents,
            root,
            wall_ms,
        }
    }

    fn children(&self) -> Vec<Vec<usize>> {
        let mut children = vec![Vec::new(); self.parents.len()];
        for (child, parent) in self.parents.iter().enumerate() {
            if let Some(parent) = *parent {
                children[parent].push(child);
            }
        }
        children
    }

    fn duration_ms(&self, index: usize) -> f64 {
        let (start, end) = self.spans[index];
        end - start
    }

    fn cpu_ms(&self, index: usize) -> f64 {
        sane_ms(self.processes[index].cpu_total_ms())
    }

    fn compare_starts(&self, a: usize, b: usize) -> std::cmp::Ordering {
        self.spans[a].0.total_cmp(&self.spans[b].0).then(a.cmp(&b))
    }

    fn sort_by_start(&self, indices: &mut [usize]) {
        indices.sort_by(|&a, &b| self.compare_starts(a, b));
    }

    /// Partition siblings into lanes, in order of their start.
    fn group_siblings(&self, mut siblings: Vec<usize>, collapse: bool) -> Vec<Vec<usize>> {
        self.sort_by_start(&mut siblings);
        if !collapse {
            return siblings.into_iter().map(|s| vec![s]).collect();
        }
        let groups = group_by_name(siblings, |&s| &self.labels[s].name);
        let mut lanes: Vec<Vec<usize>> = Vec::new();
        for (_, members) in groups {
            if members.len() >= FOLD_FROM {
                lanes.push(members);
            } else {
                lanes.extend(members.into_iter().map(|m| vec![m]));
            }
        }
        lanes.sort_by(|a, b| self.compare_starts(a[0], b[0]));
        lanes
    }

    /// Lane for `members`, which are sorted by start time and have the same name.
    fn node(&self, members: &[usize], depth: usize) -> Node {
        let longest = members
            .iter()
            .copied()
            .reduce(|a, b| if self.duration_ms(b) > self.duration_ms(a) { b } else { a })
            .unwrap_or(self.root);
        let intervals: Vec<(f64, f64)> = members.iter().map(|&m| self.spans[m]).collect();
        let processes = || members.iter().map(|&m| &self.processes[m]);
        let label = &self.labels[longest];
        let lane = Lane {
            name: label.name.clone(),
            detail: label.detail.clone(),
            count: members.len(),
            depth,
            start_ms: intervals.first().map_or(0.0, |i| i.0),
            end_ms: intervals.iter().fold(0.0, |end, i| end.max(i.1)),
            busy_ms: union_ms(&intervals).min(self.wall_ms),
            cpu_ms: members.iter().map(|&m| self.cpu_ms(m)).sum(),
            peak_rss_bytes: processes().map(|p| p.peak_rss_bytes).max().unwrap_or(0),
            io_bytes: processes().fold(0, |sum, p| sum.saturating_add(p.io_bytes)),
            intervals,
            still_running: processes().any(|p| !p.exited),
        };
        let score = if processes().all(is_console_host) { 0.0 } else { lane.busy_ms + lane.cpu_ms };
        Node { lane, parent: None, score }
    }
}

/// Parent of every process as an index, and the index of the root. Processes without
/// a known parent hang off the root, and cycles are cut.
fn parent_links(processes: &[ProcessSpan]) -> (Vec<Option<usize>>, usize) {
    let mut by_id = HashMap::with_capacity(processes.len());
    for (i, p) in processes.iter().enumerate() {
        by_id.entry(p.id).or_insert(i);
    }
    let known_parent = |i: usize, p: &ProcessSpan| {
        p.parent_id.and_then(|id| by_id.get(&id).copied()).filter(|&parent| parent != i)
    };
    let mut parents: Vec<Option<usize>> =
        processes.iter().enumerate().map(|(i, p)| known_parent(i, p)).collect();

    // Ids ascend in order of discovery, and the command itself is discovered first.
    let root = (0..processes.len())
        .min_by_key(|&i| (parents[i].is_some(), processes[i].parent_id.is_some(), processes[i].id))
        .unwrap_or(0);
    for (i, parent) in parents.iter_mut().enumerate() {
        if i == root {
            *parent = None;
        } else if parent.is_none() {
            *parent = Some(root);
        }
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Seen {
        No,
        OnPath,
        Done,
    }
    let mut seen = vec![Seen::No; processes.len()];
    let mut path = Vec::new();
    for start in 0..processes.len() {
        let mut next = Some(start);
        while let Some(i) = next.filter(|&i| seen[i] == Seen::No) {
            seen[i] = Seen::OnPath;
            path.push(i);
            next = parents[i];
        }
        if let Some(i) = next.filter(|&i| seen[i] == Seen::OnPath) {
            parents[i] = Some(root);
        }
        path.drain(..).for_each(|i| seen[i] = Seen::Done);
    }
    (parents, root)
}

/// Group items by name, keeping the order in which names and items appear.
fn group_by_name<'n, T>(
    items: impl IntoIterator<Item = T>,
    name: impl Fn(&T) -> &'n String,
) -> Vec<(&'n String, Vec<T>)> {
    let mut groups: Vec<(&String, Vec<T>)> = Vec::new();
    let mut index: HashMap<&String, usize> = HashMap::new();
    for item in items {
        let name = name(&item);
        let at = *index.entry(name).or_insert(groups.len());
        if at == groups.len() {
            groups.push((name, Vec::new()));
        }
        groups[at].1.push(item);
    }
    groups
}

/// Zero for anything that is not a usable amount of time.
fn sane_ms(ms: f64) -> f64 {
    if ms.is_finite() {
        ms.max(0.0)
    } else {
        0.0
    }
}

/// `max` must be sane.
fn clamp_ms(ms: f64, max: f64) -> f64 {
    if ms.is_nan() {
        0.0
    } else {
        ms.clamp(0.0, max)
    }
}

/// Time covered by at least one interval. Needs intervals sorted by their start.
fn union_ms(sorted: &[(f64, f64)]) -> f64 {
    let mut total = 0.0;
    let mut covered_to = f64::NEG_INFINITY;
    for &(start, end) in sorted {
        if end > covered_to {
            total += end - start.max(covered_to);
            covered_to = end;
        }
    }
    total
}

/// How busy a lane was in each of `buckets` equal slices of the run, as the average
/// number of running processes divided by the lane's highest average. `0.0` means idle.
pub fn density(lane: &Lane, wall_ms: f64, buckets: usize) -> Vec<f32> {
    let wall_ms = sane_ms(wall_ms);
    if wall_ms == 0.0 || buckets == 0 {
        return vec![0.0; buckets];
    }
    // Rounding errors at a bucket's edge must not make the next bucket look active.
    const SLIVER: f64 = 1e-6;
    // Processes too short to measure still leave a mark.
    const MARK: f64 = 1e-3;

    // Average number of processes that cover a bucket partly.
    let mut partial = vec![0.0f64; buckets];
    // Changes in the number of processes that cover whole buckets.
    let mut steps = vec![0i64; buckets + 1];
    let scale = buckets as f64 / wall_ms;
    for &(start, end) in &lane.intervals {
        let from = clamp_ms(start, wall_ms) * scale;
        let to = (clamp_ms(end, wall_ms) * scale).max(from);
        let first = (from as usize).min(buckets - 1);
        let last = (to as usize).min(buckets - 1);
        if to - from < MARK {
            partial[first] += MARK;
        } else if first == last {
            partial[first] += to - from;
        } else {
            let head = (first + 1) as f64 - from;
            let tail = to - last as f64;
            partial[first] += if head > SLIVER { head } else { 0.0 };
            partial[last] += if tail > SLIVER { tail } else { 0.0 };
            steps[first + 1] += 1;
            steps[last] -= 1;
        }
    }

    let mut running = 0i64;
    for (value, step) in partial.iter_mut().zip(&steps) {
        running += step;
        *value += running as f64;
    }
    let highest = partial.iter().copied().fold(0.0, f64::max);
    if highest == 0.0 {
        return vec![0.0; buckets];
    }
    partial.into_iter().map(|v| (v / highest) as f32).collect()
}

/// The longest waits between output lines, longest first, with their likely causes.
pub fn find_stalls(
    lines: &[TimedLine],
    processes: &[ProcessSpan],
    wall_ms: f64,
    min_ms: f64,
    max: usize,
) -> Vec<StallEvent> {
    let wall_ms = sane_ms(wall_ms);
    let mut windows: Vec<Window> = lines
        .iter()
        .enumerate()
        .map(|(line, l)| {
            // Lines may have been dropped, so only the delta tells how long the
            // silence before a line was.
            let end_ms = clamp_ms(l.ts_ms, wall_ms);
            Window { start_ms: clamp_ms(l.ts_ms - sane_ms(l.delta_ms), end_ms), end_ms, line }
        })
        .collect();
    let last_ms = lines.last().map_or(0.0, |l| clamp_ms(l.ts_ms, wall_ms));
    windows.push(Window { start_ms: last_ms, end_ms: wall_ms, line: lines.len() });

    // The tolerance makes up for the subtraction above.
    let min_ms = sane_ms(min_ms) - 1e-6;
    windows.retain(|w| w.duration_ms() > 0.0 && w.duration_ms() >= min_ms);
    windows.sort_by(|a, b| b.duration_ms().total_cmp(&a.duration_ms()));
    windows.truncate(max);
    if windows.is_empty() {
        return Vec::new();
    }

    let tree = (!processes.is_empty()).then(|| Tree::new(processes, wall_ms));
    let helpers = tree.as_ref().map_or(Vec::new(), Tree::helpers);
    windows
        .into_iter()
        .map(|w| {
            let (cpu_ms, active_processes) =
                tree.as_ref().map_or((0.0, Vec::new()), |t| t.activity(&helpers, &w));
            let text =
                |l: &TimedLine| Some(l.text.trim()).filter(|t| !t.is_empty()).map(str::to_string);
            StallEvent {
                start_ms: w.start_ms,
                end_ms: w.end_ms,
                duration_ms: w.duration_ms(),
                after_line: lines[..w.line]
                    .iter()
                    .rev()
                    .find_map(text)
                    .unwrap_or_else(|| "(start)".to_string()),
                before_line: lines[w.line..]
                    .iter()
                    .find_map(text)
                    .unwrap_or_else(|| "(exit)".to_string()),
                redraws: lines.get(w.line).map_or(0, |l| l.redraws),
                cpu_ms,
                active_processes,
            }
        })
        .collect()
}

/// A time without new output.
struct Window {
    start_ms: f64,
    end_ms: f64,
    /// Index of the line that ended it, or the number of lines if it was the exit.
    line: usize,
}

impl Window {
    fn duration_ms(&self) -> f64 {
        self.end_ms - self.start_ms
    }
}

/// The part of a process that falls into a window.
struct Active {
    index: usize,
    start_ms: f64,
    end_ms: f64,
    cpu_ms: f64,
}

impl Active {
    fn overlap_ms(&self) -> f64 {
        self.end_ms - self.start_ms
    }
}

impl Tree<'_> {
    /// Processes that run next to their parent without being waited for: console hosts,
    /// and service processes that idle for most of the life of a busy parent, such as
    /// the one esbuild keeps or the resource tracker of Python's multiprocessing.
    fn helpers(&self) -> Vec<bool> {
        let mut has_children = vec![false; self.processes.len()];
        self.parents.iter().flatten().for_each(|&p| has_children[p] = true);
        let idles_beside_parent = |i: usize| {
            self.parents[i].is_some_and(|parent| {
                let (life, cpu) = (self.duration_ms(parent), self.cpu_ms(parent));
                !has_children[i]
                    && cpu >= 0.5 * life
                    && self.duration_ms(i) >= 0.5 * life
                    && self.cpu_ms(i) < 0.1 * cpu
            })
        };
        (0..self.processes.len())
            .map(|i| is_console_host(&self.processes[i]) || idles_beside_parent(i))
            .collect()
    }

    /// CPU time of the whole tree during the window, and what the command waited for.
    fn activity(&self, helpers: &[bool], window: &Window) -> (f64, Vec<StallContributor>) {
        let mut tree_cpu_ms = 0.0;
        let mut active = Vec::new();
        for (index, &(start, end)) in self.spans.iter().enumerate() {
            let (start_ms, end_ms) = (start.max(window.start_ms), end.min(window.end_ms));
            if end_ms < start_ms {
                continue;
            }
            let life = end - start;
            let share = if life > 0.0 { (end_ms - start_ms) / life } else { 1.0 };
            let cpu_ms = self.cpu_ms(index) * share;
            tree_cpu_ms += cpu_ms;
            if end_ms > start_ms {
                active.push(Active { index, start_ms, end_ms, cpu_ms });
            }
        }
        active.sort_by(|a, b| a.start_ms.total_cmp(&b.start_ms));

        // What the children of each process cover, sorted by start.
        let mut children: HashMap<usize, Vec<(f64, f64)>> = HashMap::new();
        for child in active.iter().filter(|a| !helpers[a.index]) {
            if let Some(parent) = self.parents[child.index] {
                children.entry(parent).or_default().push((child.start_ms, child.end_ms));
            }
        }
        let waited = |a: &Active| {
            children.get(&a.index).is_some_and(|spans| {
                let clipped: Vec<(f64, f64)> = spans
                    .iter()
                    .map(|s| (s.0.max(a.start_ms), s.1.min(a.end_ms)))
                    .filter(|s| s.1 > s.0)
                    .collect();
                union_ms(&clipped) >= WAITED_SHARE * a.overlap_ms()
            })
        };
        let is_host = |a: &Active| is_console_host(&self.processes[a.index]);
        let only_hosts = active.iter().all(is_host);
        // Never removes everything: the tree has no cycles, so some active process
        // has no active child.
        active.retain(|a| !waited(a) && (only_hosts || !is_host(a)));

        let groups = group_by_name(active, |a| &self.labels[a.index].name);
        let contributors = groups.into_iter().map(|(name, members)| {
            let spans: Vec<(f64, f64)> = members.iter().map(|m| (m.start_ms, m.end_ms)).collect();
            let longest = members
                .iter()
                .reduce(|a, b| if b.overlap_ms() > a.overlap_ms() { b } else { a })
                .map(|m| m.index);
            StallContributor {
                name: name.clone(),
                detail: longest.and_then(|i| self.labels[i].detail.clone()),
                count: members.len(),
                overlap_ms: union_ms(&spans).min(window.duration_ms()),
                cpu_ms: members.iter().map(|m| m.cpu_ms).sum(),
            }
        });
        (tree_cpu_ms, most_relevant(contributors.collect(), window.duration_ms()))
    }
}

/// Order by overlap, but let CPU time decide between groups with a similar overlap.
fn most_relevant(mut groups: Vec<StallContributor>, window_ms: f64) -> Vec<StallContributor> {
    groups.sort_by(|a, b| b.overlap_ms.total_cmp(&a.overlap_ms));
    // Comparing "similar" pairwise would not be a consistent order, so form tiers.
    let mut from = 0;
    while from < groups.len() {
        let similar = groups[from].overlap_ms * (1.0 - SIMILAR_SHARE);
        let tier = groups[from..].iter().take_while(|g| g.overlap_ms >= similar).count();
        groups[from..from + tier].sort_by(|a, b| b.cpu_ms.total_cmp(&a.cpu_ms));
        from += tier;
    }
    let notable = |g: &StallContributor| g.overlap_ms >= NEGLIGIBLE_SHARE * window_ms;
    if groups.iter().any(notable) {
        groups.retain(notable);
    }
    groups.truncate(MAX_CONTRIBUTORS);
    groups
}

pub fn stall_hint(stall: &StallEvent) -> StallHint {
    if stall.duration_ms <= 0.0 {
        StallHint::Mixed
    } else if stall.cpu_ms >= 0.7 * stall.duration_ms {
        StallHint::CpuBound
    } else if stall.cpu_ms <= 0.1 * stall.duration_ms {
        StallHint::Waiting
    } else {
        StallHint::Mixed
    }
}

pub fn totals(processes: &[ProcessSpan]) -> Totals {
    processes.iter().fold(Totals::default(), |t, p| Totals {
        cpu_ms: t.cpu_ms + p.cpu_total_ms(),
        peak_rss_bytes: t.peak_rss_bytes.max(p.peak_rss_bytes),
        io_bytes: t.io_bytes.saturating_add(p.io_bytes),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdata::{build_trace, line, random_trace, span, Rng};

    fn trace_of(processes: Vec<ProcessSpan>, wall_ms: f64) -> Trace {
        Trace { processes, wall_ms, ..build_trace() }
    }

    /// `(depth, name, count)` of every lane.
    fn outline(w: &Waterfall) -> Vec<(usize, &str, usize)> {
        w.lanes.iter().map(|l| (l.depth, l.name.as_str(), l.count)).collect()
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-6
    }

    fn lane_with(intervals: &[(f64, f64)]) -> Lane {
        let processes = intervals.iter().enumerate();
        let all = processes.map(|(i, &(s, e))| span(i as u64 + 2, Some(1), "x", s, e)).collect();
        let tree_wall = intervals.iter().fold(0.0, |m: f64, i| m.max(i.1));
        let mut lane = waterfall(&trace_of(all, tree_wall), false, 0).lanes.remove(0);
        lane.intervals = intervals.to_vec();
        lane
    }

    fn names(s: &StallEvent) -> Vec<(&str, usize)> {
        s.active_processes.iter().map(|c| (c.name.as_str(), c.count)).collect()
    }

    /// Stall of a run that printed nothing at all.
    fn silent_run(processes: &[ProcessSpan], wall_ms: f64) -> StallEvent {
        find_stalls(&[], processes, wall_ms, 0.0, 1).remove(0)
    }

    #[test]
    fn folds_similar_siblings() {
        let w = waterfall(&build_trace(), true, 0);
        assert_eq!(
            outline(&w),
            [(0, "cargo", 1), (1, "git fetch", 1), (1, "rustc", 17), (2, "ld", 1)]
        );
        let rustc = &w.lanes[2];
        assert_eq!(rustc.detail.as_deref(), Some("app"));
        assert_eq!(rustc.peak_rss_bytes, 812 * 1024 * 1024);
        assert_eq!((rustc.start_ms, rustc.end_ms), (2_700.0, 11_900.0));
        assert!(rustc.intervals.windows(2).all(|i| i[0].0 <= i[1].0));
        // At least one of them was running all the time.
        assert!(close(rustc.busy_ms, 9_200.0) && rustc.cpu_ms > rustc.busy_ms);
        assert_eq!((w.hidden_lanes, w.hidden_processes), (0, 0));
    }

    #[test]
    fn folding_reaches_the_children_of_folded_lanes() {
        let mut all = vec![span(1, None, "make", 0.0, 100.0)];
        for i in 0..16 {
            let at = i as f64 * 5.0;
            all.push(span(10 + i, Some(1), "rustc", at, at + 10.0));
            all.push(span(50 + i, Some(10 + i), "ld", at + 8.0, at + 10.0));
        }
        let w = waterfall(&trace_of(all.clone(), 100.0), true, 0);
        assert_eq!(outline(&w), [(0, "make", 1), (1, "rustc", 16), (2, "ld", 16)]);
        let w = waterfall(&trace_of(all, 100.0), false, 0);
        assert_eq!(w.lanes.len(), 33);
        assert_eq!(
            outline(&w)[..5],
            [(0, "make", 1), (1, "rustc", 1), (2, "ld", 1), (1, "rustc", 1), (2, "ld", 1)]
        );
    }

    #[test]
    fn two_siblings_stay_separate() {
        let all = vec![
            span(1, None, "sh", 0.0, 10.0),
            span(2, Some(1), "b", 5.0, 9.0),
            span(3, Some(1), "a", 1.0, 2.0),
            span(4, Some(1), "b", 0.5, 3.0),
        ];
        let w = waterfall(&trace_of(all, 10.0), true, 0);
        assert_eq!(outline(&w), [(0, "sh", 1), (1, "b", 1), (1, "a", 1), (1, "b", 1)]);
        assert_eq!(w.lanes[1].start_ms, 0.5);
    }

    #[test]
    fn repairs_damaged_trees() {
        let all = vec![
            // A cycle that is not connected to anything.
            span(5, Some(6), "a", 1.0, 2.0),
            span(6, Some(5), "b", 1.0, 2.0),
            span(1, None, "root", 0.0, 10.0),
            // Unknown parent, its own parent, and an id that exists twice.
            span(7, Some(99), "c", 2.0, 3.0),
            span(8, Some(8), "d", 3.0, 4.0),
            span(7, Some(1), "e", 4.0, 5.0),
            span(9, Some(7), "f", 4.0, 5.0),
        ];
        let w = waterfall(&trace_of(all, 10.0), true, 0);
        assert_eq!(
            outline(&w),
            [
                (0, "root", 1),
                (1, "a", 1),
                (2, "b", 1),
                (1, "c", 1),
                (2, "f", 1),
                (1, "d", 1),
                (1, "e", 1)
            ]
        );
    }

    #[test]
    fn a_trace_that_is_one_big_cycle_has_a_root() {
        let all = (0..5).map(|i| span(i, Some((i + 1) % 5), "x", 0.0, 1.0)).collect();
        let w = waterfall(&trace_of(all, 1.0), true, 0);
        assert_eq!(w.lanes.iter().map(|l| l.count).sum::<usize>(), 5);
        assert_eq!(w.lanes[0].depth, 0);
    }

    #[test]
    fn deep_chains_do_not_overflow_the_stack() {
        let n = 50_000;
        let all = (0..n).map(|i| span(i, i.checked_sub(1), "sh", 0.0, 1.0)).collect();
        let w = waterfall(&trace_of(all, 1.0), true, 12);
        assert_eq!(w.lanes.len(), 12);
        assert_eq!(w.hidden_processes, n as usize - 12);
    }

    #[test]
    fn lane_limit_keeps_important_lanes_and_their_ancestors() {
        let mut all = vec![
            span(1, None, "npm", 0.0, 100.0),
            span(2, Some(1), "wrapper", 50.0, 51.0),
            span(3, Some(2), "heavy", 50.0, 51.0),
            span(4, Some(1), "medium", 10.0, 40.0),
            span(5, Some(1), "conhost.exe", 0.0, 100.0),
        ];
        all[2].cpu_user_ms = 5_000.0;
        let t = trace_of(all, 100.0);
        let w = waterfall(&t, true, 4);
        assert_eq!(
            outline(&w),
            [(0, "npm", 1), (1, "medium", 1), (1, "wrapper", 1), (2, "heavy", 1)]
        );
        assert_eq!((w.hidden_lanes, w.hidden_processes), (1, 1));
        // `heavy` needs two lanes, so the next best one that fits is taken.
        assert_eq!(outline(&waterfall(&t, true, 2)), [(0, "npm", 1), (1, "medium", 1)]);
        assert_eq!(outline(&waterfall(&t, true, 1)), [(0, "npm", 1)]);
    }

    #[test]
    fn empty_and_zero_length_traces() {
        assert_eq!(waterfall(&trace_of(Vec::new(), 10.0), true, 5), Waterfall::default());
        let w = waterfall(&trace_of(vec![span(1, None, "x", 0.0, 5.0)], 0.0), true, 5);
        assert_eq!((w.lanes[0].end_ms, w.lanes[0].busy_ms), (0.0, 0.0));
        assert_eq!(density(&w.lanes[0], 0.0, 4), [0.0; 4]);
        assert!(find_stalls(&[], &[], 0.0, 0.0, 5).is_empty());
    }

    #[test]
    fn density_is_the_average_number_of_processes() {
        let lane = lane_with(&[(0.0, 50.0), (0.0, 25.0), (25.0, 30.0)]);
        // Buckets of 10: averages 2, 2, 1.5 + 0 .. and so on, divided by 2.
        let d = density(&lane, 100.0, 10);
        assert_eq!(d, [1.0, 1.0, 1.0, 0.5, 0.5, 0.0, 0.0, 0.0, 0.0, 0.0]);
        assert_eq!(density(&lane, 100.0, 1), [1.0]);
        assert!(density(&lane, 100.0, 0).is_empty());
    }

    #[test]
    fn density_marks_very_short_processes() {
        let d = density(&lane_with(&[(0.0, 50.0), (75.0, 75.0), (100.0, 100.0)]), 100.0, 4);
        assert_eq!(d[..3], [1.0, 1.0, 0.0]);
        assert!(d[3] > 0.0 && d[3] < 0.01);
        assert_eq!(density(&lane_with(&[(30.0, 30.0)]), 100.0, 4), [0.0, 1.0, 0.0, 0.0]);
    }

    #[test]
    fn density_matches_a_direct_computation() {
        let mut rng = Rng::new(3);
        for _ in 0..200 {
            let wall = 10.0 + rng.unit() * 5_000.0;
            let buckets = 1 + rng.below(120);
            let width = wall / buckets as f64;
            let intervals: Vec<(f64, f64)> = (0..1 + rng.below(40))
                .map(|_| {
                    let start = rng.unit() * wall;
                    (start, (start + width * (0.01 + rng.unit() * 20.0)).min(wall))
                })
                .filter(|(s, e)| e - s > width * 0.002)
                .collect();
            if intervals.is_empty() {
                continue;
            }
            let covered = |b: usize| {
                let (from, to) = (b as f64 * width, (b + 1) as f64 * width);
                intervals.iter().map(|i| (i.1.min(to) - i.0.max(from)).max(0.0)).sum::<f64>()
            };
            let highest = (0..buckets).map(covered).fold(0.0, f64::max);
            for (b, got) in density(&lane_with(&intervals), wall, buckets).iter().enumerate() {
                let want = covered(b) / highest;
                assert!((f64::from(*got) - want).abs() < 1e-4, "bucket {b}: {got} != {want}");
            }
        }
    }

    #[test]
    fn finds_the_stalls_of_a_build() {
        let t = build_trace();
        let stalls = find_stalls(&t.lines, &t.processes, t.wall_ms, 500.0, 3);
        assert_eq!(stalls.len(), 3);
        assert!(stalls.windows(2).all(|s| s[0].duration_ms >= s[1].duration_ms));

        let s = &stalls[0];
        assert!(close(s.duration_ms, 3_590.0) && close(s.start_ms, 8_390.0));
        assert_eq!(s.after_line, "Compiling app v0.1.0 (/work/app)");
        assert_eq!(s.before_line, "Finished `dev` profile in 11.98s");
        // Three compilers from before the stall ended during it.
        assert_eq!(names(s), [("rustc", 4), ("ld", 1)]);
        assert_eq!(s.active_processes[0].detail.as_deref(), Some("app"));
        assert!(close(s.active_processes[0].overlap_ms, 3_510.0));
        let sum: f64 = s.active_processes.iter().map(|c| c.cpu_ms).sum();
        assert!(sum > 3_500.0 * 0.8 && s.cpu_ms > sum);

        let fetch = find_stalls(&t.lines[..2], &t.processes, 2_700.0, 2_000.0, 9).remove(0);
        assert_eq!(names(&fetch), [("git fetch", 1)]);
    }

    #[test]
    fn stalls_at_the_start_and_before_the_exit() {
        let lines =
            [line(900.0, 900.0, ""), line(1_000.0, 100.0, "  hello "), line(1_001.0, 1.0, " ")];
        let stalls = find_stalls(&lines, &[], 3_000.0, 500.0, 10);
        assert_eq!(stalls.len(), 2);
        assert_eq!((&*stalls[0].after_line, &*stalls[0].before_line), ("hello", "(exit)"));
        assert!(close(stalls[0].duration_ms, 1_999.0));
        assert_eq!((&*stalls[1].after_line, &*stalls[1].before_line), ("(start)", "hello"));
        assert!(stalls[0].active_processes.is_empty());

        let silent = silent_run(&[], 10.0);
        assert_eq!((&*silent.after_line, &*silent.before_line), ("(start)", "(exit)"));
    }

    #[test]
    fn stall_length_comes_from_the_delta() {
        // Lines between these two were dropped: only the last 700 ms were silent.
        let mut lines = [line(100.0, 100.0, "a"), line(5_000.0, 700.0, "b")];
        lines[1].redraws = 7;
        let stalls = find_stalls(&lines, &[], 5_000.0, 200.0, 10);
        assert_eq!(stalls.len(), 1);
        assert!(close(stalls[0].start_ms, 4_300.0) && close(stalls[0].duration_ms, 700.0));
        assert_eq!(stalls[0].redraws, 7);
    }

    #[test]
    fn stall_limits() {
        let lines: Vec<TimedLine> = (1..=5).map(|i| line(i as f64 * 100.1, 100.1, "x")).collect();
        let count = |min, max| find_stalls(&lines, &[], 500.5, min, max).len();
        assert_eq!(
            (count(100.1, 10), count(100.2, 10), count(0.0, 2), count(0.0, 0)),
            (5, 0, 2, 0)
        );
    }

    #[test]
    fn waiting_parents_are_left_out() {
        let all = [
            span(1, None, "npm", 0.0, 1_000.0),
            span(2, Some(1), "cmd", 10.0, 1_000.0),
            span(3, Some(2), "node", 20.0, 995.0),
        ];
        assert_eq!(names(&silent_run(&all, 1_000.0)), [("node", 1)]);
        // Here the child explains only half of the time.
        let all = [span(1, None, "npm", 0.0, 1_000.0), span(2, Some(1), "node", 0.0, 500.0)];
        assert_eq!(names(&silent_run(&all, 1_000.0)), [("npm", 1), ("node", 1)]);
    }

    #[test]
    fn a_loop_of_short_children_is_named() {
        let run = |busy: f64| {
            let mut all = vec![span(1, None, "sh", 0.0, 1_000.0)];
            all.extend((0..50).map(|i| {
                let start = i as f64 * 20.0;
                span(i + 2, Some(1), "sleep", start, start + busy)
            }));
            silent_run(&all, 1_000.0)
        };
        let tight = run(18.0);
        assert_eq!(names(&tight), [("sleep", 50)]);
        assert!(close(tight.active_processes[0].overlap_ms, 900.0));
        // With long pauses in between, the shell itself matters as well.
        assert_eq!(names(&run(10.0)), [("sh", 1), ("sleep", 50)]);
    }

    #[test]
    fn similar_overlaps_are_ordered_by_cpu() {
        let mut all = vec![
            span(1, None, "sh", 0.0, 1_000.0),
            span(2, Some(1), "watcher", 0.0, 1_000.0),
            span(3, Some(1), "worker", 0.0, 970.0),
            span(4, Some(1), "short", 0.0, 500.0),
        ];
        all[1].cpu_user_ms = 1.0;
        all[1].cpu_kernel_ms = 0.0;
        let s = silent_run(&all, 1_000.0);
        assert_eq!(names(&s), [("worker", 1), ("watcher", 1), ("short", 1)]);
    }

    #[test]
    fn contributors_are_limited_and_notable() {
        let mut all = vec![span(1, None, "sh", 0.0, 1_000.0)];
        all.extend((0..8).map(|i| span(i + 2, Some(1), &format!("t{i}"), 0.0, 1_000.0)));
        all.push(span(20, Some(1), "blip", 0.0, 2.0));
        assert_eq!(silent_run(&all, 1_000.0).active_processes.len(), 4);

        let all = [
            span(1, None, "sh", 0.0, 1_000.0),
            span(2, Some(1), "node", 0.0, 990.0),
            span(3, Some(1), "blip", 0.0, 2.0),
        ];
        assert_eq!(names(&silent_run(&all, 1_000.0)), [("node", 1)]);
    }

    #[test]
    fn console_hosts_are_never_blamed() {
        let mut all = vec![
            span(1, None, "node", 0.0, 1_000.0),
            span(2, Some(1), "conhost.exe", 1.0, 1_000.0),
        ];
        all[0].cpu_user_ms = 10.0;
        assert_eq!(names(&silent_run(&all, 1_000.0)), [("node", 1)]);
        all.remove(0);
        assert_eq!(names(&silent_run(&all, 1_000.0)), [("conhost", 1)]);
    }

    #[test]
    fn an_idle_service_does_not_hide_its_busy_parent() {
        let mut all =
            vec![span(1, None, "node", 0.0, 1_000.0), span(2, Some(1), "esbuild", 50.0, 1_000.0)];
        all[1].cpu_user_ms = 20.0;
        all[1].cpu_kernel_ms = 5.0;
        assert_eq!(names(&silent_run(&all, 1_000.0)), [("node", 1), ("esbuild", 1)]);
        // An idle parent does wait for its idle child.
        all[0].cpu_user_ms = 30.0;
        all[0].cpu_kernel_ms = 0.0;
        assert_eq!(names(&silent_run(&all, 1_000.0)), [("esbuild", 1)]);
    }

    #[test]
    fn cpu_is_spread_over_the_lifetime() {
        let mut p = span(1, None, "x", 0.0, 1_000.0);
        p.cpu_user_ms = 400.0;
        p.cpu_kernel_ms = 100.0;
        let s = find_stalls(&[line(200.0, 200.0, "a")], &[p], 1_000.0, 500.0, 1).remove(0);
        assert!(close(s.cpu_ms, 400.0) && close(s.active_processes[0].cpu_ms, 400.0));
    }

    #[test]
    fn stall_hints() {
        let hint = |cpu_ms: f64, duration_ms: f64| {
            stall_hint(&StallEvent { cpu_ms, duration_ms, ..silent_run(&[], 1.0) })
        };
        assert_eq!(hint(700.0, 1_000.0), StallHint::CpuBound);
        assert_eq!(hint(4_000.0, 1_000.0), StallHint::CpuBound);
        assert_eq!(hint(699.0, 1_000.0), StallHint::Mixed);
        assert_eq!(hint(101.0, 1_000.0), StallHint::Mixed);
        assert_eq!(hint(100.0, 1_000.0), StallHint::Waiting);
        assert_eq!(hint(0.0, 0.0), StallHint::Mixed);
    }

    #[test]
    fn random_traces_keep_the_invariants() {
        for seed in 0..1_500 {
            let t = random_trace(seed, seed % 2 == 1);
            for (collapse, max_lanes) in [(true, 0), (true, 6), (false, 0), (false, 3)] {
                let w = waterfall(&t, collapse, max_lanes);
                let shown: usize = w.lanes.iter().map(|l| l.count).sum();
                assert_eq!(shown + w.hidden_processes, t.processes.len(), "seed {seed}");
                assert!(max_lanes == 0 || w.lanes.len() <= max_lanes, "seed {seed}");
                assert!(max_lanes > 0 || w.hidden_lanes == 0, "seed {seed}");
                for (i, l) in w.lanes.iter().enumerate() {
                    assert_eq!(l.depth == 0, i == 0, "seed {seed}");
                    // Every parent is shown, so depth never jumps down by more than one.
                    assert!(i == 0 || l.depth <= w.lanes[i - 1].depth + 1, "seed {seed}");
                    assert_eq!(l.count, l.intervals.len());
                    assert!(0.0 <= l.start_ms && l.start_ms <= l.end_ms && l.end_ms <= t.wall_ms);
                    assert!((0.0..=t.wall_ms).contains(&l.busy_ms), "seed {seed}");
                    assert!(l.cpu_ms.is_finite() && l.cpu_ms >= 0.0);
                    let d = density(l, t.wall_ms, 37);
                    assert!(d.iter().all(|v| (0.0..=1.0).contains(v)), "seed {seed}");
                    assert!(t.wall_ms == 0.0 || d.contains(&1.0), "seed {seed}");
                }
            }

            let stalls = find_stalls(&t.lines, &t.processes, t.wall_ms, 5.0, 10);
            assert!(stalls.len() <= 10);
            assert!(stalls.windows(2).all(|s| s[0].duration_ms >= s[1].duration_ms));
            for s in &stalls {
                assert!(0.0 <= s.start_ms && s.end_ms <= t.wall_ms, "seed {seed}");
                assert!(close(s.duration_ms, s.end_ms - s.start_ms) && s.cpu_ms >= 0.0);
                assert!(!s.after_line.trim().is_empty() && !s.before_line.trim().is_empty());
                let running =
                    t.processes.iter().any(|p| p.start_ms.max(s.start_ms) < p.end_ms.min(s.end_ms));
                assert!(!running || !s.active_processes.is_empty(), "seed {seed}");
                assert!(s.active_processes.len() <= 4);
                for c in &s.active_processes {
                    assert!(c.count > 0 && c.overlap_ms > 0.0);
                    assert!(c.overlap_ms <= s.duration_ms + 1e-6, "seed {seed}");
                    assert!(c.cpu_ms <= s.cpu_ms + 1e-6, "seed {seed}");
                }
            }
        }
    }

    #[test]
    fn large_traces_are_handled() {
        let mut all = vec![span(0, None, "make", 0.0, 50_000.0)];
        all.extend((1..5_000u64).map(|i| {
            let start = i as f64 * 10.0;
            span(i, Some(i / 8), ["cc", "sh", "as"][i as usize % 3], start, start + 90.0)
        }));
        let lines: Vec<TimedLine> = (1..=50_000).map(|i| line(i as f64, 1.0, "x")).collect();
        let stalls = find_stalls(&lines, &all, 50_500.0, 0.0, 20);
        assert_eq!(stalls.len(), 20);
        assert!(close(stalls[0].duration_ms, 500.0));
        let w = waterfall(&trace_of(all, 50_500.0), true, 40);
        assert!(w.lanes.len() <= 40);
        assert!(w.lanes.iter().all(|l| density(l, 50_500.0, 300).len() == 300));
    }
}

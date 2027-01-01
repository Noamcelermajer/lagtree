//! Turns a trace into what the reports show: waterfall lanes, stalls, totals.

use std::collections::HashMap;

use crate::label::{is_console_host, label, Label};
use crate::model::{ProcessSpan, StallContributor, StallEvent, TimedLine, Trace};

/// Siblings with the same name are folded into one lane from this number on.
const FOLD_FROM: usize = 3;
/// A process whose children cover this share of its time waited for them...
const WAITED_SHARE: f64 = 0.8;
/// ...and one that did something itself for less than this share did not cause a stall.
const OWN_SHARE: f64 = 0.2;
/// A process that used less CPU time than this share of its time was idle.
const IDLE_SHARE: f64 = 0.1;
/// Times that differ by less than this share are ordered by CPU time instead.
const SIMILAR_SHARE: f64 = 0.05;
/// What was active for less than this share of a stall did not cause it.
const NEGLIGIBLE_SHARE: f64 = 0.05;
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
    /// False if the CPU time, memory and I/O of a process in the lane are unknown, see
    /// [`ProcessSpan::measured`].
    pub measured: bool,
    /// `(start_ms, end_ms)` of every process in the lane.
    pub intervals: Vec<(f64, f64)>,
    /// How many processes of the lane ran at the same time at most.
    pub most_at_once: usize,
    /// When the processes used their CPU time. Covers all of their `intervals`.
    pub cpu_pieces: Vec<CpuPiece>,
    /// At least one process was still running when the measurement ended.
    pub still_running: bool,
}

/// A part of the life of a process in which its CPU time grew evenly.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CpuPiece {
    pub start_ms: f64,
    pub end_ms: f64,
    pub cpu_ms: f64,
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
    /// The CPU time of a process is unknown, and the others do not explain the stall.
    Unknown,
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

/// All processes with the same name, wherever they are in the tree.
pub(crate) struct NamedLane {
    pub lane: Lane,
    /// Time in which the processes ran, but none of those they waited for.
    pub own_ms: f64,
    /// They did next to nothing but wait for others, as shells and script runners do.
    pub only_waited: bool,
}

pub(crate) fn lanes_by_name(trace: &Trace) -> Vec<NamedLane> {
    if trace.processes.is_empty() {
        return Vec::new();
    }
    let tree = Tree::new(&trace.processes, trace.wall_ms);
    let waited_for = tree.waited_for();
    let mut all: Vec<usize> = (0..trace.processes.len()).collect();
    tree.sort_by_start(&mut all);
    group_by_name(all, |&i| &tree.labels[i].name)
        .into_iter()
        .map(|(name, members)| {
            let lane = tree.node(&members, 0).lane;
            let mut waits = Vec::new();
            for &m in &members {
                let others = waited_for[m].iter().filter(|&&o| tree.labels[o].name != *name);
                waits.extend(others.filter_map(|&o| tree.wait(m, o, tree.spans[m])));
            }
            let waited_ms = union_ms(&waits);
            let only_waited = !waits.is_empty()
                && waited_ms >= WAITED_SHARE * lane.busy_ms
                && lane.cpu_ms < IDLE_SHARE * lane.busy_ms;
            NamedLane { own_ms: (lane.busy_ms - waited_ms).max(0.0), only_waited, lane }
        })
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
    /// See [`cpu_curve`].
    cpu: Vec<Vec<(f64, f64)>>,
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
        let spans: Vec<(f64, f64)> = processes.iter().map(span).collect();
        Self {
            processes,
            cpu: processes.iter().zip(&spans).map(|(p, &span)| cpu_curve(p, span)).collect(),
            spans,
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

    /// Which processes each one may have waited for: its children, and those that a child
    /// left behind. Git Bash starts programs through a process that exits at once. When
    /// they did is what [`Self::wait`] tells.
    fn waited_for(&self) -> Vec<Vec<usize>> {
        let helpers = self.helpers();
        let mut waited_for = vec![Vec::new(); self.parents.len()];
        for (i, parent) in self.parents.iter().enumerate().filter(|(i, _)| !helpers[*i]) {
            let Some(parent) = *parent else { continue };
            waited_for[parent].push(i);
            let (parent_end_ms, end_ms) = (self.spans[parent].1, self.spans[i].1);
            if parent_end_ms < end_ms {
                // Nobody is left to wait for the end of a daemon, only for what it does.
                let until_ms = if self.processes[i].exited { end_ms } else { parent_end_ms };
                let ancestor = self.ancestors(parent).find(|&p| self.spans[p].1 > until_ms);
                if let Some(ancestor) = ancestor {
                    waited_for[ancestor].push(i);
                }
            }
        }
        waited_for
    }

    /// The part of `span` in which a process may have waited for `other`, one of its
    /// [`Self::waited_for`]. But nobody waited for a service that idled while the process
    /// worked, or that was still running when the process had ended.
    fn wait(&self, index: usize, other: usize, span: (f64, f64)) -> Option<(f64, f64)> {
        let shared = overlap(self.spans[other], span)?;
        let needless = self.worked(index, shared) || self.outlived(other, index);
        let service = self.idled(other, shared) && !self.finished(other, span.1);
        (!(needless && service)).then_some(shared)
    }

    fn ancestors(&self, index: usize) -> impl Iterator<Item = usize> + '_ {
        std::iter::successors(self.parents[index], |&p| self.parents[p])
    }

    /// The process used a notable amount of CPU time during `span`.
    fn worked(&self, index: usize, span: (f64, f64)) -> bool {
        self.cpu_during(index, span) >= IDLE_SHARE * (span.1 - span.0)
    }

    /// The opposite of [`Self::worked`], if the CPU time is known.
    fn idled(&self, index: usize, span: (f64, f64)) -> bool {
        self.processes[index].measured && !self.worked(index, span)
    }

    /// The process ended by itself until `ms`, so it had something to do. A server has to
    /// be stopped, which usually shows in its exit code.
    fn finished(&self, index: usize, ms: f64) -> bool {
        let process = &self.processes[index];
        process.exited && self.spans[index].1 <= ms && process.exit_code.unwrap_or(0) == 0
    }

    /// The process was still running at the end of the measurement, and `other` was not.
    fn outlived(&self, index: usize, other: usize) -> bool {
        !self.processes[index].exited && self.processes[other].exited
    }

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
                    && self.processes[i].measured
                    && cpu >= 0.5 * life
                    && self.duration_ms(i) >= 0.5 * life
                    && self.cpu_ms(i) < 0.1 * cpu
            })
        };
        (0..self.processes.len())
            .map(|i| is_console_host(&self.processes[i]) || idles_beside_parent(i))
            .collect()
    }

    fn duration_ms(&self, index: usize) -> f64 {
        let (start, end) = self.spans[index];
        end - start
    }

    fn cpu_ms(&self, index: usize) -> f64 {
        cpu_ms(&self.processes[index])
    }

    /// CPU time that a process used during `span`.
    fn cpu_during(&self, index: usize, span: (f64, f64)) -> f64 {
        let used_until = |ms: f64| value_at(&self.cpu[index], ms);
        // Rounding must not make it negative.
        (used_until(span.1) - used_until(span.0)).max(0.0)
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
        let cpu_pieces = members.iter().flat_map(|&m| pieces(&self.cpu[m])).collect();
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
            measured: processes().all(|p| p.measured),
            most_at_once: most_at_once(&intervals),
            intervals,
            cpu_pieces,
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

/// The time that two intervals have in common, if there is any.
fn overlap(a: (f64, f64), b: (f64, f64)) -> Option<(f64, f64)> {
    Some((a.0.max(b.0), a.1.min(b.1))).filter(|(start, end)| end > start)
}

/// Time covered by at least one interval.
fn union_ms(intervals: &[(f64, f64)]) -> f64 {
    let mut sorted = intervals.to_vec();
    sorted.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut total = 0.0;
    let mut covered_to = f64::NEG_INFINITY;
    for (start, end) in sorted {
        if end > covered_to {
            total += end - start.max(covered_to);
            covered_to = end;
        }
    }
    total
}

/// How many of the intervals overlap at most. One that ends when the next one starts does
/// not overlap it.
fn most_at_once(intervals: &[(f64, f64)]) -> usize {
    let mut changes: Vec<(f64, i32)> =
        intervals.iter().flat_map(|&(start, end)| [(start, 1), (end, -1)]).collect();
    changes.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    let mut running = 0;
    let most = changes.into_iter().map(|(_, change)| {
        running += change;
        running
    });
    // Without a duration, a process ends before it starts here.
    most.max().unwrap_or(0).max(1) as usize
}

fn cpu_ms(process: &ProcessSpan) -> f64 {
    sane_ms(process.cpu_total_ms())
}

/// The CPU time a process used until certain points in time, from the start to the end of
/// its `span`. Both values ascend, whatever the samples look like.
fn cpu_curve(process: &ProcessSpan, span: (f64, f64)) -> Vec<(f64, f64)> {
    let total = cpu_ms(process);
    let mut last = (span.0, 0.0);
    let mut curve = vec![last];
    for &(ms, cpu) in &process.cpu_samples {
        if ms > last.0 && ms < span.1 && cpu >= last.1 {
            // Samples are rounded, so they can exceed the total a little.
            last = (ms, cpu.min(total));
            curve.push(last);
        }
    }
    curve.push((span.1, total));
    curve
}

fn pieces(curve: &[(f64, f64)]) -> Vec<CpuPiece> {
    let piece =
        |p: &[(f64, f64)]| CpuPiece { start_ms: p[0].0, end_ms: p[1].0, cpu_ms: p[1].1 - p[0].1 };
    curve.windows(2).map(piece).collect()
}

/// Value of a [`cpu_curve`] at a point in time.
fn value_at(curve: &[(f64, f64)], ms: f64) -> f64 {
    match curve.partition_point(|p| p.0 <= ms) {
        0 => 0.0,
        next if next == curve.len() => curve[next - 1].1,
        next => {
            let (a, b) = (curve[next - 1], curve[next]);
            a.1 + (b.1 - a.1) * (ms - a.0) / (b.0 - a.0)
        }
    }
}

/// Cut the run into `buckets` equal slices and spread `(start_ms, end_ms, amount)` over
/// those it touches. `None` for slices that nothing touches.
fn spread(
    parts: impl Iterator<Item = (f64, f64, f64)>,
    wall_ms: f64,
    buckets: usize,
) -> Vec<Option<f64>> {
    let wall_ms = sane_ms(wall_ms);
    if wall_ms == 0.0 || buckets == 0 {
        return vec![None; buckets];
    }
    // Rounding errors at the edge of a slice must not touch the next one.
    const SLIVER: f64 = 1e-6;
    let position = |ms: f64| {
        let at = clamp_ms(ms, wall_ms) / wall_ms * buckets as f64;
        if (at - at.round()).abs() < SLIVER {
            at.round()
        } else {
            at
        }
    };

    // What falls into slices that are covered partly.
    let mut partly = vec![0.0; buckets];
    // Changes in the amount per slice, for parts that cover whole slices.
    let mut rates = vec![0.0; buckets + 1];
    // Changes in the number of parts that touch a slice.
    let mut touching = vec![0i64; buckets + 1];
    for (start_ms, end_ms, amount) in parts {
        let from = position(start_ms);
        let to = position(end_ms).max(from);
        let first = (from as usize).min(buckets - 1);
        let last = (to.ceil() as usize).saturating_sub(1).clamp(first, buckets - 1);
        touching[first] += 1;
        touching[last + 1] -= 1;
        if first == last {
            partly[first] += amount;
            continue;
        }
        let rate = amount / (to - from);
        partly[first] += rate * ((first + 1) as f64 - from);
        partly[last] += rate * (to - last as f64);
        rates[first + 1] += rate;
        rates[last] -= rate;
    }

    let (mut rate, mut count) = (0.0, 0);
    partly
        .into_iter()
        .zip(rates.iter().zip(&touching))
        .map(|(partly, (rate_change, count_change))| {
            rate += rate_change;
            count += count_change;
            (count > 0).then_some((partly + rate).max(0.0))
        })
        .collect()
}

/// How hard a lane worked in each of `buckets` equal slices of the run: the CPU time it
/// used, divided by what the processes that ran in the slice could have used with one core
/// each, as far as the machine has that many. `None` where no process of the lane ran.
pub fn load(lane: &Lane, wall_ms: f64, cpus: u32, buckets: usize) -> Vec<Option<f32>> {
    let most_ms = sane_ms(wall_ms) / buckets as f64 * f64::from(cpus.max(1));
    let running = lane.intervals.iter().map(|&(start, end)| (start, end, end - start));
    let used = lane.cpu_pieces.iter().map(|p| (p.start_ms, p.end_ms, p.cpu_ms));
    let share = |(running_ms, cpu_ms): (Option<f64>, Option<f64>)| {
        let (possible_ms, cpu_ms) = (running_ms?.min(most_ms), cpu_ms.unwrap_or(0.0));
        // Several threads can use more than the one core that a process is granted here,
        // and a process can be too short to measure.
        Some(if cpu_ms < possible_ms { cpu_ms / possible_ms } else { 1.0 } as f32)
    };
    spread(running, wall_ms, buckets)
        .into_iter()
        .zip(spread(used, wall_ms, buckets))
        .map(share)
        .collect()
}

/// The average number of running processes in each of `buckets` equal slices of the run,
/// divided by the lane's highest average. `0.0` means that none was running.
pub fn density(lane: &Lane, wall_ms: f64, buckets: usize) -> Vec<f32> {
    // Processes too short to measure still leave a mark.
    let least_ms = sane_ms(wall_ms) / buckets as f64 * 1e-3;
    let parts =
        lane.intervals.iter().map(|&(start, end)| (start, end, (end - start).max(least_ms)));
    let running = spread(parts, wall_ms, buckets);
    let highest = running.iter().flatten().copied().fold(f64::MIN_POSITIVE, f64::max);
    running.into_iter().map(|ms| (ms.unwrap_or(0.0) / highest) as f32).collect()
}

/// The longest waits between output lines, longest first, with their likely causes.
pub fn find_stalls(
    lines: &[TimedLine],
    processes: &[ProcessSpan],
    wall_ms: f64,
    min_ms: f64,
    max: usize,
) -> Vec<StallEvent> {
    let mut windows = windows(lines, wall_ms);
    windows.retain(|w| w.lasts(min_ms));
    windows.sort_by(|a, b| b.duration_ms().total_cmp(&a.duration_ms()));
    windows.truncate(max);
    if windows.is_empty() {
        return Vec::new();
    }

    let activity = (!processes.is_empty()).then(|| Activity::new(processes, wall_ms));
    windows
        .into_iter()
        .map(|w| {
            let (cpu_ms, (active_processes, more_groups)) =
                activity.as_ref().map_or_else(Default::default, |a| a.during(&w));
            let text =
                |l: &TimedLine| Some(l.text.trim()).filter(|t| !t.is_empty()).map(str::to_string);
            StallEvent {
                start_ms: w.start_ms,
                end_ms: w.end_ms,
                duration_ms: w.duration_ms(),
                previous_line: lines[..w.line].iter().rev().find_map(text),
                next_line: lines[w.line..].iter().find_map(text),
                redraws: lines.get(w.line).map_or(0, |l| l.redraws),
                cpu_ms,
                active_processes,
                more_groups,
            }
        })
        .collect()
}

/// A time without new output.
pub(crate) struct Window {
    start_ms: f64,
    end_ms: f64,
    /// Index of the line that ended it, or the number of lines if it was the exit.
    pub line: usize,
}

impl Window {
    pub fn duration_ms(&self) -> f64 {
        self.end_ms - self.start_ms
    }

    /// Long enough for a stall. The tolerance makes up for rounding errors.
    pub fn lasts(&self, min_ms: f64) -> bool {
        self.duration_ms() > 0.0 && self.duration_ms() >= sane_ms(min_ms) - 1e-6
    }
}

/// The time before every line and before the exit.
pub(crate) fn windows(lines: &[TimedLine], wall_ms: f64) -> Vec<Window> {
    let wall_ms = sane_ms(wall_ms);
    let before_line = |(line, l): (usize, &TimedLine)| {
        // Lines may have been dropped, so only the delta tells how long the silence
        // before a line was.
        let end_ms = clamp_ms(l.ts_ms, wall_ms);
        Window { start_ms: clamp_ms(l.ts_ms - sane_ms(l.delta_ms), end_ms), end_ms, line }
    };
    let last_ms = lines.last().map_or(0.0, |l| clamp_ms(l.ts_ms, wall_ms));
    let before_exit = Window { start_ms: last_ms, end_ms: wall_ms, line: lines.len() };
    lines.iter().enumerate().map(before_line).chain([before_exit]).collect()
}

/// The part of a process that falls into a window.
struct Active {
    index: usize,
    start_ms: f64,
    end_ms: f64,
    cpu_ms: f64,
    /// Time it did not just wait for other processes.
    own_ms: f64,
}

impl Active {
    fn span(&self) -> (f64, f64) {
        (self.start_ms, self.end_ms)
    }

    fn overlap_ms(&self) -> f64 {
        self.end_ms - self.start_ms
    }
}

/// Processes with the same name as an explanation of a stall.
struct Suspect {
    group: StallContributor,
    /// See [`Active::own_ms`].
    own_ms: f64,
    /// See [`Activity::stood_by`].
    stood_by: bool,
}

/// Answers what the processes did during a window.
struct Activity<'a> {
    tree: Tree<'a>,
    /// See [`Tree::waited_for`].
    waited_for: Vec<Vec<usize>>,
}

impl<'a> Activity<'a> {
    /// `processes` must not be empty.
    fn new(processes: &'a [ProcessSpan], wall_ms: f64) -> Self {
        let tree = Tree::new(processes, wall_ms);
        Self { waited_for: tree.waited_for(), tree }
    }

    /// CPU time of the whole tree during the window, and what the command waited for, as
    /// in [`most_relevant`].
    fn during(&self, window: &Window) -> (f64, (Vec<StallContributor>, u32)) {
        let tree = &self.tree;
        let whole = (window.start_ms, window.end_ms);
        let mut tree_cpu_ms = 0.0;
        let mut active = Vec::new();
        for (index, &span) in tree.spans.iter().enumerate() {
            let cpu_ms = tree.cpu_during(index, whole);
            tree_cpu_ms += cpu_ms;
            if let Some((start_ms, end_ms)) = overlap(span, whole) {
                let own_ms = self.own_ms(index, (start_ms, end_ms), cpu_ms);
                active.push(Active { index, start_ms, end_ms, cpu_ms, own_ms });
            }
        }
        active.sort_by(|a, b| a.start_ms.total_cmp(&b.start_ms));

        let is_host = |a: &Active| is_console_host(&tree.processes[a.index]);
        let only_hosts = active.iter().all(is_host);
        // Never removes everything: the tree has no cycles, so some active process waited
        // for no other active one.
        active.retain(|a| a.own_ms >= OWN_SHARE * a.overlap_ms() && (only_hosts || !is_host(a)));

        let groups = group_by_name(&active, |a| &tree.labels[a.index].name);
        let suspects = groups.into_iter().map(|(name, members)| {
            let spans: Vec<(f64, f64)> = members.iter().map(|m| m.span()).collect();
            let longest = members
                .iter()
                .reduce(|a, b| if b.overlap_ms() > a.overlap_ms() { b } else { a })
                .map(|m| m.index);
            let overlap_ms = union_ms(&spans).min(window.duration_ms());
            let group = StallContributor {
                name: name.clone(),
                detail: longest.and_then(|i| tree.labels[i].detail.clone()),
                count: members.len(),
                overlap_ms,
                cpu_ms: members.iter().map(|m| m.cpu_ms).sum(),
                measured: members.iter().all(|m| tree.processes[m.index].measured),
            };
            Suspect {
                group,
                own_ms: members.iter().map(|m| m.own_ms).sum::<f64>().min(overlap_ms),
                stood_by: members.iter().all(|m| self.stood_by(m, &active, window)),
            }
        });
        (tree_cpu_ms, most_relevant(suspects.collect(), window.duration_ms()))
    }

    /// The time within `span` in which a process did something itself: it waited for no
    /// other process, or it worked while it did.
    fn own_ms(&self, index: usize, span: (f64, f64), cpu_ms: f64) -> f64 {
        let others = self.waited_for[index].iter();
        let waits: Vec<(f64, f64)> =
            others.filter_map(|&other| self.tree.wait(index, other, span)).collect();
        let duration_ms = span.1 - span.0;
        (duration_ms - union_ms(&waits)).max(cpu_ms).min(duration_ms)
    }

    /// Idle next to something else that the command waited for, as a server is that a script
    /// starts for its tests: whoever started it worked meanwhile, or others came and went,
    /// or it idled in the background until after the end of the command.
    fn stood_by(&self, a: &Active, active: &[Active], window: &Window) -> bool {
        let tree = &self.tree;
        if !tree.idled(a.index, a.span()) {
            return false;
        }
        if tree.outlived(a.index, tree.root) {
            return true;
        }
        // Such as a download next to a loop that polls for it.
        if tree.finished(a.index, window.end_ms) {
            return false;
        }
        if tree.ancestors(a.index).any(|p| tree.worked(p, a.span())) {
            return true;
        }
        let (start_ms, end_ms) = tree.spans[a.index];
        let came_and_went = |other: &&Active| {
            let (start, end) = tree.spans[other.index];
            // What it started itself says nothing about it.
            start >= start_ms && end < end_ms && !tree.ancestors(other.index).any(|p| p == a.index)
        };
        let others: Vec<(f64, f64)> =
            active.iter().filter(came_and_went).map(Active::span).collect();
        let last_ms = others.iter().fold(0.0, |last: f64, o| last.max(o.1));
        // One that is the last to finish was needed, even if it failed.
        let alone_ms = a.end_ms - last_ms;
        union_ms(&others) >= 0.5 * a.overlap_ms()
            && (end_ms > window.end_ms || alone_ms < NEGLIGIBLE_SHARE * window.duration_ms())
    }
}

/// The groups that explain a stall best, and how many more there are. Those that did
/// something themselves for the longest time come first, but CPU time decides between
/// similar times.
fn most_relevant(mut suspects: Vec<Suspect>, window_ms: f64) -> (Vec<StallContributor>, u32) {
    suspects.sort_by(|a, b| b.own_ms.total_cmp(&a.own_ms));
    // Comparing "similar" pairwise would not be a consistent order, so form tiers.
    let mut from = 0;
    while from < suspects.len() {
        let similar = suspects[from].own_ms * (1.0 - SIMILAR_SHARE);
        let tier = suspects[from..].iter().take_while(|s| s.own_ms >= similar).count();
        suspects[from..from + tier].sort_by(|a, b| b.group.cpu_ms.total_cmp(&a.group.cpu_ms));
        from += tier;
    }
    suspects.sort_by_key(|s| s.stood_by);
    let mut groups: Vec<StallContributor> = suspects.into_iter().map(|s| s.group).collect();

    // Many short ones can make up a stall together.
    let least_ms = NEGLIGIBLE_SHARE * window_ms;
    let notable = |g: &StallContributor| g.overlap_ms >= least_ms;
    let short_ms: f64 = groups.iter().filter(|g| !notable(g)).map(|g| g.overlap_ms).sum();
    if short_ms < least_ms && groups.iter().any(notable) {
        groups.retain(notable);
    }

    let more = groups.len().saturating_sub(MAX_CONTRIBUTORS);
    if more > 0 {
        // Whoever reads the list must see that the CPU time of a process is unknown.
        let last = MAX_CONTRIBUTORS - 1;
        if let Some(unknown) = groups[last..].iter().position(|g| !g.measured) {
            groups.swap(last, last + unknown);
        }
        groups.truncate(MAX_CONTRIBUTORS);
    }
    (groups, more as u32)
}

pub fn stall_hint(stall: &StallEvent) -> StallHint {
    if stall.duration_ms <= 0.0 {
        StallHint::Mixed
    } else if stall.cpu_ms >= 0.7 * stall.duration_ms {
        StallHint::CpuBound
    } else if stall.active_processes.iter().any(|p| !p.measured) {
        StallHint::Unknown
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
    use crate::testdata::{build_trace, idle, line, random_trace, span, Rng};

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

    /// A process with a given CPU time and samples.
    fn sampled(mut p: ProcessSpan, cpu_ms: f64, samples: &[(f64, f64)]) -> ProcessSpan {
        (p.cpu_user_ms, p.cpu_kernel_ms) = (cpu_ms, 0.0);
        p.cpu_samples = samples.to_vec();
        p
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
        assert_eq!(load(&w.lanes[0], 0.0, 8, 4), [None; 4]);
        assert!(load(&w.lanes[0], 5.0, 8, 0).is_empty());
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
    fn load_is_high_where_a_process_worked() {
        // Works from 10 to 40, sleeps until 70, then works at half speed until 90.
        let p = sampled(
            span(1, None, "x", 10.0, 90.0),
            40.0,
            &[(40.0, 30.0), (70.0, 30.0), (80.0, 35.0)],
        );
        let lane = waterfall(&trace_of(vec![p], 100.0), true, 0).lanes.remove(0);
        let want = [0.0, 1.0, 1.0, 1.0, 0.0, 0.0, 0.0, 0.5, 0.5];
        let got = load(&lane, 100.0, 8, 10);
        assert_eq!((got[0], got[9]), (None, None));
        for (got, want) in got[1..9].iter().zip(&want[1..]) {
            assert!((got.unwrap() - want).abs() < 1e-6, "{got:?} instead of {want}");
        }
        // Only the time in which it ran counts in the first and the last slice.
        let coarse: Vec<f32> = load(&lane, 100.0, 8, 5).into_iter().flatten().collect();
        assert_eq!(coarse, [1.0, 1.0, 0.0, 0.25, 0.5]);
    }

    #[test]
    fn load_is_relative_to_the_cores_a_lane_can_use() {
        let busy = |id, start, end| sampled(span(id, Some(1), "cc", start, end), end - start, &[]);
        let all = vec![
            idle(span(1, None, "make", 0.0, 100.0)),
            busy(2, 0.0, 50.0),
            busy(3, 0.0, 50.0),
            busy(4, 0.0, 50.0),
            busy(5, 0.0, 25.0),
            // Starts when another one ends, so there are never more than four.
            busy(6, 25.0, 100.0),
        ];
        let lane = waterfall(&trace_of(all, 100.0), true, 0).lanes.remove(1);
        assert_eq!((lane.count, lane.most_at_once), (5, 4));
        let on = |cpus| load(&lane, 100.0, cpus, 4);
        // The last one keeps its core busy, although it is alone.
        assert_eq!(on(8), [Some(1.0); 4]);
        assert_eq!(on(0), [Some(1.0); 4]);

        let lazy = |id| sampled(span(id, Some(1), "cc", 0.0, 100.0), 25.0, &[]);
        let mut all = vec![idle(span(1, None, "make", 0.0, 100.0))];
        all.extend((2..10).map(lazy));
        let lane = waterfall(&trace_of(all, 100.0), true, 0).lanes.remove(1);
        // Eight processes at a quarter of a core each are all that two cores can do.
        let on = |cpus| load(&lane, 100.0, cpus, 2);
        assert_eq!((on(8), on(2)), (vec![Some(0.25); 2], vec![Some(1.0); 2]));
    }

    #[test]
    fn load_of_threads_and_very_short_processes() {
        let one = |p: ProcessSpan| waterfall(&trace_of(vec![p], 100.0), true, 0).lanes.remove(0);
        let threads = one(sampled(span(1, None, "x", 0.0, 50.0), 400.0, &[]));
        assert_eq!(load(&threads, 100.0, 8, 2), [Some(1.0), None]);
        let blip = one(sampled(span(1, None, "x", 75.0, 75.0), 5.0, &[]));
        assert_eq!(blip.most_at_once, 1);
        assert_eq!(load(&blip, 100.0, 8, 4), [None, None, None, Some(1.0)]);
    }

    #[test]
    fn overlaps_are_counted() {
        assert_eq!(most_at_once(&[]), 1);
        assert_eq!(most_at_once(&[(0.0, 1.0), (1.0, 2.0), (1.0, 1.0)]), 1);
        assert_eq!(most_at_once(&[(0.0, 5.0), (1.0, 2.0), (1.5, 9.0), (4.0, 4.5)]), 3);
    }

    #[test]
    fn finds_the_stalls_of_a_build() {
        let t = build_trace();
        let stalls = find_stalls(&t.lines, &t.processes, t.wall_ms, 500.0, 3);
        assert_eq!(stalls.len(), 3);
        assert!(stalls.windows(2).all(|s| s[0].duration_ms >= s[1].duration_ms));

        let s = &stalls[0];
        assert!(close(s.duration_ms, 3_590.0) && close(s.start_ms, 8_390.0));
        assert_eq!(s.previous_line.as_deref(), Some("Compiling app v0.1.0 (/work/app)"));
        assert_eq!(s.next_line.as_deref(), Some("Finished `dev` profile in 11.98s"));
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
        let around = |s: &StallEvent| (s.previous_line.clone(), s.next_line.clone());
        assert_eq!(around(&stalls[0]), (Some("hello".into()), None));
        assert!(close(stalls[0].duration_ms, 1_999.0));
        assert_eq!(around(&stalls[1]), (None, Some("hello".into())));
        assert!(stalls[0].active_processes.is_empty());

        assert_eq!(around(&silent_run(&[], 10.0)), (None, None));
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
            idle(span(1, None, "npm", 0.0, 1_000.0)),
            idle(span(2, Some(1), "cmd", 10.0, 1_000.0)),
            span(3, Some(2), "node", 20.0, 995.0),
        ];
        assert_eq!(names(&silent_run(&all, 1_000.0)), [("node", 1)]);
        // Here the child does not explain all of the time.
        let with_child = |end_ms: f64| {
            let parent = idle(span(1, None, "npm", 0.0, 1_000.0));
            silent_run(&[parent, span(2, Some(1), "node", 0.0, end_ms)], 1_000.0)
        };
        assert_eq!(names(&with_child(600.0)), [("node", 1), ("npm", 1)]);
        assert_eq!(names(&with_child(400.0)), [("npm", 1), ("node", 1)]);
    }

    #[test]
    fn programs_started_by_a_short_lived_process_are_named() {
        // Git Bash runs `sleep 3` and then `cc | cat` like this.
        let all = [
            idle(span(1, None, "bash", 0.0, 5_000.0)),
            idle(span(2, Some(1), "bash", 40.0, 60.0)),
            idle(span(3, Some(2), "sleep", 55.0, 3_070.0)),
            idle(span(4, Some(1), "bash", 3_080.0, 3_100.0)),
            idle(span(5, Some(1), "bash", 3_080.0, 3_100.0)),
            span(6, Some(4), "cc", 3_095.0, 4_950.0),
            idle(span(7, Some(5), "cat", 3_095.0, 4_960.0)),
        ];
        let lines = [line(3_075.0, 3_075.0, "slept"), line(5_000.0, 1_925.0, "built")];
        let stalls = find_stalls(&lines, &all, 5_000.0, 500.0, 5);
        assert_eq!(names(&stalls[0]), [("sleep", 1)]);
        assert_eq!(names(&stalls[1]), [("cc", 1), ("cat", 1)]);
    }

    #[test]
    fn nobody_waits_for_a_service_that_outlives_everything() {
        // The script sleeps itself, next to a server that its parent has left behind.
        let all = [
            idle(span(1, None, "script", 0.0, 1_000.0)),
            idle(span(2, Some(1), "launcher", 10.0, 30.0)),
            idle(span(3, Some(2), "server", 20.0, 1_000.0)),
        ];
        let want = vec![("script", 1), ("server", 1)];
        assert_eq!(names(&silent_run(&all, 1_000.0)), want);
        // This one is a child of the script itself and still runs when that has ended.
        let server =
            ProcessSpan { exited: false, ..idle(span(2, Some(1), "server", 0.0, 1_000.0)) };
        assert_eq!(names(&silent_run(&[all[0].clone(), server], 1_000.0)), want);
    }

    #[test]
    fn a_parent_that_works_itself_is_named() {
        let with_parent_cpu = |cpu_ms: f64| {
            let all = [
                sampled(span(1, None, "main", 0.0, 1_000.0), cpu_ms, &[]),
                sampled(span(2, Some(1), "child", 50.0, 1_000.0), 200.0, &[]),
            ];
            silent_run(&all, 1_000.0)
        };
        assert_eq!(names(&with_parent_cpu(1_000.0)), [("main", 1), ("child", 1)]);
        assert_eq!(names(&with_parent_cpu(210.0)), [("child", 1), ("main", 1)]);
        assert_eq!(names(&with_parent_cpu(190.0)), [("child", 1)]);
    }

    #[test]
    fn the_longest_step_comes_first() {
        // The command does a part itself and starts a child for the rest.
        let split = |own_ms: f64, cpu_ms: f64| {
            let all = [
                sampled(span(1, None, "main", 0.0, 1_000.0), cpu_ms, &[(own_ms, cpu_ms)]),
                span(2, Some(1), "child", own_ms, 1_000.0),
            ];
            names(&silent_run(&all, 1_000.0))[0].0.to_string()
        };
        for cpu_ms in [1.0, 300.0] {
            assert_eq!(split(300.0, cpu_ms), "child");
            assert_eq!(split(700.0, cpu_ms), "main");
        }
    }

    #[test]
    fn idle_servers_come_after_the_work_next_to_them() {
        let server = |start, end| idle(span(2, Some(1), "server", start, end));
        let run = |server: ProcessSpan, end_ms: f64| {
            let e2e = idle(span(1, None, "e2e", 0.0, 4_300.0));
            let all = [
                ProcessSpan { exited: server.exited, ..e2e },
                server,
                span(3, Some(1), "compile", 60.0, 1_060.0),
                span(4, Some(1), "lint", 1_070.0, 4_200.0),
            ];
            let lines = [line(50.0, 50.0, "server started"), line(end_ms, end_ms - 50.0, "passed")];
            find_stalls(&lines, &all, 4_300.0, 2_000.0, 1).remove(0)
        };
        let want = [("lint", 1), ("compile", 1), ("server", 1)];
        assert_eq!(names(&run(server(40.0, 4_290.0), 4_210.0)), want);
        // Nothing was printed before the server was stopped.
        let stopped = ProcessSpan { exit_code: Some(1), ..server(40.0, 4_215.0) };
        assert_eq!(names(&run(stopped, 4_300.0)), want);
        // Everything was still running when the measurement was interrupted.
        let running = ProcessSpan { exited: false, exit_code: None, ..server(40.0, 4_300.0) };
        assert_eq!(names(&run(running, 4_300.0)), want);
        // It takes a part in the work here.
        let busy = sampled(server(40.0, 4_290.0), 1_000.0, &[]);
        assert_eq!(names(&run(busy, 4_210.0))[0].0, "server");
        // Nobody knows what this one did.
        let foreign = ProcessSpan { measured: false, ..server(40.0, 4_290.0) };
        assert_eq!(names(&run(foreign, 4_210.0))[0].0, "server");
    }

    #[test]
    fn a_server_with_a_short_child_is_still_idle() {
        let all = [
            idle(span(1, None, "e2e", 0.0, 4_300.0)),
            idle(span(2, Some(1), "server", 40.0, 4_290.0)),
            span(3, Some(2), "git", 70.0, 110.0),
            span(4, Some(1), "compile", 60.0, 1_060.0),
            span(5, Some(1), "lint", 1_070.0, 4_200.0),
        ];
        let lines = [line(50.0, 50.0, "server started"), line(4_210.0, 4_160.0, "passed")];
        let s = find_stalls(&lines, &all, 4_300.0, 2_000.0, 1).remove(0);
        assert_eq!(names(&s), [("lint", 1), ("compile", 1), ("server", 1)]);
        // But what it starts itself is no work next to it.
        let all = [
            idle(span(1, None, "main", 0.0, 1_000.0)),
            idle(span(2, Some(1), "poller", 0.0, 1_000.0)),
            idle(span(3, Some(2), "sh", 0.0, 5.0)),
            span(4, Some(3), "check", 0.0, 550.0),
            span(5, Some(1), "other", 560.0, 860.0),
        ];
        let lines = [line(900.0, 900.0, "x")];
        let s = find_stalls(&lines, &all, 1_000.0, 500.0, 1).remove(0);
        assert_eq!(names(&s), [("check", 1), ("poller", 1), ("other", 1)]);
    }

    #[test]
    fn an_idle_server_comes_after_the_parent_that_works() {
        // A test runner that does the tests in its own process.
        let run = |parent: ProcessSpan, server: ProcessSpan| {
            let npm = ProcessSpan {
                end_ms: server.end_ms,
                exit_code: server.exit_code,
                ..idle(span(2, Some(1), "npm", 90.0, 990.0))
            };
            let all = [parent, npm, server];
            let lines = [line(100.0, 100.0, "server started"), line(950.0, 850.0, "passed")];
            names(&find_stalls(&lines, &all, 1_000.0, 500.0, 1)[0])[0].0.to_string()
        };
        let tests =
            |cpu_ms, samples| sampled(span(1, None, "tests", 0.0, 1_000.0), cpu_ms, samples);
        let server = idle(span(3, Some(2), "server", 95.0, 990.0));
        for cpu_ms in [130.0, 280.0] {
            assert_eq!(run(tests(cpu_ms, &[]), server.clone()), "tests");
        }
        // The parent did all of its work before.
        assert_eq!(run(tests(280.0, &[(100.0, 270.0)]), server.clone()), "server");
        // It ended by itself, so it had something to do.
        let download = ProcessSpan { end_ms: 940.0, ..server.clone() };
        assert_eq!(run(tests(280.0, &[]), download.clone()), "server");
        let stopped = ProcessSpan { exit_code: Some(143), ..download };
        assert_eq!(run(tests(280.0, &[]), stopped), "tests");
    }

    #[test]
    fn an_idle_server_comes_after_a_short_step_if_the_parent_works() {
        let run = |samples| {
            let all = [
                sampled(span(1, None, "tests", 0.0, 1_000.0), 280.0, samples),
                idle(span(2, Some(1), "server", 95.0, 990.0)),
                span(3, Some(1), "step", 200.0, 580.0),
            ];
            let lines = [line(100.0, 100.0, "server started"), line(950.0, 850.0, "passed")];
            find_stalls(&lines, &all, 1_000.0, 500.0, 1).remove(0)
        };
        assert_eq!(names(&run(&[])), [("tests", 1), ("step", 1), ("server", 1)]);
        // The parent did all of its work before, and the step is not enough.
        assert_eq!(names(&run(&[(100.0, 270.0)])), [("server", 1), ("step", 1)]);
    }

    #[test]
    fn a_download_comes_before_the_loop_that_polls_for_it() {
        let run = |exit_code| {
            let mut all = vec![
                idle(span(1, None, "sh", 0.0, 5_000.0)),
                ProcessSpan { exit_code, ..idle(span(2, Some(1), "curl", 5.0, 4_950.0)) },
            ];
            all.extend((0..24).map(|i| {
                let start = 10.0 + 205.0 * i as f64;
                span(i + 3, Some(1), "sleep", start, start + 180.0)
            }));
            names(&silent_run(&all, 5_000.0))[0].0.to_string()
        };
        assert_eq!(run(Some(0)), "curl");
        // macOS does not tell the exit code.
        assert_eq!(run(None), "curl");
        // A server that was stopped looks like this.
        assert_eq!(run(Some(143)), "sleep");
    }

    #[test]
    fn a_client_waits_for_the_daemon_that_it_leaves_behind() {
        // The daemon works for 3 s, idles until 9 s and is still there at the end.
        let run = |launcher: bool, lines: &[TimedLine]| {
            let daemon_parent = if launcher { 3 } else { 2 };
            let daemon = ProcessSpan {
                exited: false,
                ..span(4, Some(daemon_parent), "daemon", 300.0, 9_000.0)
            };
            let all = [
                idle(span(1, None, "build", 0.0, 9_000.0)),
                idle(span(2, Some(1), "client", 10.0, 8_000.0)),
                idle(span(3, Some(2), "launcher", 290.0, 310.0)),
                sampled(daemon, 3_000.0, &[(3_300.0, 3_000.0)]),
            ];
            let s = find_stalls(lines, &all, 9_000.0, 1_000.0, 1).remove(0);
            names(&s)[0].0.to_string()
        };
        for launcher in [false, true] {
            let lines = [line(3_310.0, 3_310.0, "built"), line(8_500.0, 1.0, "bye")];
            assert_eq!(run(launcher, &lines), "daemon");
            // Afterwards it is the client that waits for something else.
            let lines = [line(3_310.0, 1.0, "built"), line(7_900.0, 4_590.0, "done")];
            assert_eq!(run(launcher, &lines), "client");
        }
    }

    #[test]
    fn an_idle_server_matters_if_the_work_next_to_it_does_not() {
        let step = |end_ms| {
            let all = [
                idle(span(1, None, "sh", 0.0, 1_000.0)),
                idle(span(2, Some(1), "server", 0.0, 1_000.0)),
                span(3, Some(1), "step", 10.0, end_ms),
            ];
            let line = [line(900.0, 900.0, "x")];
            names(&find_stalls(&line, &all, 1_000.0, 500.0, 1)[0])[0].0.to_string()
        };
        assert_eq!((step(300.0).as_str(), step(600.0).as_str()), ("server", "step"));
    }

    #[test]
    fn an_idle_process_that_finishes_last_was_needed() {
        // A download next to a compiler that is done much earlier.
        let all = [
            idle(span(1, None, "make", 0.0, 1_000.0)),
            idle(span(2, Some(1), "curl", 5.0, 990.0)),
            span(3, Some(1), "cc", 10.0, 700.0),
        ];
        assert_eq!(names(&silent_run(&all, 1_000.0)), [("curl", 1), ("cc", 1)]);
        // It failed at last.
        let mut failed = all.clone();
        failed[1].exit_code = Some(22);
        assert_eq!(names(&silent_run(&failed, 1_000.0)), [("curl", 1), ("cc", 1)]);
        // Here the compiler ended the wait, while the download went on.
        let lines = [line(705.0, 705.0, "compiled")];
        let s = find_stalls(&lines, &all, 1_000.0, 500.0, 1).remove(0);
        assert_eq!(names(&s), [("cc", 1), ("curl", 1)]);
    }

    #[test]
    fn only_work_during_the_wait_counts() {
        // The parent works for 500 ms and then waits for its child.
        let all = [
            sampled(span(1, None, "main", 0.0, 1_000.0), 500.0, &[(500.0, 500.0)]),
            sampled(span(2, Some(1), "child", 0.0, 1_000.0), 300.0, &[]),
        ];
        let lines = [line(500.0, 500.0, "computed"), line(1_000.0, 500.0, "done")];
        let mut stalls = find_stalls(&lines, &all, 1_000.0, 500.0, 5);
        stalls.sort_by(|a, b| a.start_ms.total_cmp(&b.start_ms));
        assert_eq!(names(&stalls[0]), [("main", 1), ("child", 1)]);
        assert_eq!(names(&stalls[1]), [("child", 1)]);
    }

    #[test]
    fn a_loop_of_short_children_is_named() {
        let run = |busy: f64| {
            let mut all = vec![idle(span(1, None, "sh", 0.0, 1_000.0))];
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
        assert_eq!(names(&run(8.0)), [("sh", 1), ("sleep", 50)]);
    }

    #[test]
    fn similar_overlaps_are_ordered_by_cpu() {
        let all = vec![
            idle(span(1, None, "sh", 0.0, 1_000.0)),
            sampled(span(2, Some(1), "watcher", 0.0, 1_000.0), 200.0, &[]),
            span(3, Some(1), "worker", 0.0, 970.0),
            span(4, Some(1), "short", 0.0, 500.0),
        ];
        let s = silent_run(&all, 1_000.0);
        assert_eq!(names(&s), [("worker", 1), ("watcher", 1), ("short", 1)]);
    }

    #[test]
    fn contributors_are_limited_and_notable() {
        let mut all = vec![idle(span(1, None, "sh", 0.0, 1_000.0))];
        all.extend((0..8).map(|i| span(i + 2, Some(1), &format!("t{i}"), 0.0, 1_000.0)));
        all.push(span(20, Some(1), "blip", 0.0, 2.0));
        let s = silent_run(&all, 1_000.0);
        assert_eq!((s.active_processes.len(), s.more_groups), (4, 4));

        let all = [
            idle(span(1, None, "sh", 0.0, 1_000.0)),
            span(2, Some(1), "node", 0.0, 990.0),
            span(3, Some(1), "blip", 0.0, 2.0),
        ];
        let s = silent_run(&all, 1_000.0);
        assert_eq!((names(&s), s.more_groups), (vec![("node", 1)], 0));
    }

    #[test]
    fn steps_that_are_left_out_are_counted() {
        // Each one is negligible from 21 on, but together they are all there is.
        for n in [3, 12, 40] {
            let step_ms = 1_000.0 / f64::from(n);
            let mut all = vec![idle(span(1, None, "sh", 0.0, 1_000.0))];
            all.extend((0..n).map(|i| {
                let (id, start_ms) = (i as u64 + 2, f64::from(i) * step_ms);
                // The first one is longer than the others.
                let start_ms = if i == 1 { start_ms + step_ms / 4.0 } else { start_ms };
                let end_ms = (f64::from(i + 1) + if i == 0 { 0.25 } else { 0.0 }) * step_ms;
                span(id, Some(1), &format!("step{i}"), start_ms, end_ms)
            }));
            let s = silent_run(&all, 1_000.0);
            assert_eq!(s.active_processes.len() + s.more_groups as usize, n as usize);
            assert_eq!(s.active_processes[0].name, "step0");
        }
    }

    #[test]
    fn many_short_steps_next_to_a_long_one_are_counted() {
        let run = |steps: u64| {
            let mut all = vec![
                idle(span(1, None, "sh", 0.0, 1_000.0)),
                span(2, Some(1), "cc", 0.0, 1_000.0 - 20.0 * steps as f64),
            ];
            all.extend((0..steps).map(|i| {
                let end_ms = 1_000.0 - 20.0 * i as f64;
                span(i + 3, Some(1), &format!("step{i}"), end_ms - 20.0, end_ms)
            }));
            let s = silent_run(&all, 1_000.0);
            (s.active_processes[0].name.clone(), s.active_processes.len(), s.more_groups)
        };
        assert_eq!(run(20), ("cc".to_string(), 4, 17));
        // Two of them are not worth a mention.
        assert_eq!(run(2), ("cc".to_string(), 1, 0));
    }

    #[test]
    fn unknown_cpu_time_is_no_verdict() {
        let foreign = |id, name: &str| ProcessSpan {
            measured: false,
            cpu_user_ms: 0.0,
            cpu_kernel_ms: 0.0,
            ..span(id, Some(1), name, 0.0, 1_000.0)
        };
        let root = idle(span(1, None, "sh", 0.0, 1_000.0));
        let s = silent_run(&[root.clone(), foreign(2, "sudo")], 1_000.0);
        assert!(!s.active_processes[0].measured);
        assert_eq!(stall_hint(&s), StallHint::Unknown);
        // What is known can be enough.
        let busy = span(3, Some(1), "cc", 0.0, 1_000.0);
        let s = silent_run(&[root.clone(), foreign(2, "sudo"), busy], 1_000.0);
        assert_eq!(stall_hint(&s), StallHint::CpuBound);
        // It is never among those that are only counted.
        let mut all = vec![root, foreign(2, "sudo")];
        all.extend(
            (3..9).map(|i| sampled(span(i, Some(1), &format!("t{i}"), 0.0, 1_000.0), 20.0, &[])),
        );
        let s = silent_run(&all, 1_000.0);
        assert_eq!((s.active_processes.len(), s.more_groups), (4, 3));
        assert_eq!((stall_hint(&s), names(&s)[3]), (StallHint::Unknown, ("sudo", 1)));
        let lanes = waterfall(&trace_of(all, 1_000.0), true, 0).lanes;
        assert_eq!(lanes.iter().filter(|l| !l.measured).count(), 1);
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
        // The parent works for most of its life, but sleeps during the last 300 ms.
        let waiting_for = |parent_cpu: f64, service_cpu: f64| {
            let all = [
                sampled(span(1, None, "node", 0.0, 1_000.0), parent_cpu, &[(700.0, parent_cpu)]),
                sampled(span(2, Some(1), "esbuild", 50.0, 1_000.0), service_cpu, &[]),
            ];
            let s = find_stalls(&[line(700.0, 1.0, "x")], &all, 1_000.0, 300.0, 1).remove(0);
            s.active_processes.iter().any(|p| p.name == "node")
        };
        assert!(waiting_for(700.0, 25.0) && waiting_for(700.0, 69.0));
        // This child does more than a service would.
        assert!(!waiting_for(700.0, 71.0));
        // An idle parent does wait for its idle child.
        assert!(!waiting_for(30.0, 1.0));
    }

    #[test]
    fn cpu_of_a_wait_follows_the_samples() {
        // Four seconds of work, then a sleep.
        let p = sampled(
            span(1, None, "x", 100.0, 9_000.0),
            4_000.0,
            &[(4_100.0, 3_990.0), (8_000.0, 3_995.0)],
        );
        let lines = [line(4_100.0, 4_100.0, "computed"), line(8_000.0, 3_900.0, "slept")];
        let stalls = find_stalls(&lines, &[p], 9_000.0, 3_000.0, 5);
        let cpu: Vec<f64> = stalls.iter().map(|s| s.cpu_ms).collect();
        assert!(close(cpu[0], 3_990.0) && close(cpu[1], 5.0), "{cpu:?}");
        assert_eq!(stall_hint(&stalls[0]), StallHint::CpuBound);
        assert_eq!(stall_hint(&stalls[1]), StallHint::Waiting);
        for s in &stalls {
            assert!(close(s.active_processes[0].cpu_ms, s.cpu_ms));
        }
    }

    #[test]
    fn without_samples_cpu_time_grows_evenly() {
        let p = sampled(span(1, None, "x", 0.0, 1_000.0), 500.0, &[]);
        let s = find_stalls(&[line(200.0, 200.0, "a")], &[p], 1_000.0, 500.0, 1).remove(0);
        assert!(close(s.cpu_ms, 400.0) && close(s.active_processes[0].cpu_ms, 400.0));
    }

    #[test]
    fn a_process_without_duration_counts_once() {
        let all = [sampled(span(1, None, "x", 500.0, 500.0), 15.0, &[])];
        let stalls = find_stalls(&[line(500.0, 500.0, "a")], &all, 1_000.0, 500.0, 5);
        assert_eq!(stalls.len(), 2);
        assert!(close(stalls.iter().map(|s| s.cpu_ms).sum(), 15.0));
    }

    #[test]
    fn curves_ascend_whatever_the_samples_are() {
        let odd = [
            (5.0, 1.0),
            (20.0, 30.0),
            (20.0, 40.0),
            (f64::NAN, 50.0),
            (30.0, f64::NAN),
            (30.0, 20.0),
            (40.0, 1e9),
            (100.1, 70.0),
        ];
        let all = [sampled(span(1, None, "x", 10.0, 100.0), 60.0, &odd)];
        let curve = Tree::new(&all, 100.0).cpu.remove(0);
        assert_eq!(curve, [(10.0, 0.0), (20.0, 30.0), (40.0, 60.0), (100.0, 60.0)]);
        let at = [0.0, 10.0, 15.0, 20.0, 30.0, 99.0, 200.0].map(|ms| value_at(&curve, ms));
        assert_eq!(at, [0.0, 0.0, 15.0, 30.0, 45.0, 60.0, 60.0]);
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
                    let work = load(l, t.wall_ms, t.cpus, 37);
                    assert!(work.iter().flatten().all(|v| (0.0..=1.0).contains(v)), "seed {seed}");
                    let ran = work.iter().map(Option::is_some);
                    assert!(ran.eq(d.iter().map(|v| *v > 0.0)), "seed {seed}");
                    let cpu: f64 = l.cpu_pieces.iter().map(|p| p.cpu_ms).sum();
                    assert!((cpu - l.cpu_ms).abs() <= 1e-6 * l.cpu_ms, "seed {seed}");
                }
            }

            let stalls = find_stalls(&t.lines, &t.processes, t.wall_ms, 5.0, 10);
            assert!(stalls.len() <= 10);
            assert!(stalls.windows(2).all(|s| s[0].duration_ms >= s[1].duration_ms));
            for s in &stalls {
                assert!(0.0 <= s.start_ms && s.end_ms <= t.wall_ms, "seed {seed}");
                assert!(close(s.duration_ms, s.end_ms - s.start_ms) && s.cpu_ms >= 0.0);
                let lines = [&s.previous_line, &s.next_line];
                assert!(lines.into_iter().flatten().all(|l| !l.trim().is_empty()));
                let running =
                    t.processes.iter().any(|p| p.start_ms.max(s.start_ms) < p.end_ms.min(s.end_ms));
                assert!(!running || !s.active_processes.is_empty(), "seed {seed}");
                assert!(s.active_processes.len() <= 4);
                assert!(s.more_groups == 0 || s.active_processes.len() == 4, "seed {seed}");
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
        assert!(w.lanes.iter().all(|l| load(l, 50_500.0, 8, 300).len() == 300));
    }
}

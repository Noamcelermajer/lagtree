//! Turns a trace into what the reports show: waterfall lanes, stalls, totals.

use crate::model::{ProcessSpan, StallEvent, TimedLine, Trace};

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
pub fn waterfall(_trace: &Trace, _collapse: bool, _max_lanes: usize) -> Waterfall {
    Waterfall::default()
}

/// How busy a lane was in each of `buckets` equal slices of the run, as the average
/// number of running processes divided by the lane's highest average. `0.0` means idle.
pub fn density(_lane: &Lane, _wall_ms: f64, buckets: usize) -> Vec<f32> {
    vec![0.0; buckets]
}

/// The longest waits between output lines, longest first, with their likely causes.
pub fn find_stalls(
    _lines: &[TimedLine],
    _processes: &[ProcessSpan],
    _wall_ms: f64,
    _min_ms: f64,
    _max: usize,
) -> Vec<StallEvent> {
    Vec::new()
}

pub fn stall_hint(_stall: &StallEvent) -> StallHint {
    StallHint::Mixed
}

pub fn totals(processes: &[ProcessSpan]) -> Totals {
    processes.iter().fold(Totals::default(), |t, p| Totals {
        cpu_ms: t.cpu_ms + p.cpu_total_ms(),
        peak_rss_bytes: t.peak_rss_bytes.max(p.peak_rss_bytes),
        io_bytes: t.io_bytes.saturating_add(p.io_bytes),
    })
}

//! Comparison of two traces.

use crate::model::Trace;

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
        String::new()
    }
}

pub fn diff(before: &Trace, after: &Trace) -> TraceDiff {
    let side = |t: &Trace| Side {
        id: t.id.clone(),
        started_at_utc: t.started_at_utc.clone(),
        command: t.command_line(),
        exit_code: t.exit_code,
        runs: t.multi_run.as_ref().map_or(1, |m| m.runs),
    };
    TraceDiff {
        before: side(before),
        after: side(after),
        same_command: before.command == after.command,
        wall_ms: Delta::new(before.typical_wall_ms(), after.typical_wall_ms()),
        confidence: Confidence::SingleRun,
        cpu_ms: Delta::new(before.total_cpu_ms, after.total_cpu_ms),
        peak_rss_bytes: Delta::new(before.peak_rss_bytes as f64, after.peak_rss_bytes as f64),
        io_bytes: Delta::new(before.total_io_bytes as f64, after.total_io_bytes as f64),
        processes: (before.processes.len(), after.processes.len()),
        groups: Vec::new(),
        stalls: Vec::new(),
    }
}

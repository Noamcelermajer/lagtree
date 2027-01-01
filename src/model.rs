//! Data model. [`Trace`] is what gets saved, exported as JSON and read back.

use serde::{Deserialize, Serialize};

pub const TRACE_SCHEMA_VERSION: u32 = 1;

/// How the process tree was observed. Shown to the user so that nobody mistakes a
/// sampled tree for a complete one.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum CaptureMethod {
    #[serde(rename = "win32-job-iocp")]
    Win32JobIocp,
    #[serde(rename = "linux-procfs-poll")]
    LinuxProcfsPoll,
    #[serde(rename = "macos-libproc-poll")]
    MacosLibprocPoll,
}

impl CaptureMethod {
    pub fn label(self) -> &'static str {
        match self {
            CaptureMethod::Win32JobIocp => "win32-job-iocp (exact)",
            CaptureMethod::LinuxProcfsPoll => "linux-procfs-poll (5ms)",
            CaptureMethod::MacosLibprocPoll => "macos-libproc-poll (5ms)",
        }
    }

    /// Every process is reported by the kernel, none can slip through between polls.
    pub fn is_exact(self) -> bool {
        matches!(self, CaptureMethod::Win32JobIocp)
    }

    /// What `io_bytes` counts on this platform.
    pub fn io_label(self) -> &'static str {
        match self {
            // Everything that went through read/write calls: files, pipes, cache hits.
            CaptureMethod::Win32JobIocp | CaptureMethod::LinuxProcfsPoll => "logical I/O",
            CaptureMethod::MacosLibprocPoll => "disk I/O",
        }
    }
}

/// One process of the tree.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProcessSpan {
    /// Unique within the trace, unlike `pid`. Ids ascend in order of discovery.
    pub id: u64,
    pub pid: u32,
    pub ppid: u32,
    /// `id` of the parent, if the parent is part of the trace.
    pub parent_id: Option<u64>,
    /// File name of the executable, e.g. `rustc.exe`.
    pub name: String,
    pub exe_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_line: Option<String>,
    pub start_ms: f64,
    pub end_ms: f64,
    pub cpu_user_ms: f64,
    pub cpu_kernel_ms: f64,
    /// How the CPU time grew during the run: `[ms since the run started, CPU ms used by
    /// this process until then]`. Between the points, and from the start of the process
    /// to the first one, it grew evenly. Empty if that describes the whole process.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cpu_samples: Vec<(f64, f64)>,
    pub peak_rss_bytes: u64,
    /// Bytes read plus written, see [`CaptureMethod::io_label`].
    pub io_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// False if the process was still running when the measurement ended.
    pub exited: bool,
}

impl ProcessSpan {
    #[cfg(test)]
    pub fn duration_ms(&self) -> f64 {
        (self.end_ms - self.start_ms).max(0.0)
    }

    pub fn cpu_total_ms(&self) -> f64 {
        (self.cpu_user_ms + self.cpu_kernel_ms).max(0.0)
    }
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

fn is_zero_u64(n: &u64) -> bool {
    *n == 0
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum StreamKind {
    Stdout,
    Stderr,
    Pty,
}

/// A completed line of output.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TimedLine {
    /// When the line got its final content, in ms since the run started.
    pub ts_ms: f64,
    /// Time since the previous line (or since the start for the first one).
    pub delta_ms: f64,
    pub stream: StreamKind,
    /// Plain text without escape sequences, cut after 200 characters.
    pub text: String,
    /// How often the line was redrawn in place (progress bars, spinners).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub redraws: u32,
}

/// A window in which no new line appeared, and what was running meanwhile.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StallEvent {
    pub start_ms: f64,
    pub end_ms: f64,
    pub duration_ms: f64,
    /// Last non-empty line before the silence, or `(start)`.
    pub after_line: String,
    /// First non-empty line that ended it, or `(exit)`.
    pub before_line: String,
    /// In-place redraws during the window: a spinner or progress bar was active.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub redraws: u32,
    /// CPU time the whole tree used during the window, from the samples in
    /// [`ProcessSpan::cpu_samples`].
    pub cpu_ms: f64,
    /// The processes the command was waiting for, most relevant first. Parents that
    /// merely waited for a listed child are left out.
    pub active_processes: Vec<StallContributor>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StallContributor {
    /// Group name as in the waterfall, e.g. `rustc`.
    pub name: String,
    /// The member with the longest overlap, e.g. `syn` for `rustc --crate-name syn`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub count: usize,
    /// Time of the window covered by at least one process of the group.
    pub overlap_ms: f64,
    /// CPU time of the group during the window.
    pub cpu_ms: f64,
}

/// Wall times of repeated runs (`--runs N`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MultiRunStats {
    pub runs: usize,
    pub warmup: usize,
    /// In execution order, without warmup runs.
    pub wall_ms_samples: Vec<f64>,
    pub median_ms: f64,
    pub min_ms: f64,
    pub max_ms: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Trace {
    pub schema_version: u32,
    pub tool_version: String,
    /// Sortable and filename-safe, e.g. `20270101-142530-3f9a`.
    pub id: String,
    pub os: String,
    pub arch: String,
    /// Logical CPUs of the machine.
    pub cpus: u32,
    pub capture_method: CaptureMethod,
    pub io_mode: IoMode,
    pub command: Vec<String>,
    pub cwd: String,
    /// RFC 3339 in UTC, e.g. `2027-01-01T14:25:30Z`.
    pub started_at_utc: String,
    /// From the start of the command until it exited. With several runs this trace is
    /// the one closest to the median.
    pub wall_ms: f64,
    pub exit_code: i32,
    pub interrupted: bool,
    pub total_cpu_ms: f64,
    /// Largest peak of any single process, not a sum.
    pub peak_rss_bytes: u64,
    pub total_io_bytes: u64,
    pub processes: Vec<ProcessSpan>,
    pub lines: Vec<TimedLine>,
    /// Lines left out of `lines` because there were too many.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub dropped_lines: u64,
    /// Waits shorter than this are not in `stalls`.
    pub stall_threshold_ms: f64,
    pub stalls: Vec<StallEvent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multi_run: Option<MultiRunStats>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

impl Trace {
    /// The command as a single line for display.
    pub fn command_line(&self) -> String {
        self.command
            .iter()
            .map(|a| {
                if a.is_empty() || a.contains(char::is_whitespace) {
                    format!("\"{}\"", a.replace('"', "\\\""))
                } else {
                    a.clone()
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Median of repeated runs if there are any, otherwise the wall time.
    pub fn typical_wall_ms(&self) -> f64 {
        self.multi_run.as_ref().map_or(self.wall_ms, |m| m.median_ms)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum IoMode {
    Pipe,
    Pty,
}

/// Everything a platform backend needs to run a command once.
#[derive(Debug, Clone)]
pub struct RunOptions {
    pub command: Vec<String>,
    pub mode: IoMode,
    pub gutter: bool,
    pub color: bool,
    pub ascii: bool,
    /// Record the output without showing it.
    pub summary_only: bool,
    pub amber_ms: f64,
    pub red_ms: f64,
    pub term_cols: u16,
    pub term_rows: u16,
    pub max_recorded_lines: usize,
    /// Send the child's live output to stderr because stdout carries an export.
    pub output_to_stderr: bool,
    /// The child gets no input (used for repeated runs).
    pub null_stdin: bool,
}

/// What a platform backend measured.
#[derive(Debug)]
pub struct RawRunOutcome {
    pub capture_method: CaptureMethod,
    /// The I/O mode that was really used (a PTY may be unavailable).
    pub io_mode: IoMode,
    pub wall_ms: f64,
    pub exit_code: i32,
    pub interrupted: bool,
    pub processes: Vec<ProcessSpan>,
    pub lines: Vec<TimedLine>,
    pub dropped_lines: u64,
    /// CPU time of the whole tree if the OS accounts for it, including processes that
    /// were too short-lived to be captured individually.
    pub total_cpu_ms: Option<f64>,
    pub warnings: Vec<String>,
}

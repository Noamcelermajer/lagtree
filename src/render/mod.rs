//! Reports in different output formats. All functions are pure: trace in, text out.

pub mod format;
pub mod markdown;
pub mod svg;
pub mod terminal;

/// Settings shared by all report formats.
#[derive(Debug, Clone)]
pub struct ReportOptions {
    /// ANSI colours (terminal format only).
    pub color: bool,
    /// Only 7-bit characters (terminal format only).
    pub ascii: bool,
    /// Available columns (terminal format only).
    pub width: usize,
    /// Fold similar sibling processes into one lane.
    pub collapse: bool,
    /// Waterfall lanes to show, 0 for all.
    pub max_lanes: usize,
    /// Stalls to show.
    pub max_stalls: usize,
}

impl Default for ReportOptions {
    fn default() -> Self {
        Self {
            color: false,
            ascii: false,
            width: 100,
            collapse: true,
            max_lanes: 12,
            max_stalls: 5,
        }
    }
}

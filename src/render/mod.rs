//! Reports in different output formats. All functions are pure: trace in, text out.

pub mod format;
pub mod markdown;
mod paths;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::diff;
    use crate::testdata::{build_trace, faster_build_trace};

    /// From two traces to all formats, with nothing replaced by a stand-in.
    #[test]
    fn a_faster_build_in_every_format() {
        let (before, after) = (build_trace(), faster_build_trace());
        let opts = ReportOptions::default();
        for report in [terminal::report, markdown::report, svg::report] {
            let text = report(&after, &opts);
            assert!(text.contains("rustc") && text.contains("7.60s"), "{text}");
        }
        let comparison = diff(&before, &after);
        for report in [terminal::diff_report, markdown::diff_report, svg::diff_report] {
            let text = report(&comparison, &opts);
            assert!(text.contains("rustc") && text.contains("faster"), "{text}");
            assert!(text.contains("12.0s") && text.contains("7.60s"), "{text}");
        }
    }
}

//! Self-contained SVG cards.
//!
//! The cards are meant to be embedded as images, e.g. in a pull request. Viewers then
//! block scripts and external files, so there are none, and all styling is done with
//! plain attributes. The cards bring their own dark background and read well on light
//! and dark pages.

mod canvas;
mod diff;
mod parts;
mod paths;
mod report;

use super::ReportOptions;
use crate::analyze;
use crate::diff::TraceDiff;
use crate::model::Trace;

/// The waterfall of one run, its key figures and the longest waits for output.
pub fn report(trace: &Trace, opts: &ReportOptions) -> String {
    let fall = analyze::waterfall(trace, opts.collapse, opts.max_lanes);
    report::render(trace, &fall, opts)
}

/// Two runs side by side.
pub fn diff_report(diff: &TraceDiff, opts: &ReportOptions) -> String {
    diff::render(diff, opts)
}

#[cfg(test)]
mod tests;

//! Reports for GitHub comments and job summaries.

use super::ReportOptions;
use crate::diff::TraceDiff;
use crate::model::Trace;

pub fn report(_trace: &Trace, _opts: &ReportOptions) -> String {
    String::new()
}

pub fn diff_report(_diff: &TraceDiff, _opts: &ReportOptions) -> String {
    String::new()
}

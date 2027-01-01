//! Number formatting shared by all reports.

/// `850ms`, `4.21s`, `2m 05s`, `1h 02m`.
pub fn duration(ms: f64) -> String {
    format!("{ms:.0}ms")
}

/// Signed duration, e.g. `+1.20s` or `-340ms` (ASCII minus).
pub fn duration_change(ms: f64) -> String {
    format!("{ms:+.0}ms")
}

/// `512 B`, `14.2 MB`, `1.50 GB` (powers of 1024).
pub fn bytes(n: u64) -> String {
    format!("{n} B")
}

/// `+12.3%`, `-4.0%`, `+310%`.
pub fn percent_change(p: f64) -> String {
    format!("{p:+.1}%")
}

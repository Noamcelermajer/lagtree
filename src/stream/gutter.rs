//! The timing gutter shown in front of every line.

/// Columns taken by the gutter, e.g. `" +1.42s │ "`.
pub const GUTTER_WIDTH: u16 = 10;

#[derive(Debug, Clone, Copy)]
pub(crate) struct GutterStyle {
    pub color: bool,
    pub ascii: bool,
    pub amber_ms: f64,
    pub red_ms: f64,
}

/// Format a delta in at most 7 columns: `+0.02s`, `+12.4s`, `+2m05s`, `+1h02m`.
pub(crate) fn format_delta(ms: f64) -> String {
    let ms = if ms.is_finite() { ms.max(0.0) } else { 0.0 };
    // Compare rounded values so 9.996s does not become "+10.00s".
    if ms < 9_995.0 {
        format!("+{:.2}s", ms / 1000.0)
    } else if ms < 59_950.0 {
        format!("+{:.1}s", ms / 1000.0)
    } else {
        let secs = (ms / 1000.0).round() as u64;
        if secs < 3600 {
            format!("+{}m{:02}s", secs / 60, secs % 60)
        } else {
            format!("+{}h{:02}m", secs / 3600, (secs % 3600) / 60)
        }
    }
}

impl GutterStyle {
    fn separator(&self) -> char {
        if self.ascii {
            '|'
        } else {
            '│'
        }
    }

    /// Gutter for the first row of a line.
    pub fn first(&self, delta_ms: f64) -> String {
        let label = format!("{:>7}", format_delta(delta_ms));
        let sep = self.separator();
        if !self.color {
            return format!("{label} {sep} ");
        }
        let code = if delta_ms >= self.red_ms {
            "\x1b[1;31m"
        } else if delta_ms >= self.amber_ms {
            "\x1b[33m"
        } else {
            "\x1b[2m"
        };
        format!("{code}{label}\x1b[0m \x1b[2m{sep}\x1b[0m ")
    }

    /// Gutter for the continuation rows of a line that wrapped.
    pub fn continuation(&self) -> String {
        let sep = self.separator();
        if self.color {
            format!("        \x1b[2m{sep}\x1b[0m ")
        } else {
            format!("        {sep} ")
        }
    }

    pub fn dim(&self, text: &str) -> String {
        if self.color {
            format!("\x1b[2m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_width::UnicodeWidthStr;

    #[test]
    fn delta_formats_fit_the_gutter() {
        for (ms, want) in [
            (0.0, "+0.00s"),
            (20.0, "+0.02s"),
            (9_994.0, "+9.99s"),
            (9_996.0, "+10.0s"),
            (59_949.0, "+59.9s"),
            (59_960.0, "+1m00s"),
            (125_000.0, "+2m05s"),
            (3_599_600.0, "+1h00m"),
            (3_720_000.0, "+1h02m"),
            (f64::NAN, "+0.00s"),
            (-5.0, "+0.00s"),
        ] {
            assert_eq!(format_delta(ms), want);
            assert!(want.len() <= 7);
        }
    }

    #[test]
    fn gutter_width_is_constant() {
        let plain = GutterStyle { color: false, ascii: false, amber_ms: 500.0, red_ms: 2000.0 };
        for ms in [0.0, 700.0, 12_000.0, 700_000.0, 4_000_000.0] {
            assert_eq!(plain.first(ms).width(), GUTTER_WIDTH as usize);
        }
        assert_eq!(plain.continuation().width(), GUTTER_WIDTH as usize);
        let ascii = GutterStyle { ascii: true, ..plain };
        assert!(ascii.first(1.0).is_ascii());
    }

    #[test]
    fn heat_levels() {
        let s = GutterStyle { color: true, ascii: false, amber_ms: 500.0, red_ms: 2000.0 };
        assert!(s.first(10.0).starts_with("\x1b[2m"));
        assert!(s.first(500.0).starts_with("\x1b[33m"));
        assert!(s.first(2000.0).starts_with("\x1b[1;31m"));
    }
}

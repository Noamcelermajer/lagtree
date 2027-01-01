//! Number and text formatting shared by all reports.

use crate::stream::strip_ansi;

/// Shown instead of a number that is not finite.
const UNKNOWN: &str = "?";

/// Longer texts are cut before layout. No report shows more than one line of them.
pub(super) const MAX_TEXT_CHARS: usize = 4096;

/// `850ms`, `4.21s`, `2m 05s`, `1h 02m`.
pub fn duration(ms: f64) -> String {
    if !ms.is_finite() {
        return UNKNOWN.into();
    }
    let ms = ms.max(0.0);
    // The limits are where the rounded text would reach the next unit or digit, so that
    // 999.6 becomes "1.00s" rather than "1000ms".
    if ms < 999.5 {
        format!("{ms:.0}ms")
    } else if ms < 9_995.0 {
        format!("{:.2}s", ms / 1000.0)
    } else if ms < 59_950.0 {
        format!("{:.1}s", ms / 1000.0)
    } else if ms < 3_599_500.0 {
        let secs = (ms / 1000.0).round() as u64;
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        let mins = (ms / 60_000.0).round() as u64;
        format!("{}h {:02}m", mins / 60, mins % 60)
    }
}

/// Signed duration, e.g. `+1.20s` or `-340ms` (ASCII minus).
pub fn duration_change(ms: f64) -> String {
    if !ms.is_finite() {
        return UNKNOWN.into();
    }
    let size = duration(ms.abs());
    let sign = if ms < 0.0 && size != "0ms" { '-' } else { '+' };
    format!("{sign}{size}")
}

/// `512 B`, `14.2 MB`, `1.50 GB` (powers of 1024).
pub fn bytes(n: u64) -> String {
    const UNITS: [&str; 6] = ["KB", "MB", "GB", "TB", "PB", "EB"];
    if n < 1024 {
        return format!("{n} B");
    }
    let mut value = n as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1023.5 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    let digits = match value {
        v if v < 9.995 => 2,
        v if v < 99.95 => 1,
        _ => 0,
    };
    format!("{value:.digits$} {}", UNITS[unit])
}

/// `+12.3%`, `-4.0%`, `+310%`.
pub fn percent_change(p: f64) -> String {
    if !p.is_finite() {
        return UNKNOWN.into();
    }
    let size = p.abs();
    let sign = if p < 0.0 && size >= 0.05 { '-' } else { '+' };
    if size < 99.95 {
        format!("{sign}{size:.1}%")
    } else {
        format!("{sign}{size:.0}%")
    }
}

/// Make text that came from the traced command safe to show on one line.
///
/// Escape sequences, control characters and invisible characters that reorder or hide
/// text are removed, line breaks and runs of white space become single spaces.
pub fn clean_text(text: &str) -> String {
    let visible: String = text
        .chars()
        .filter(|&c| !is_invisible(c))
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .collect();
    let plain = strip_ansi(&visible, MAX_TEXT_CHARS);
    plain.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Format characters without a glyph of their own. Besides the bidi controls this covers
/// joiners and variation selectors, which make the width of a text depend on the terminal.
fn is_invisible(c: char) -> bool {
    matches!(c,
        '\u{00AD}' | '\u{034F}' | '\u{061C}' | '\u{180B}'..='\u{180F}'
        | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{206F}'
        | '\u{FE00}'..='\u{FE0F}' | '\u{FEFF}' | '\u{FFF9}'..='\u{FFFB}'
        | '\u{E0000}'..='\u{E0FFF}')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        for (ms, want) in [
            (0.0, "0ms"),
            (-3.0, "0ms"),
            (0.4, "0ms"),
            (4.2, "4ms"),
            (850.0, "850ms"),
            (999.4, "999ms"),
            (999.6, "1.00s"),
            (1_000.0, "1.00s"),
            (4_210.0, "4.21s"),
            (9_994.0, "9.99s"),
            (9_996.0, "10.0s"),
            (12_400.0, "12.4s"),
            (59_940.0, "59.9s"),
            (59_960.0, "1m 00s"),
            (125_000.0, "2m 05s"),
            (3_599_400.0, "59m 59s"),
            (3_599_600.0, "1h 00m"),
            (3_720_000.0, "1h 02m"),
            (360_000_000.0, "100h 00m"),
            (f64::NAN, "?"),
            (f64::INFINITY, "?"),
        ] {
            assert_eq!(duration(ms), want, "{ms}");
        }
    }

    #[test]
    fn duration_changes() {
        for (ms, want) in [
            (1_200.0, "+1.20s"),
            (-340.0, "-340ms"),
            (0.0, "+0ms"),
            (-0.0, "+0ms"),
            (-0.3, "+0ms"),
            (-125_000.0, "-2m 05s"),
            (f64::NEG_INFINITY, "?"),
            (f64::NAN, "?"),
        ] {
            assert_eq!(duration_change(ms), want, "{ms}");
        }
    }

    #[test]
    fn byte_sizes() {
        const KB: u64 = 1024;
        for (n, want) in [
            (0, "0 B"),
            (512, "512 B"),
            (1023, "1023 B"),
            (KB, "1.00 KB"),
            (10 * KB - 1, "10.0 KB"),
            (14_889_779, "14.2 MB"),
            (812 * KB * KB, "812 MB"),
            (KB * KB - 1, "1.00 MB"),
            (1536 * KB * KB, "1.50 GB"),
            (u64::MAX, "16.0 EB"),
        ] {
            assert_eq!(bytes(n), want, "{n}");
        }
    }

    #[test]
    fn percent_changes() {
        for (p, want) in [
            (12.34, "+12.3%"),
            (-4.0, "-4.0%"),
            (310.2, "+310%"),
            (99.96, "+100%"),
            (-100.0, "-100%"),
            (0.0, "+0.0%"),
            (-0.04, "+0.0%"),
            (-0.06, "-0.1%"),
            (f64::NAN, "?"),
            (f64::INFINITY, "?"),
        ] {
            assert_eq!(percent_change(p), want, "{p}");
        }
    }

    #[test]
    fn clean_text_removes_everything_that_is_not_plain_text() {
        for (raw, want) in [
            ("  Compiling   app\t1 ", "Compiling app 1"),
            ("\x1b[31mred\x1b[0m\r\nnext", "red next"),
            ("a\u{85}b\u{2028}c\u{2029}d", "a b c d"),
            ("x\u{9b}31my\u{7f}\u{0}", "x31my"),
            ("safe\u{202e}txt.exe\u{2066}!\u{2069}", "safetxt.exe!"),
            ("👩\u{200d}🔧 ❤\u{fe0f}", "👩🔧 ❤"),
            ("שלום 日本", "שלום 日本"),
            ("", ""),
        ] {
            assert_eq!(clean_text(raw), want, "{raw:?}");
        }
    }

    #[test]
    fn clean_text_is_bounded() {
        assert!(clean_text(&"x".repeat(100_000)).chars().count() <= MAX_TEXT_CHARS + 1);
    }
}

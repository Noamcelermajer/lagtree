//! Small helpers for text that contains terminal escape sequences.

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Remove escape sequences and control characters, and cut the result after
/// `max_chars` characters (marked with `…`). Tabs become single spaces.
pub fn strip_ansi(input: &str, max_chars: usize) -> String {
    let mut out = strip_escapes(input, max_chars);
    out.truncate(out.trim_end().len());
    out
}

/// Like [`strip_ansi`], but blanks at the end are kept if nothing was cut.
pub(crate) fn strip_escapes(input: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(input.len().min(max_chars + 4));
    let mut chars = input.chars().peekable();
    let mut count = 0usize;

    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                // OSC, DCS, SOS, PM, APC: string terminated by BEL or ST.
                Some(']' | 'P' | 'X' | '^' | '_') => {
                    chars.next();
                    let mut prev_esc = false;
                    for c in chars.by_ref() {
                        if c == '\x07' || (prev_esc && c == '\\') {
                            break;
                        }
                        prev_esc = c == '\x1b';
                    }
                }
                // Escape with intermediate bytes, e.g. `ESC ( B`.
                Some(c) if (' '..='/').contains(&c) => {
                    while chars.peek().is_some_and(|c| (' '..='/').contains(c)) {
                        chars.next();
                    }
                    chars.next();
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
            continue;
        }
        let ch = if ch == '\t' { ' ' } else { ch };
        if ch.is_control() {
            continue;
        }
        if count >= max_chars {
            let keep = out.trim_end().len();
            out.truncate(keep);
            out.push('…');
            return out;
        }
        out.push(ch);
        count += 1;
    }
    out
}

/// Cut `s` so it fits into `max_width` terminal columns, marking the cut with `…`.
pub fn truncate_display_width(s: &str, max_width: usize) -> String {
    if s.width() <= max_width {
        return s.to_string();
    }
    if max_width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut width = 0usize;
    for ch in s.chars() {
        let cw = ch.width().unwrap_or(0);
        if width + cw > max_width - 1 {
            break;
        }
        out.push(ch);
        width += cw;
    }
    out.push('…');
    out
}

/// Length of the longest prefix of `bytes` that does not end inside a UTF-8 sequence.
/// Invalid bytes are never held back.
pub(crate) fn complete_utf8_len(bytes: &[u8]) -> usize {
    // Look at most 3 bytes back for a lead byte whose sequence is unfinished.
    for back in 1..=bytes.len().min(3) {
        let b = bytes[bytes.len() - back];
        if b & 0b1100_0000 == 0b1000_0000 {
            continue;
        }
        let need = match b {
            0xC2..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF4 => 4,
            _ => 1,
        };
        return if need > back { bytes.len() - back } else { bytes.len() };
    }
    bytes.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_csi_osc_and_controls() {
        assert_eq!(strip_ansi("\x1b[1;31mred\x1b[0m ok", 80), "red ok");
        assert_eq!(strip_ansi("\x1b]0;title\x07text", 80), "text");
        assert_eq!(strip_ansi("\x1b]8;;http://x\x1b\\link\x1b]8;;\x1b\\", 80), "link");
        assert_eq!(strip_ansi("\x1b(Bplain\x08\x00", 80), "plain");
        assert_eq!(strip_ansi("a\tb\r\n", 80), "a b");
        assert_eq!(strip_ansi("dangling\x1b", 80), "dangling");
        assert_eq!(strip_ansi("dangling\x1b[31", 80), "dangling");
    }

    #[test]
    fn truncates_by_characters() {
        assert_eq!(strip_ansi("abcdef", 3), "abc…");
        assert_eq!(strip_ansi("abc", 3), "abc");
        assert_eq!(strip_ansi("שלום עולם", 4), "שלום…");
    }

    #[test]
    fn truncates_by_display_width() {
        assert_eq!(truncate_display_width("hello", 5), "hello");
        assert_eq!(truncate_display_width("hello", 4), "hel…");
        assert_eq!(truncate_display_width("日本語", 5), "日本…");
        assert_eq!(truncate_display_width("日本語", 4), "日…");
        assert_eq!(truncate_display_width("x", 0), "");
    }

    #[test]
    fn utf8_boundaries() {
        let crab = "🦀".as_bytes();
        for cut in 1..4 {
            let mut v = b"ok".to_vec();
            v.extend_from_slice(&crab[..cut]);
            assert_eq!(complete_utf8_len(&v), 2, "cut {cut}");
        }
        assert_eq!(complete_utf8_len(crab), 4);
        assert_eq!(complete_utf8_len(b"\xff\xfe"), 2);
        assert_eq!(complete_utf8_len(b"\x80\x80\x80\x80"), 4);
        assert_eq!(complete_utf8_len(b""), 0);
    }
}

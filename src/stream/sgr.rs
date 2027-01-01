//! Keeps track of colours and text attributes in a byte stream.

/// A sequence that is not complete after this many bytes is not a real one.
const MAX_SEQUENCE: usize = 128;

/// The attributes that are on, so that text which spans several lines keeps its
/// colours when a gutter is written in between.
#[derive(Debug, Default)]
pub(super) struct SgrState {
    /// The code that switches the attribute off, and the parameters that set it.
    active: Vec<(u16, String)>,
    /// Start of a sequence that was cut off at the end of a chunk.
    partial: Vec<u8>,
}

impl SgrState {
    pub fn scan(&mut self, bytes: &[u8]) {
        let joined;
        let mut rest = bytes;
        if !self.partial.is_empty() {
            joined = [std::mem::take(&mut self.partial).as_slice(), bytes].concat();
            rest = &joined;
        }
        while let Some(esc) = rest.iter().position(|&b| b == 0x1b) {
            rest = &rest[esc..];
            let end = match rest.get(1) {
                Some(b'[') => rest[2..].iter().position(|b| (0x40..=0x7e).contains(b)),
                Some(_) => {
                    rest = &rest[1..];
                    continue;
                }
                None => None,
            };
            let Some(end) = end else {
                if rest.len() <= MAX_SEQUENCE {
                    self.partial = rest.to_vec();
                }
                return;
            };
            if rest[2 + end] == b'm' {
                if let Ok(params) = std::str::from_utf8(&rest[2..2 + end]) {
                    self.apply(params);
                }
            }
            rest = &rest[3 + end..];
        }
    }

    fn apply(&mut self, params: &str) {
        // Sequences with a prefix like `CSI > 4 m` have nothing to do with colours.
        if params.starts_with(['<', '=', '>', '?']) {
            return;
        }
        let mut params = params.split(';');
        while let Some(param) = params.next() {
            let mut value = param.to_string();
            if matches!(param, "38" | "48" | "58") {
                let Some(kind) = params.next() else { return };
                value = format!("{param};{kind}");
                for _ in 0..if kind == "2" { 3 } else { 1 } {
                    let Some(part) = params.next() else { return };
                    value.push(';');
                    value.push_str(part);
                }
            }
            let code: u16 = param.split(':').next().and_then(|c| c.parse().ok()).unwrap_or(0);
            let off = match code {
                0 => {
                    self.active.clear();
                    continue;
                }
                1 | 2 | 22 => 22,
                3 | 23 => 23,
                4 | 21 | 24 => 24,
                5 | 6 | 25 => 25,
                7..=9 => code + 20,
                27..=29 => code,
                30..=39 | 90..=97 => 39,
                40..=49 | 100..=107 => 49,
                53 | 55 => 55,
                58 | 59 => 59,
                _ => continue,
            };
            // Bold and dim are switched off together but can be on together, too.
            self.active.retain(|(o, v)| *o != off || (matches!(code, 1 | 2) && *v != value));
            if code != off && value != "4:0" {
                self.active.push((off, value));
            }
        }
    }

    pub fn is_active(&self) -> bool {
        !self.active.is_empty()
    }

    /// Append one sequence that switches everything on again.
    pub fn write_to(&self, out: &mut Vec<u8>) {
        if self.is_active() {
            let values: Vec<&str> = self.active.iter().map(|(_, v)| v.as_str()).collect();
            out.extend_from_slice(format!("\x1b[{}m", values.join(";")).as_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn after(bytes: &[u8]) -> String {
        let mut out = Vec::new();
        for split in 0..bytes.len() {
            let mut s = SgrState::default();
            s.scan(&bytes[..split]);
            s.scan(&bytes[split..]);
            let mut now = Vec::new();
            s.write_to(&mut now);
            assert!(split == 0 || now == out, "split at {split}");
            out = now;
        }
        String::from_utf8(out).unwrap().replace('\x1b', "ESC")
    }

    #[test]
    fn keeps_only_what_is_on() {
        assert_eq!(after(b"plain"), "");
        assert_eq!(after(b"\x1b[31mred"), "ESC[31m");
        assert_eq!(after(b"\x1b[31mred\x1b[0m"), "");
        assert_eq!(after(b"\x1b[31mred\x1b[m"), "");
        assert_eq!(after(b"\x1b[1;32mx\x1b[39my"), "ESC[1m");
        assert_eq!(after(b"\x1b[1mx\x1b[2my"), "ESC[1;2m");
        assert_eq!(after(b"\x1b[1;2mx\x1b[22my"), "");
        assert_eq!(after(b"\x1b[32mx\x1b[91my\x1b[104m"), "ESC[91;104m");
        assert_eq!(after(b"\x1b[0;4;31mx"), "ESC[4;31m");
    }

    #[test]
    fn extended_colours() {
        assert_eq!(after(b"\x1b[38;5;208;1mx"), "ESC[38;5;208;1m");
        assert_eq!(after(b"\x1b[48;2;1;2;3mx\x1b[38;5;0m"), "ESC[48;2;1;2;3;38;5;0m");
        assert_eq!(after(b"\x1b[38:2::1:2:3mx"), "ESC[38:2::1:2:3m");
        assert_eq!(after(b"\x1b[38;5"), "");
    }

    #[test]
    fn ignores_other_sequences() {
        assert_eq!(after(b"\x1b[2K\x1b[>4;1m\x1b]0;[31m\x07\x1b(B\x1b"), "");
    }

    #[test]
    fn repeated_colours_do_not_pile_up() {
        let mut s = SgrState::default();
        for _ in 0..1000 {
            s.scan(b"\x1b[1;36minfo\x1b[22;39m text \x1b[33mx");
        }
        let mut out = Vec::new();
        s.write_to(&mut out);
        assert_eq!(out, b"\x1b[33m");
    }
}

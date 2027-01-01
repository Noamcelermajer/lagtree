//! Finds the few escape sequences that need special treatment, across chunk borders.

/// Longer sequences are not real. Keeps garbage from being collected forever.
const MAX_SEQUENCE: usize = 256;

/// What a single input byte meant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Step {
    /// A character or control byte outside of any sequence.
    Text,
    /// Inside of a title, hyperlink or similar string.
    Payload,
    /// Part of an escape sequence that is not complete yet.
    Hold,
    /// An escape sequence just ended, see [`Scanner::sequence`].
    Seq(Seq),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Seq {
    Other,
    AltEnter,
    AltLeave,
    /// Full reset, `ESC c`.
    Reset,
    /// The cursor goes to the top left.
    Home,
    /// Erases the rest of the cursor's row, or all of it.
    EraseLine,
    /// Erases below the cursor; clears the screen when the cursor is at the top left.
    EraseBelow,
    EraseAll,
    /// Asks for the cursor position or the type of the terminal.
    Query,
    /// Asks the terminal to change its size. ConPTY reports a resize this way.
    SetSize,
    /// The emulator does not know this one, but these bytes do the same.
    Alias(&'static [u8]),
    /// Windows' private win32-input-mode toggle.
    Win32Input,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum State {
    #[default]
    Ground,
    Esc,
    Csi,
    /// OSC payload, which a BEL can end.
    Osc,
    /// DCS, SOS, PM or APC payload.
    Str,
}

#[derive(Default)]
pub(super) struct Scanner {
    state: State,
    /// Bytes since the last completed step.
    held: Vec<u8>,
    /// Where the current sequence starts in `held`. Not 0 if it interrupted another one.
    start: usize,
    /// A sequence that can move the cursor to another row or change other rows was seen.
    pub jumped: bool,
    /// The same, until the next character is printed.
    pub landed: bool,
    /// A scroll region is set, so a plain newline can move rows other than the cursor's.
    pub region: bool,
    /// Automatic wrapping at the right edge is switched off.
    pub no_wrap: bool,
}

impl Scanner {
    /// The sequence that just ended or is still incomplete.
    pub fn sequence(&self) -> &[u8] {
        &self.held[self.start..]
    }

    /// Like [`Scanner::sequence`], including an unfinished one that it interrupted.
    pub fn held(&self) -> &[u8] {
        &self.held
    }

    /// Bytes that bring a parser that was reset into the state this scanner is in.
    pub fn resume(&self) -> &[u8] {
        match self.state {
            State::Ground => b"",
            State::Esc | State::Csi => self.sequence(),
            // The start of the string is gone, but only its end matters.
            State::Osc => b"\x1b]",
            State::Str => b"\x1b_",
        }
    }

    /// Not inside of a sequence or string.
    pub fn is_idle(&self) -> bool {
        self.state == State::Ground
    }

    pub fn step(&mut self, b: u8) -> Step {
        match self.state {
            State::Ground if b != 0x1b => Step::Text,
            State::Osc if b == 0x07 => self.end_string(),
            State::Osc | State::Str if matches!(b, 0x18 | 0x1a) => self.end_string(),
            State::Osc | State::Str if b != 0x1b => Step::Payload,
            State::Ground | State::Osc | State::Str => {
                self.held.clear();
                self.begin()
            }
            // Starts over; the unfinished sequence has no effect.
            State::Esc | State::Csi if b == 0x1b => self.begin(),
            State::Esc | State::Csi => {
                self.held.push(b);
                if matches!(b, 0x18 | 0x1a) || self.held.len() > MAX_SEQUENCE {
                    self.state = State::Ground;
                    return Step::Seq(Seq::Other);
                }
                if self.state == State::Esc {
                    self.escape(b)
                } else if (0x40..=0x7e).contains(&b) {
                    self.state = State::Ground;
                    Step::Seq(self.classify(b))
                } else {
                    Step::Hold
                }
            }
        }
    }

    fn jump(&mut self) {
        self.jumped = true;
        self.landed = true;
    }

    fn begin(&mut self) -> Step {
        if self.held.len() > MAX_SEQUENCE {
            self.held.clear();
        }
        self.start = self.held.len();
        self.held.push(0x1b);
        self.state = State::Esc;
        Step::Hold
    }

    fn end_string(&mut self) -> Step {
        self.state = State::Ground;
        Step::Payload
    }

    fn escape(&mut self, b: u8) -> Step {
        self.state = match b {
            b'[' => State::Csi,
            b']' => State::Osc,
            b'P' | b'X' | b'^' | b'_' => State::Str,
            // Control characters work even here, and do not end the sequence.
            0x00..=0x2f => return Step::Hold,
            _ => State::Ground,
        };
        let plain = self.sequence().len() == 2;
        match b {
            b'[' => return Step::Hold,
            // Index and next line.
            b'D' if plain => return Step::Seq(Seq::Alias(b"\n")),
            b'E' if plain => return Step::Seq(Seq::Alias(b"\r\n")),
            b'c' if plain => {
                self.jump();
                self.region = false;
                self.no_wrap = false;
                return Step::Seq(Seq::Reset);
            }
            b'8' | b'M' => self.jump(),
            _ => {}
        }
        Step::Seq(Seq::Other)
    }

    fn classify(&mut self, last: u8) -> Seq {
        let body = &self.held[self.start + 2..self.held.len() - 1];
        if matches!(last, b'h' | b'l') {
            return self.classify_mode(last == b'h');
        }
        let stays_in_row = matches!(
            last,
            b'm' | b'K'
                | b'C'
                | b'D'
                | b'G'
                | b'`'
                | b'X'
                | b'P'
                | b'@'
                | b'n'
                | b'c'
                | b'q'
                | b't'
        );
        let seq = match (last, body) {
            (b'H' | b'f', b"" | b"1" | b";" | b"1;" | b";1" | b"1;1") => Seq::Home,
            (b'K', b"" | b"0" | b"2") => Seq::EraseLine,
            (b'J', b"" | b"0") => Seq::EraseBelow,
            (b'J', b"2") => Seq::EraseAll,
            (b'n', b"5" | b"6") | (b'c', b"" | b"0") => Seq::Query,
            // Save and restore the cursor. With parameters these are something else.
            (b's', b"") => Seq::Alias(b"\x1b7"),
            (b'u', b"") => Seq::Alias(b"\x1b8"),
            (b't', _) if body.starts_with(b"8;") => Seq::SetSize,
            (b'r', _) if !body.starts_with(b"?") => {
                self.region = !body.is_empty();
                Seq::Other
            }
            _ => Seq::Other,
        };
        if !stays_in_row {
            self.jump();
        }
        seq
    }

    fn classify_mode(&mut self, on: bool) -> Seq {
        let body = &self.held[self.start + 2..self.held.len() - 1];
        let Some(modes) = body.strip_prefix(b"?") else { return Seq::Other };
        let has = |want: &[u8]| modes.split(|&c| c == b';').any(|m| m == want);
        if has(b"1049") || has(b"1047") || has(b"47") {
            self.jump();
            return if on { Seq::AltEnter } else { Seq::AltLeave };
        }
        if has(b"7") {
            self.no_wrap = !on;
        }
        let seq = if has(b"9001") { Seq::Win32Input } else { Seq::Other };
        // Origin mode moves the cursor home.
        if has(b"6") {
            self.jump();
        }
        seq
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// All completed sequences in `bytes`.
    fn seqs(bytes: &[u8]) -> Vec<Seq> {
        let mut s = Scanner::default();
        bytes
            .iter()
            .filter_map(|&b| match s.step(b) {
                Step::Seq(seq) => Some(seq),
                _ => None,
            })
            .collect()
    }

    fn text(bytes: &[u8]) -> String {
        let mut s = Scanner::default();
        bytes.iter().filter(|&&b| s.step(b) == Step::Text).map(|&b| b as char).collect()
    }

    #[test]
    fn recognises_sequences() {
        for (bytes, want) in [
            (&b"\x1b[?1049h"[..], Seq::AltEnter),
            (b"\x1b[?25;1049l", Seq::AltLeave),
            (b"\x1b[?47h", Seq::AltEnter),
            (b"\x1bc", Seq::Reset),
            (b"\x1b(c", Seq::Other),
            (b"\x1b[H", Seq::Home),
            (b"\x1b[1;1H", Seq::Home),
            (b"\x1b[2;1H", Seq::Other),
            (b"\x1b[K", Seq::EraseLine),
            (b"\x1b[1K", Seq::Other),
            (b"\x1b[J", Seq::EraseBelow),
            (b"\x1b[2J", Seq::EraseAll),
            (b"\x1b[3J", Seq::Other),
            (b"\x1b[6n", Seq::Query),
            (b"\x1b[c", Seq::Query),
            (b"\x1b[>c", Seq::Other),
            (b"\x1b[8;30;100t", Seq::SetSize),
            (b"\x1b[18t", Seq::Other),
            (b"\x1bD", Seq::Alias(b"\n")),
            (b"\x1bE", Seq::Alias(b"\r\n")),
            (b"\x1b(E", Seq::Other),
            (b"\x1b[s", Seq::Alias(b"\x1b7")),
            (b"\x1b[u", Seq::Alias(b"\x1b8")),
            (b"\x1b[1;40s", Seq::Other),
            (b"\x1b[>1u", Seq::Other),
            (b"\x1b[?u", Seq::Other),
            (b"\x1b[?9001h", Seq::Win32Input),
        ] {
            assert_eq!(seqs(bytes), [want], "{}", String::from_utf8_lossy(bytes));
        }
    }

    #[test]
    fn strings_end_where_terminals_end_them() {
        assert_eq!(text(b"a\x1b]0;t\x07b"), "ab");
        assert_eq!(text(b"a\x1b]0;t\x1b\\b"), "ab");
        // A BEL does not end a DCS string, any escape does.
        assert_eq!(text(b"a\x1bPq\x07x\x1b\\b"), "ab");
        assert_eq!(text(b"a\x1b]0;never ended\x1b[31mb"), "ab");
    }

    #[test]
    fn cancelled_and_interrupted_sequences() {
        assert_eq!(text(b"\x1b[12\x18ok"), "ok");
        let mut s = Scanner::default();
        for &b in b"\x1b[3\x1b[31" {
            assert_eq!(s.step(b), Step::Hold);
        }
        assert_eq!(s.step(b'm'), Step::Seq(Seq::Other));
        assert_eq!(s.sequence(), b"\x1b[31m");
        assert_eq!(s.held(), b"\x1b[3\x1b[31m");
        // Never holds on to an endless amount of garbage.
        let garbage = [b"\x1b[".as_slice(), &[b'1'; 1000]].concat();
        assert_eq!(seqs(&garbage), [Seq::Other]);
    }

    #[test]
    fn tracks_scroll_regions() {
        let region = |bytes: &[u8]| {
            let mut s = Scanner::default();
            for &b in bytes {
                s.step(b);
            }
            s.region
        };
        assert!(region(b"\x1b[1;20r"));
        assert!(!region(b"\x1b[1;20r\x1b[r"));
        assert!(!region(b"\x1b[1;20r\x1bc"));
    }
}

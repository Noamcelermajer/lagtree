//! What a full-screen program has changed in the user's terminal.
//!
//! Its output goes to the real terminal as it is, but ends with the alternate screen. Many
//! programs leave that first and clean up afterwards, and some never do.

/// More than any program has open at a time.
const MAX_OPEN: usize = 64;

/// Sequences that undo what is still in effect, in the order it was switched on.
#[derive(Debug, Default)]
pub(super) struct Leftovers(Vec<String>);

impl Leftovers {
    /// The terminal has received this sequence.
    pub fn track(&mut self, seq: &[u8]) {
        for (undo, on) in effects(seq) {
            if !on {
                self.remove(&undo);
            } else if self.0.len() < MAX_OPEN && (is_stacked(&undo) || !self.0.contains(&undo)) {
                self.0.push(undo);
            }
        }
    }

    /// The program has sent this sequence, but the terminal has not received it. Returns
    /// what it has to receive because it undoes something.
    pub fn settle(&mut self, seq: &[u8]) -> String {
        if self.0.is_empty() {
            return String::new();
        }
        effects(seq)
            .into_iter()
            .filter(|(undo, on)| !on && self.remove(undo))
            .map(|e| e.0)
            .collect()
    }

    /// Undo everything.
    pub fn take(&mut self) -> String {
        std::mem::take(&mut self.0).into_iter().rev().collect()
    }

    fn remove(&mut self, undo: &str) -> bool {
        let found = self.0.iter().rposition(|u| u == undo);
        found.map(|i| self.0.remove(i)).is_some()
    }
}

/// Saved once more each time, so it has to be restored as often.
fn is_stacked(undo: &str) -> bool {
    undo.ends_with(['t', 'u'])
}

/// What a sequence switches on (`true`) or off, each with the sequence that undoes it.
fn effects(seq: &[u8]) -> Vec<(String, bool)> {
    let Some((last, body)) = std::str::from_utf8(seq)
        .ok()
        .and_then(|s| s.strip_prefix("\x1b["))
        .and_then(|s| s.split_at_checked(s.len().checked_sub(1)?))
        .map(|(body, last)| (last, body))
    else {
        return Vec::new();
    };
    let mut params = body.trim_start_matches(['?', '>', '<']).split(';');
    let first = params.next().unwrap_or_default();
    match (body.chars().next(), last) {
        (Some('?'), "h" | "l") => std::iter::once(first)
            .chain(params)
            .filter(|mode| is_off_by_default(mode))
            .map(|mode| (format!("\x1b[?{mode}l"), last == "h"))
            .collect(),
        // The window title.
        (_, "t") if matches!(first, "22" | "23") => {
            let which = params.next().filter(|p| !p.is_empty()).unwrap_or("0");
            vec![(format!("\x1b[23;{which}t"), first == "22")]
        }
        // How keys are reported: xterm's way and kitty's.
        (Some('>'), "m") => {
            let on = params.next().is_some_and(|value| !matches!(value, "" | "0"));
            vec![(format!("\x1b[>{first}m"), on)]
        }
        (Some('>'), "u") => vec![("\x1b[<u".to_string(), true)],
        (Some('<'), "u") => {
            let count = first.parse().unwrap_or(1).clamp(1, MAX_OPEN);
            vec![("\x1b[<u".to_string(), false); count]
        }
        _ => Vec::new(),
    }
}

/// Private modes that no terminal has switched on from the start: reverse video, the mouse
/// and its encodings, focus reports, synchronized output, colour scheme reports. Those that
/// `Modes` restores are only here if terminals can have several of them on at a time.
fn is_off_by_default(mode: &str) -> bool {
    matches!(
        mode,
        "5" | "9"
            | "1000"
            | "1001"
            | "1002"
            | "1003"
            | "1004"
            | "1005"
            | "1006"
            | "1015"
            | "1016"
            | "2026"
            | "2031"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn after(seqs: &[&str]) -> Leftovers {
        let mut left = Leftovers::default();
        seqs.iter().for_each(|s| left.track(s.as_bytes()));
        left
    }

    #[test]
    fn undoes_what_is_still_on() {
        let all = ["\x1b[?1000;1015h", "\x1b[22;0;0t", "\x1b[>4;2m", "\x1b[>1u"];
        let undo = "\x1b[<u\x1b[>4m\x1b[23;0t\x1b[?1015l\x1b[?1000l";
        assert_eq!(after(&all).take(), undo);
        assert_eq!(after(&["\x1b[?1015h", "\x1b[?1015h", "\x1b[?1015l"]).take(), "");
        assert_eq!(after(&["\x1b[>1u", "\x1b[>1u", "\x1b[>5u", "\x1b[<2u"]).take(), "\x1b[<u");
        assert_eq!(after(&["\x1b[>4;1m", "\x1b[>4;0m", "\x1b[22t", "\x1b[23;0;0t"]).take(), "");
    }

    #[test]
    fn leaves_everything_else_alone() {
        // Switched on in most terminals, or restored in another way.
        let other =
            ["\x1b[?7h", "\x1b[?25h", "\x1b[?1049h", "\x1b[?9001h", "\x1b[8;5;5t", "\x1b[m"];
        assert_eq!(after(&other).take(), "");
        assert!(after(&["\x1b[22t"; 1000]).0.len() <= MAX_OPEN);
    }

    #[test]
    fn passes_on_only_what_undoes_something() {
        let mut left = after(&["\x1b[?1002h", "\x1b[?1015h"]);
        assert_eq!(left.settle(b"\x1b[?1000l"), "");
        assert_eq!(left.settle(b"\x1b[?1006h"), "");
        assert_eq!(left.settle(b"\x1b[?1015;1006l"), "\x1b[?1015l");
        assert_eq!(left.take(), "\x1b[?1002l");
    }
}

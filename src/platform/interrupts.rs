//! Decides when repeated Ctrl+C means "end it now".

use std::time::{Duration, Instant};

/// This many interrupts, each within [`WITHIN`] of the one before, end the command no
/// matter what it does. Interrupts further apart are normal use of, say, a REPL.
const COUNT: u32 = 3;
const WITHIN: Duration = Duration::from_secs(2);

#[derive(Debug, Default)]
pub struct Insistence {
    seen: u32,
    in_a_row: u32,
    last: Option<Instant>,
}

impl Insistence {
    /// `total` is the number of interrupts since the start of the run. Returns whether
    /// the user insists. Once that is the case, it stays so.
    pub fn update(&mut self, total: u32, now: Instant) -> bool {
        if total > self.seen && self.in_a_row < COUNT {
            if self.last.is_some_and(|last| now.duration_since(last) > WITHIN) {
                self.in_a_row = 0;
            }
            self.in_a_row += total - self.seen;
            self.last = Some(now);
        }
        self.seen = self.seen.max(total);
        self.in_a_row >= COUNT
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_in_a_row_insist() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut quick = Insistence::default();
        assert!(!quick.update(0, at(0)));
        assert!(!quick.update(1, at(100)));
        assert!(!quick.update(2, at(1_900)));
        assert!(!quick.update(2, at(2_000)));
        assert!(quick.update(3, at(3_800)));
        assert!(quick.update(3, at(60_000)) && quick.update(4, at(90_000)));
        // Several can arrive between two looks.
        assert!(Insistence::default().update(3, at(0)));
    }

    #[test]
    fn interrupts_far_apart_are_normal_use() {
        let start = Instant::now();
        let mut slow = Insistence::default();
        for i in 0..20 {
            assert!(!slow.update(i, start + Duration::from_secs(u64::from(i) * 3)));
        }
    }
}

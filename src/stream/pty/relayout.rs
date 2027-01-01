//! Telling new lines from old ones after a resize.
//!
//! When its size changes, ConPTY wraps everything anew and paints the whole screen. The
//! rows are different ones then, but the lines they belong to are still the same, and
//! what follows them has not been seen before.

use super::super::recorder::LineId;

/// A line that was on the screen before.
#[derive(Debug, Clone, Default)]
pub(super) struct KnownLine {
    pub text: String,
    pub line: Option<LineId>,
    pub delta_ms: f64,
}

impl KnownLine {
    pub fn is(&self, text: &str) -> bool {
        backwards(&self.text).eq(backwards(text))
    }

    /// `text` is what is left of this line after its beginning scrolled off.
    pub fn ends_with(&self, text: &str) -> bool {
        let mut own = backwards(&self.text);
        !text.trim_end().is_empty() && backwards(text).all(|c| own.next() == Some(c))
    }
}

/// The characters from the last one on, without blanks: a wide character that does not fit
/// into a row leaves one, at another place in each layout.
fn backwards(text: &str) -> impl Iterator<Item = char> + '_ {
    text.chars().rev().filter(|&c| c != ' ')
}

/// How many of `lines` are known already. They are the last ones of `known`, and the
/// place where most of them fit is the right one: some may have been rewritten.
///
/// Returns `None` if the two have nothing in common.
pub(super) fn count_known(known: &[KnownLine], lines: &[String]) -> Option<usize> {
    let fitting = |n: usize| {
        let old = &known[known.len() - n..];
        let fits = |(i, (old, new)): (usize, (&KnownLine, &String))| {
            !new.trim_end().is_empty() && (old.is(new) || (i == 0 && old.ends_with(new)))
        };
        old.iter().zip(lines).enumerate().filter(|&pair| fits(pair)).count()
    };
    // With equal numbers the last one wins, which is the one with the fewest new lines.
    let best = (1..=known.len().min(lines.len())).map(|n| (fitting(n), n)).max()?;
    (best.0 > 0).then_some(best.1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn count(known: &[&str], lines: &[&str]) -> Option<usize> {
        let known: Vec<_> = known
            .iter()
            .map(|t| KnownLine { text: t.to_string(), ..KnownLine::default() })
            .collect();
        let lines: Vec<_> = lines.iter().map(|t| t.to_string()).collect();
        count_known(&known, &lines)
    }

    #[test]
    fn new_lines_follow_the_known_ones() {
        assert_eq!(count(&["a", "b"], &["a", "b"]), Some(2));
        assert_eq!(count(&["a", "b"], &["a", "b", "c"]), Some(2));
        assert_eq!(count(&["a ", "b"], &["a", "b  ", "c", "d"]), Some(2));
        assert_eq!(count(&["x", "x"], &["x", "x", "x"]), Some(2));
        assert_eq!(count(&[], &["a"]), None);
        assert_eq!(count(&["a"], &[]), None);
    }

    #[test]
    fn old_lines_may_have_scrolled_off() {
        assert_eq!(count(&["a", "b", "c"], &["b", "c", "d"]), Some(2));
        assert_eq!(count(&["a", "long line", "c"], &["line", "c", "d"]), Some(2));
        assert_eq!(count(&["a", "", "c"], &["", "c"]), Some(2));
        assert_eq!(count(&["a", "b"], &["", "c"]), None);
    }

    #[test]
    fn some_lines_may_have_changed() {
        assert_eq!(count(&["head", "job 1", "job 2"], &["head", "job 3", "job 4"]), Some(3));
        assert_eq!(count(&["head", "job 1"], &["head", "job 2", "done"]), Some(2));
        assert_eq!(count(&["job 1", "job 2"], &["job 3", "job 4"]), None);
    }
}

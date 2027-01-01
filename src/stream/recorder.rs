//! Stores the timed lines of a run with bounded memory.

use super::ansi::strip_escapes;
use super::RecordedOutput;
use crate::model::{StreamKind, TimedLine};

/// Characters of each line kept in the trace.
const MAX_TEXT_CHARS: usize = 200;
/// Once the line cap is reached, only lines that followed a gap of this size
/// (and the line right before it) are still stored, so stalls stay visible.
const NOTABLE_GAP_MS: f64 = 50.0;

/// Identifies a recorded line so its text can be updated after an in-place redraw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LineId(usize);

pub(crate) struct Recorder {
    lines: Vec<TimedLine>,
    max_lines: usize,
    last_ts_ms: f64,
    dropped: u64,
    /// Most recent line that was dropped. Stored after all if a notable gap follows.
    held: Option<TimedLine>,
}

impl Recorder {
    pub fn new(max_lines: usize) -> Self {
        Self { lines: Vec::new(), max_lines, last_ts_ms: 0.0, dropped: 0, held: None }
    }

    /// Milliseconds since the previous line was completed.
    pub fn since_last(&self, now_ms: f64) -> f64 {
        (now_ms - self.last_ts_ms).max(0.0)
    }

    /// Record a completed line and return `(delta_ms, id)`.
    pub fn push(
        &mut self,
        stream: StreamKind,
        ts_ms: f64,
        raw: &str,
        redraws: u32,
    ) -> (f64, Option<LineId>) {
        let ts_ms = ts_ms.max(self.last_ts_ms);
        let delta_ms = ts_ms - self.last_ts_ms;
        self.last_ts_ms = ts_ms;
        let line = TimedLine { ts_ms, delta_ms, stream, text: clean(raw), redraws };

        // The hard limit keeps pathological output from growing memory without bound.
        let notable = delta_ms >= NOTABLE_GAP_MS && self.lines.len() < self.max_lines * 2;
        if self.lines.len() < self.max_lines || notable {
            if let Some(held) = self.held.take() {
                self.lines.push(held);
                self.dropped -= 1;
            }
            self.lines.push(line);
            (delta_ms, Some(LineId(self.lines.len() - 1)))
        } else {
            self.held = Some(line);
            self.dropped += 1;
            (delta_ms, None)
        }
    }

    /// The line changed on screen after it was completed.
    pub fn set_text(&mut self, id: LineId, raw: &str) {
        let text = clean(raw);
        if let Some(line) = self.lines.get_mut(id.0).filter(|_| !text.trim_end().is_empty()) {
            line.text = text;
        }
    }

    /// The line was erased or overwritten after it was completed.
    pub fn redrawn(&mut self, id: LineId) {
        if let Some(line) = self.lines.get_mut(id.0) {
            line.redraws = line.redraws.saturating_add(1);
        }
    }

    /// Append the next row of a line that wrapped at the terminal edge.
    pub fn append(&mut self, id: LineId, raw: &str) {
        if let Some(line) = self.lines.get_mut(id.0) {
            // Anything longer was cut already.
            if line.text.chars().count() <= MAX_TEXT_CHARS {
                line.text = clean(&format!("{}{raw}", line.text));
            }
        }
    }

    pub fn take(&mut self) -> RecordedOutput {
        let mut lines = std::mem::take(&mut self.lines);
        for line in &mut lines {
            line.text.truncate(line.text.trim_end().len());
        }
        RecordedOutput { lines, dropped_lines: std::mem::take(&mut self.dropped) }
    }
}

/// Plain text, cut to the length that is stored. Blanks at the end stay until the
/// recording is handed over, because more text may follow after a wrap.
fn clean(raw: &str) -> String {
    strip_escapes(raw, MAX_TEXT_CHARS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deltas_are_relative_and_monotonic() {
        let mut r = Recorder::new(10);
        assert_eq!(r.push(StreamKind::Stdout, 100.0, "a", 0).0, 100.0);
        assert_eq!(r.push(StreamKind::Stdout, 350.0, "b", 0).0, 250.0);
        // A late timestamp never produces a negative delta.
        assert_eq!(r.push(StreamKind::Stdout, 300.0, "c", 0).0, 0.0);
    }

    #[test]
    fn cap_keeps_lines_around_stalls() {
        let mut r = Recorder::new(3);
        for i in 0..100 {
            r.push(StreamKind::Stdout, i as f64, &format!("l{i}"), 0);
        }
        r.push(StreamKind::Stdout, 5_000.0, "after stall", 0);
        let out = r.take();
        let texts: Vec<_> = out.lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(texts, ["l0", "l1", "l2", "l99", "after stall"]);
        assert_eq!(out.dropped_lines, 96);
    }

    #[test]
    fn redraw_updates_text() {
        let mut r = Recorder::new(3);
        let (_, id) = r.push(StreamKind::Pty, 1.0, "0%", 2);
        r.set_text(id.unwrap(), "\x1b[32m100%\x1b[0m");
        r.redrawn(id.unwrap());
        // Erasing a line does not erase it from the recording.
        r.set_text(id.unwrap(), "  ");
        let out = r.take();
        assert_eq!(out.lines[0].text, "100%");
        assert_eq!(out.lines[0].redraws, 3);
    }

    #[test]
    fn wrapped_rows_are_joined() {
        let mut r = Recorder::new(3);
        let (_, id) = r.push(StreamKind::Pty, 1.0, "one ", 0);
        r.append(id.unwrap(), "two… ");
        r.append(id.unwrap(), "three  ");
        let (_, long) = r.push(StreamKind::Pty, 1.0, &"x".repeat(MAX_TEXT_CHARS), 0);
        r.append(long.unwrap(), "y");
        r.append(long.unwrap(), "z");
        let out = r.take();
        assert_eq!(out.lines[0].text, "one two… three");
        assert_eq!(out.lines[1].text, format!("{}…", "x".repeat(MAX_TEXT_CHARS)));
    }
}

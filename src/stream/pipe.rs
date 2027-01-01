//! Output handling for pipe mode: stdout and stderr are separate byte streams, or one if
//! both go to the same place.
//!
//! Nothing the child writes is ever dropped or reordered within a stream. Lines are
//! buffered until they are complete so that the gutter shows the right delta; very
//! long lines and prompts without a newline are written through early.

use std::borrow::Cow;

use unicode_width::UnicodeWidthStr;

use super::ansi::{strip_ansi, truncate_display_width};
use super::codepage::{decode, Decoder};
use super::gutter::{GutterStyle, GUTTER_WIDTH};
use super::recorder::Recorder;
use super::sgr::SgrState;
use super::{Display, OutputHandler, RecordedOutput, Sink};
use crate::model::{RunOptions, StreamKind};

/// A line longer than this is written through instead of being buffered.
const MAX_BUFFERED_LINE: usize = 64 * 1024;
/// Bytes of a line kept for the recorded text.
const MAX_TEXT_BYTES: usize = 4096;
/// An unfinished line (a prompt, or a row of dots) is shown after this time.
const PARTIAL_AFTER_MS: f64 = 80.0;
const STATUS_AFTER_MS: f64 = 400.0;

struct Lane {
    kind: StreamKind,
    sink: Sink,
    /// Bytes of the current line that were not written yet.
    line: Vec<u8>,
    /// First bytes of the current line, for the trace.
    text: Vec<u8>,
    /// A `\r` was seen; the next byte decides between CRLF and an overwrite.
    pending_cr: bool,
    redraws: u32,
    /// The gutter and everything so far is written, the rest passes straight through.
    streaming: bool,
    /// The unfinished line is on screen and can be redrawn in place.
    shown: bool,
    /// More was added to the unfinished line since it was shown.
    stale: bool,
    /// When the current line received its first and its latest content.
    started_ms: f64,
    content_ms: f64,
    /// Colours that were active at the end of what was written.
    sgr: SgrState,
    /// For a line that passes straight through to a console.
    decoder: Decoder,
}

impl Lane {
    fn new(kind: StreamKind, sink: Sink) -> Self {
        Self {
            kind,
            sink,
            line: Vec::new(),
            text: Vec::new(),
            pending_cr: false,
            redraws: 0,
            streaming: false,
            shown: false,
            stale: false,
            started_ms: 0.0,
            content_ms: 0.0,
            sgr: SgrState::default(),
            decoder: Decoder::default(),
        }
    }

    fn live(&self) -> bool {
        self.sink.display == Display::Live
    }

    fn guttered(&self) -> bool {
        matches!(self.sink.display, Display::Live | Display::Log)
    }

    /// What is written for a complete line. The gutter is UTF-8, so the encoding has to be
    /// dealt with before the two are mixed.
    fn complete_line(&self, line: Vec<u8>) -> Vec<u8> {
        if self.sink.wants_text() {
            decode(&line, self.sink.code_page).into_bytes()
        } else {
            line
        }
    }

    /// The same for the next piece of a line that is not buffered.
    fn next_piece<'a>(&mut self, bytes: &'a [u8]) -> Cow<'a, [u8]> {
        if self.sink.wants_text() {
            Cow::Owned(self.decoder.push(bytes, self.sink.code_page).into_bytes())
        } else {
            Cow::Borrowed(bytes)
        }
    }
}

pub(crate) struct PipeTracker {
    style: GutterStyle,
    rec: Recorder,
    lanes: [Lane; 2],
    /// The lane whose unfinished line occupies the terminal's cursor row.
    occupied: Option<usize>,
    status_shown: bool,
    last_output_ms: f64,
    last_byte: u8,
    last_lane: usize,
    cols: u16,
}

impl PipeTracker {
    pub fn new(opts: &RunOptions, out: Sink, err: Sink) -> Self {
        Self {
            style: GutterStyle {
                color: opts.color,
                ascii: opts.ascii,
                amber_ms: opts.amber_ms,
                red_ms: opts.red_ms,
            },
            rec: Recorder::new(opts.max_recorded_lines),
            lanes: [Lane::new(StreamKind::Stdout, out), Lane::new(StreamKind::Stderr, err)],
            occupied: None,
            status_shown: false,
            last_output_ms: 0.0,
            last_byte: b'\n',
            last_lane: 0,
            cols: opts.term_cols.max(20),
        }
    }

    /// Escape codes that free the terminal's cursor row before lane `i` writes to it.
    fn claim_row(&mut self, i: usize, out: &mut Vec<u8>) {
        if !self.lanes[i].live() {
            return;
        }
        if self.status_shown {
            out.extend_from_slice(b"\r\x1b[K");
            self.status_shown = false;
        }
        match self.occupied {
            Some(other) if other != i => {
                if self.lanes[other].streaming {
                    out.extend_from_slice(b"\x1b[0m\r\n");
                } else {
                    // Redrawn on the next tick.
                    self.lanes[other].shown = false;
                    out.extend_from_slice(b"\r\x1b[K");
                }
                self.occupied = None;
            }
            Some(_) if self.lanes[i].shown => out.extend_from_slice(b"\r\x1b[K"),
            _ => {}
        }
    }

    /// Gutter plus the beginning of a line.
    fn push_line_start(&self, i: usize, delta_ms: f64, text: &[u8], out: &mut Vec<u8>) {
        out.extend_from_slice(self.style.first(delta_ms).as_bytes());
        if self.style.color {
            self.lanes[i].sgr.write_to(out);
        }
        out.extend_from_slice(text);
    }

    /// Stop buffering the current line and write what is there.
    fn start_streaming(&mut self, i: usize, now_ms: f64, out: &mut Vec<u8>) {
        self.claim_row(i, out);
        let line = std::mem::take(&mut self.lanes[i].line);
        let text = self.lanes[i].next_piece(&line);
        self.push_line_start(i, self.rec.since_last(now_ms), &text, out);
        let lane = &mut self.lanes[i];
        lane.sgr.scan(&text);
        lane.streaming = true;
        lane.shown = false;
        if lane.live() {
            self.occupied = Some(i);
        }
    }

    fn content(&mut self, i: usize, run: &[u8], now_ms: f64, out: &mut Vec<u8>) {
        let lane = &mut self.lanes[i];
        if std::mem::take(&mut lane.pending_cr) && !lane.text.is_empty() {
            // A lone `\r`: the line is being overwritten.
            lane.redraws = lane.redraws.saturating_add(1);
            lane.line.clear();
            lane.text.clear();
            lane.decoder = Decoder::default();
            if std::mem::take(&mut lane.streaming) {
                out.extend_from_slice(b"\r\n");
                if self.occupied == Some(i) {
                    self.occupied = None;
                }
            }
        }
        if lane.text.is_empty() {
            lane.started_ms = now_ms;
        }
        lane.content_ms = now_ms;
        lane.stale = true;
        let room = MAX_TEXT_BYTES.saturating_sub(lane.text.len());
        lane.text.extend_from_slice(&run[..run.len().min(room)]);
        if !lane.guttered() {
            return;
        }
        if lane.streaming {
            let run = lane.next_piece(run);
            self.stream_on(i, &run, out);
            return;
        }
        lane.line.extend_from_slice(run);
        if lane.line.len() > MAX_BUFFERED_LINE {
            self.start_streaming(i, now_ms, out);
        }
    }

    /// Write more of a line that is not buffered any more.
    fn stream_on(&mut self, i: usize, run: &[u8], out: &mut Vec<u8>) {
        if self.lanes[i].live() && self.occupied != Some(i) {
            // The other stream has ended the row in the meantime.
            self.claim_row(i, out);
            self.occupied = Some(i);
            out.extend_from_slice(self.style.continuation().as_bytes());
            if self.style.color {
                self.lanes[i].sgr.write_to(out);
            }
        }
        self.lanes[i].sgr.scan(run);
        out.extend_from_slice(run);
    }

    fn end_line(&mut self, i: usize, now_ms: f64, newline: &[u8], out: &mut Vec<u8>) {
        let lane = &mut self.lanes[i];
        let text = decode(&lane.text, lane.sink.code_page);
        let ts = if lane.text.is_empty() { now_ms } else { lane.content_ms };
        let redraws = lane.redraws;
        let (delta, _) = self.rec.push(lane.kind, ts, &text, redraws);

        if self.lanes[i].guttered() {
            if self.lanes[i].streaming {
                let lane = &mut self.lanes[i];
                let rest = lane.decoder.finish(lane.sink.code_page);
                if !rest.is_empty() {
                    self.stream_on(i, rest.as_bytes(), out);
                }
            } else {
                self.claim_row(i, out);
                let line = std::mem::take(&mut self.lanes[i].line);
                let line = self.lanes[i].complete_line(line);
                self.push_line_start(i, delta, &line, out);
                self.lanes[i].sgr.scan(&line);
            }
            let lane = &self.lanes[i];
            // A row of a streamed line can have been ended by the other stream.
            if !(lane.streaming && lane.live() && self.occupied != Some(i)) {
                if self.style.color && lane.sgr.is_active() {
                    out.extend_from_slice(b"\x1b[0m");
                }
                out.extend_from_slice(newline);
            }
        }

        let lane = &mut self.lanes[i];
        lane.line.clear();
        lane.text.clear();
        lane.pending_cr = false;
        lane.redraws = 0;
        lane.streaming = false;
        lane.shown = false;
        if self.occupied == Some(i) {
            self.occupied = None;
        }
    }

    /// Show an unfinished line so that prompts and progress bars stay visible.
    fn show_partial(&mut self, i: usize, now_ms: f64, out: &mut Vec<u8>) {
        let lane = &self.lanes[i];
        if !lane.live() || lane.streaming || lane.line.is_empty() {
            return;
        }
        let text = Decoder::default().push(&lane.line, lane.sink.code_page);
        // `strip_ansi` turns a tab into one blank, on screen it takes up to 8 columns.
        let tabs = lane.line.iter().filter(|&&b| b == b'\t').count();
        let width = strip_ansi(&text, MAX_BUFFERED_LINE).width() + 7 * tabs;
        if width + usize::from(GUTTER_WIDTH) >= usize::from(self.cols) {
            // Too wide to be redrawn in place. Progress bars are cut, text is not.
            if lane.redraws == 0 && !lane.pending_cr {
                self.start_streaming(i, now_ms, out);
                return;
            }
        }
        self.claim_row(i, out);
        let delta = self.rec.since_last(now_ms);
        if width + usize::from(GUTTER_WIDTH) >= usize::from(self.cols) {
            let plain = strip_ansi(&text, 1000);
            let room = usize::from(self.cols.saturating_sub(GUTTER_WIDTH + 1));
            out.extend_from_slice(self.style.first(delta).as_bytes());
            out.extend_from_slice(truncate_display_width(&plain, room).as_bytes());
        } else {
            let lane = &self.lanes[i];
            let bytes = if lane.sink.wants_text() { text.as_bytes() } else { &lane.line };
            self.push_line_start(i, delta, bytes, out);
            if self.style.color {
                out.extend_from_slice(b"\x1b[0m");
            }
        }
        self.lanes[i].shown = true;
        self.lanes[i].stale = false;
        self.occupied = Some(i);
    }
}

fn lane_index(stream: StreamKind) -> usize {
    usize::from(stream == StreamKind::Stderr)
}

impl OutputHandler for PipeTracker {
    fn on_bytes(&mut self, stream: StreamKind, now_ms: f64, chunk: &[u8]) {
        let Some(&last) = chunk.last() else { return };
        let i = lane_index(stream);
        self.last_output_ms = now_ms;
        self.last_byte = last;
        self.last_lane = i;
        if self.lanes[i].sink.display == Display::Raw {
            self.lanes[i].sink.write(chunk);
        }

        let mut out = Vec::new();
        let mut rest = chunk;
        while !rest.is_empty() {
            let run = rest.iter().position(|b| matches!(b, b'\r' | b'\n')).unwrap_or(rest.len());
            if run > 0 {
                self.content(i, &rest[..run], now_ms, &mut out);
                rest = &rest[run..];
                continue;
            }
            if rest[0] == b'\n' {
                let newline: &[u8] = if self.lanes[i].pending_cr { b"\r\n" } else { b"\n" };
                self.end_line(i, now_ms, newline, &mut out);
            } else {
                self.lanes[i].pending_cr = true;
            }
            rest = &rest[1..];
        }
        // Progress is shown right away, but only the latest state of it.
        if self.lanes[i].redraws > 0 || self.lanes[i].pending_cr {
            self.show_partial(i, now_ms, &mut out);
        }
        self.lanes[i].sink.write(&out);
    }

    fn on_tick(&mut self, now_ms: f64, active: &dyn Fn() -> String) {
        for i in 0..2 {
            let lane = &self.lanes[i];
            let due = now_ms - lane.started_ms >= PARTIAL_AFTER_MS && (!lane.shown || lane.stale);
            if due && self.occupied.is_none_or(|o| o == i) {
                let mut out = Vec::new();
                self.show_partial(i, now_ms, &mut out);
                self.lanes[i].sink.write(&out);
            }
        }
        if now_ms - self.last_output_ms < STATUS_AFTER_MS {
            return;
        }
        let gutter = self.style.first(self.rec.since_last(now_ms));
        match self.occupied {
            Some(i) if self.lanes[i].shown => {
                // Only the gutter: the user may be typing behind the prompt.
                let out = format!("\x1b7\r{gutter}\x1b8");
                self.lanes[i].sink.write(out.as_bytes());
            }
            Some(_) => {}
            None => {
                let Some(i) = (0..2).find(|&i| self.lanes[i].live()) else { return };
                let dots = if self.style.ascii { "..." } else { "⋯" };
                let what = strip_ansi(&active(), 200);
                let text =
                    if what.is_empty() { dots.to_string() } else { format!("{dots} {what}") };
                let room = usize::from(self.cols.saturating_sub(GUTTER_WIDTH + 1));
                let text = self.style.dim(&truncate_display_width(&text, room));
                self.lanes[i].sink.write(format!("\r{gutter}{text}\x1b[K").as_bytes());
                self.status_shown = true;
            }
        }
    }

    fn finish(&mut self, now_ms: f64) {
        for i in 0..2 {
            let mut out = Vec::new();
            self.claim_row(i, &mut out);
            if !self.lanes[i].text.is_empty() || self.lanes[i].streaming {
                self.end_line(i, now_ms, b"\n", &mut out);
            }
            let sink = &mut self.lanes[i].sink;
            let open = self.last_lane == i && self.last_byte != b'\n';
            if sink.display == Display::Raw && sink.is_terminal && open {
                out.extend_from_slice(b"\x1b[0m\n");
            }
            sink.write(&out);
        }
    }

    fn reader_gone(&self, stream: StreamKind) -> bool {
        self.lanes[lane_index(stream)].sink.gone
    }

    fn resize(&mut self, cols: u16, _rows: u16) {
        self.cols = cols.max(20);
    }

    fn take_output(&mut self) -> RecordedOutput {
        self.rec.take()
    }
}

#[cfg(test)]
mod tests;

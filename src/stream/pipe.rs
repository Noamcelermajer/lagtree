//! Output handling for pipe mode: stdout and stderr stay separate byte streams.
//!
//! Nothing the child writes is ever dropped or reordered within a stream. Lines are
//! buffered until they are complete so that the gutter shows the right delta; very
//! long lines and prompts without a newline are written through early.

use std::collections::VecDeque;

use unicode_width::UnicodeWidthStr;

use super::ansi::{strip_ansi, truncate_display_width};
use super::gutter::{GutterStyle, GUTTER_WIDTH};
use super::recorder::Recorder;
use super::{Display, OutputHandler, RecordedOutput, Sink};
use crate::model::{RunOptions, StreamKind};

/// A line longer than this is written through instead of being buffered.
const MAX_BUFFERED_LINE: usize = 64 * 1024;
/// Bytes of a line kept for the recorded text.
const MAX_TEXT_BYTES: usize = 4096;
/// An unfinished line (a prompt) is shown after this much silence.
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
    /// When the current line last received content.
    content_ms: f64,
    /// Escape sequences that recreate the colours active at the end of the last line.
    sgr: SgrState,
    last_byte: u8,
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
            content_ms: 0.0,
            sgr: SgrState::default(),
            last_byte: b'\n',
        }
    }

    fn live(&self) -> bool {
        self.sink.display == Display::Live
    }

    fn guttered(&self) -> bool {
        matches!(self.sink.display, Display::Live | Display::Log)
    }
}

/// Remembers SGR sequences since the last reset so colours that span several lines
/// survive the gutter in between.
#[derive(Default)]
struct SgrState(VecDeque<Vec<u8>>);

impl SgrState {
    fn scan(&mut self, bytes: &[u8]) {
        let mut i = 0;
        while let Some(off) = bytes[i..].windows(2).position(|w| w == b"\x1b[") {
            let start = i + off;
            let body = start + 2;
            let Some(len) = bytes[body..].iter().position(|b| (0x40..=0x7e).contains(b)) else {
                return;
            };
            let end = body + len;
            if bytes[end] == b'm' {
                let params = &bytes[body..end];
                let reset = params.is_empty() || params == b"0" || params == b"00";
                if reset || params.starts_with(b"0;") {
                    self.0.clear();
                }
                if !reset {
                    if self.0.len() == 16 {
                        self.0.pop_front();
                    }
                    self.0.push_back(bytes[start..=end].to_vec());
                }
            }
            i = end + 1;
        }
    }

    fn is_active(&self) -> bool {
        !self.0.is_empty()
    }

    fn write_to(&self, out: &mut Vec<u8>) {
        for seq in &self.0 {
            out.extend_from_slice(seq);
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

    /// Gutter plus the buffered part of the current line.
    fn push_line_start(&self, i: usize, delta_ms: f64, out: &mut Vec<u8>) {
        out.extend_from_slice(self.style.first(delta_ms).as_bytes());
        if self.style.color {
            self.lanes[i].sgr.write_to(out);
        }
        out.extend_from_slice(&self.lanes[i].line);
    }

    /// Stop buffering the current line and write what is there.
    fn start_streaming(&mut self, i: usize, now_ms: f64, out: &mut Vec<u8>) {
        self.claim_row(i, out);
        self.push_line_start(i, self.rec.since_last(now_ms), out);
        let lane = &mut self.lanes[i];
        let line = std::mem::take(&mut lane.line);
        lane.sgr.scan(&line);
        lane.streaming = true;
        lane.shown = false;
        if lane.live() {
            self.occupied = Some(i);
        }
    }

    fn content(&mut self, i: usize, run: &[u8], now_ms: f64, out: &mut Vec<u8>) {
        if self.lanes[i].pending_cr {
            // A lone `\r`: the line is being overwritten.
            let lane = &mut self.lanes[i];
            lane.pending_cr = false;
            lane.redraws = lane.redraws.saturating_add(1);
            lane.line.clear();
            lane.text.clear();
            if lane.streaming {
                out.extend_from_slice(b"\r\n");
                lane.streaming = false;
                if self.occupied == Some(i) {
                    self.occupied = None;
                }
            }
        }
        let lane = &mut self.lanes[i];
        lane.content_ms = now_ms;
        let room = MAX_TEXT_BYTES.saturating_sub(lane.text.len());
        lane.text.extend_from_slice(&run[..run.len().min(room)]);
        if !lane.guttered() {
            return;
        }
        if lane.streaming {
            lane.sgr.scan(run);
            out.extend_from_slice(run);
            return;
        }
        lane.line.extend_from_slice(run);
        if lane.line.len() > MAX_BUFFERED_LINE {
            self.start_streaming(i, now_ms, out);
        }
    }

    fn end_line(&mut self, i: usize, now_ms: f64, newline: &[u8], out: &mut Vec<u8>) {
        let lane = &mut self.lanes[i];
        let text = String::from_utf8_lossy(&lane.text).into_owned();
        let ts = if lane.text.is_empty() { now_ms } else { lane.content_ms };
        let redraws = lane.redraws;
        let (delta, _) = self.rec.push(lane.kind, ts, &text, redraws);

        if self.lanes[i].guttered() {
            if !self.lanes[i].streaming {
                self.claim_row(i, out);
                self.push_line_start(i, delta, out);
                let lane = &mut self.lanes[i];
                let line = std::mem::take(&mut lane.line);
                lane.sgr.scan(&line);
            }
            if self.style.color && self.lanes[i].sgr.is_active() {
                out.extend_from_slice(b"\x1b[0m");
            }
            out.extend_from_slice(newline);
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
        let text = String::from_utf8_lossy(&lane.line);
        let width = strip_ansi(&text, MAX_BUFFERED_LINE).width();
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
            let plain = strip_ansi(&String::from_utf8_lossy(&self.lanes[i].line), 1000);
            let room = usize::from(self.cols.saturating_sub(GUTTER_WIDTH + 1));
            out.extend_from_slice(self.style.first(delta).as_bytes());
            out.extend_from_slice(truncate_display_width(&plain, room).as_bytes());
        } else {
            self.push_line_start(i, delta, out);
            if self.style.color {
                out.extend_from_slice(b"\x1b[0m");
            }
        }
        self.lanes[i].shown = true;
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
        self.lanes[i].last_byte = last;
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
                // Only worth drawing if this is not just the first half of a CRLF.
                if rest.get(1) != Some(&b'\n') {
                    self.show_partial(i, now_ms, &mut out);
                }
            }
            rest = &rest[1..];
        }
        self.lanes[i].sink.write(&out);
    }

    fn on_tick(&mut self, now_ms: f64, active: &dyn Fn() -> String) {
        let quiet = now_ms - self.last_output_ms;
        if quiet < PARTIAL_AFTER_MS {
            return;
        }
        for i in 0..2 {
            if !self.lanes[i].line.is_empty() && !self.lanes[i].shown && self.occupied.is_none() {
                let mut out = Vec::new();
                self.show_partial(i, now_ms, &mut out);
                self.lanes[i].sink.write(&out);
            }
        }
        if quiet < STATUS_AFTER_MS {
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
            let lane = &mut self.lanes[i];
            if lane.sink.display == Display::Raw && lane.sink.is_terminal && lane.last_byte != b'\n'
            {
                out.extend_from_slice(b"\x1b[0m\n");
            }
            lane.sink.write(&out);
        }
    }

    fn resize(&mut self, cols: u16, _rows: u16) {
        self.cols = cols.max(20);
    }

    fn take_output(&mut self) -> RecordedOutput {
        self.rec.take()
    }
}

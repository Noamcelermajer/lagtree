//! Output handling for PTY/ConPTY mode.
//!
//! The child believes it owns a terminal that is a little narrower than the real
//! one. Its output is fed into a terminal emulator, and every row of that emulated
//! screen is mirrored into the user's terminal behind a timing gutter. Because only
//! rows that changed are repainted, `\r` progress bars, multi-line spinners and
//! colours work as usual. Full-screen programs (alternate screen) bypass all of
//! this and talk to the real terminal directly.
//!
//! Rows are addressed by an absolute number: row `r` of the emulated screen is
//! `base + r`, and `base` grows whenever a row scrolls off the top.

use std::collections::VecDeque;
use std::num::NonZeroU16;

use super::ansi::{strip_ansi, truncate_display_width};
use super::gutter::{GutterStyle, GUTTER_WIDTH};
use super::recorder::{LineId, Recorder};
use super::{inner_cols, Display, OutputHandler, RecordedOutput, Sink};
use crate::model::{RunOptions, StreamKind};

/// A row that was erased and refilled within this time is the same line being
/// redrawn (one frame of a spinner), not a new line.
const REDRAW_WINDOW_MS: f64 = 250.0;
/// Programs clearing the screen more often than this are drawing frames.
const CLEAR_INTERVAL_MS: f64 = 1000.0;
/// Silence before the live status appears.
const STATUS_AFTER_MS: f64 = 400.0;

#[derive(Debug, Default, Clone)]
struct Row {
    plain: String,
    ansi: String,
    width: u16,
    /// When the content last changed.
    changed_ms: f64,
    /// The line was completed and recorded.
    committed: bool,
    /// Continuation of the row above, which wrapped at the edge.
    cont: bool,
    line: Option<LineId>,
    delta_ms: f64,
    redraws: u32,
    blanked_ms: Option<f64>,
    /// When the cursor moved below this row while it was blank.
    passed_ms: Option<f64>,
    /// The user's terminal does not show the current content yet.
    dirty: bool,
    /// Text that was last written in `Display::Log`.
    printed: Option<String>,
}

impl Row {
    fn is_blank(&self) -> bool {
        self.ansi.is_empty()
    }
}

struct RowContent {
    plain: String,
    ansi: String,
    width: u16,
}

struct ScrolledRow {
    content: RowContent,
    wraps: bool,
}

/// Collects what the emulator reports while it processes bytes.
#[derive(Default)]
struct Hooks {
    scrolled: Vec<ScrolledRow>,
    replies: Vec<u8>,
}

impl vt100::Callbacks for Hooks {
    fn on_scroll(&mut self, contents: vt100::capture::RowContents<'_>, alternate_screen: bool) {
        if alternate_screen {
            return;
        }
        let mut state = vt100::capture::BasicFormattedCaptureState::new();
        let mut ansi = String::new();
        let _ = contents.write_formatted_basic(&mut ansi, &mut state);
        // Writing the same row again starts with a newline unless the row wrapped.
        let mut probe = String::new();
        let _ = contents.write_formatted_basic(&mut probe, &mut state);
        let wraps = !probe.starts_with('\n');
        let plain: String = vt100::capture::basic_formatted_to_plain(&ansi).collect();
        let width = unicode_width::UnicodeWidthStr::width(plain.as_str()) as u16;
        self.scrolled.push(ScrolledRow { content: RowContent { plain, ansi, width }, wraps });
    }

    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        i1: Option<u8>,
        _i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        let first = params.first().and_then(|p| p.first()).copied().unwrap_or(0);
        match (i1, c, first) {
            (None, 'n', 5) => self.replies.extend_from_slice(b"\x1b[0n"),
            (None, 'n', 6) => {
                let (row, col) = screen.cursor_position();
                self.replies.extend_from_slice(format!("\x1b[{};{}R", row + 1, col + 1).as_bytes());
            }
            (None, 'c', 0) => self.replies.extend_from_slice(b"\x1b[?1;2c"),
            _ => {}
        }
    }
}

/// What a single input byte meant.
enum Step {
    /// Ordinary output byte.
    Pass,
    /// Part of an escape sequence that is not complete yet.
    Hold,
    /// An escape sequence just ended.
    Seq(Seq),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Seq {
    Other,
    AltEnter,
    AltLeave,
    /// Erase below the cursor; clears the screen when the cursor is at the top left.
    EraseBelow,
    EraseAll,
    /// Windows' private win32-input-mode toggle, never forwarded.
    Win32Input,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum ScanState {
    #[default]
    Ground,
    Esc,
    Csi,
    /// OSC/DCS/APC payload; the flag is true right after an ESC.
    Str(bool),
}

/// Finds the few escape sequences that need special treatment, across chunk borders.
#[derive(Default)]
struct Scanner {
    state: ScanState,
    seq: Vec<u8>,
    /// A sequence that can move the cursor to another row was seen.
    jumped: bool,
}

impl Scanner {
    fn step(&mut self, b: u8) -> Step {
        match self.state {
            ScanState::Ground => {
                if b == 0x1b {
                    self.seq.clear();
                    self.seq.push(b);
                    self.state = ScanState::Esc;
                    Step::Hold
                } else {
                    Step::Pass
                }
            }
            ScanState::Esc => {
                self.seq.push(b);
                match b {
                    b'[' => {
                        self.state = ScanState::Csi;
                        Step::Hold
                    }
                    b']' | b'P' | b'X' | b'^' | b'_' => {
                        self.state = ScanState::Str(false);
                        Step::Seq(Seq::Other)
                    }
                    0x20..=0x2f => Step::Hold,
                    0x1b => {
                        self.seq.pop();
                        Step::Hold
                    }
                    _ => {
                        self.state = ScanState::Ground;
                        if matches!(b, b'8' | b'M' | b'D' | b'E' | b'c') {
                            self.jumped = true;
                        }
                        Step::Seq(if b == b'c' { Seq::EraseAll } else { Seq::Other })
                    }
                }
            }
            ScanState::Csi => match b {
                0x40..=0x7e => {
                    self.seq.push(b);
                    self.state = ScanState::Ground;
                    Step::Seq(self.classify_csi(b))
                }
                0x1b => {
                    self.seq.clear();
                    self.seq.push(b);
                    self.state = ScanState::Esc;
                    Step::Hold
                }
                // Cancel, or a sequence too long to be real.
                0x18 | 0x1a => {
                    self.state = ScanState::Ground;
                    Step::Pass
                }
                _ => {
                    self.seq.push(b);
                    if self.seq.len() > 256 {
                        self.state = ScanState::Ground;
                        return Step::Seq(Seq::Other);
                    }
                    Step::Hold
                }
            },
            ScanState::Str(esc) => {
                self.state = match b {
                    0x07 | 0x18 | 0x1a => ScanState::Ground,
                    b'\\' if esc => ScanState::Ground,
                    _ => ScanState::Str(b == 0x1b),
                };
                Step::Pass
            }
        }
    }

    fn classify_csi(&mut self, last: u8) -> Seq {
        let body = &self.seq[2..self.seq.len() - 1];
        if matches!(last, b'h' | b'l') {
            if let Some(modes) = body.strip_prefix(b"?") {
                let has = |want: &[u8]| modes.split(|&c| c == b';').any(|m| m == want);
                if has(b"1049") || has(b"1047") || has(b"47") {
                    return if last == b'h' { Seq::AltEnter } else { Seq::AltLeave };
                }
                if has(b"9001") {
                    return Seq::Win32Input;
                }
                if has(b"6") {
                    self.jumped = true;
                }
            }
            return Seq::Other;
        }
        if !matches!(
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
        ) {
            self.jumped = true;
        }
        match (last, body) {
            (b'J', b"" | b"0") => Seq::EraseBelow,
            (b'J', b"2" | b"3") => Seq::EraseAll,
            _ => Seq::Other,
        }
    }
}

/// Terminal modes that have to be mirrored into the user's terminal.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Modes {
    hide_cursor: bool,
    app_keypad: bool,
    app_cursor: bool,
    bracketed_paste: bool,
    mouse: vt100::MouseProtocolMode,
    mouse_encoding: vt100::MouseProtocolEncoding,
}

impl Modes {
    const DEFAULT: Modes = Modes {
        hide_cursor: false,
        app_keypad: false,
        app_cursor: false,
        bracketed_paste: false,
        mouse: vt100::MouseProtocolMode::None,
        mouse_encoding: vt100::MouseProtocolEncoding::Default,
    };

    fn of(screen: &vt100::Screen) -> Self {
        Self {
            hide_cursor: screen.hide_cursor(),
            app_keypad: screen.application_keypad(),
            app_cursor: screen.application_cursor(),
            bracketed_paste: screen.bracketed_paste(),
            mouse: screen.mouse_protocol_mode(),
            mouse_encoding: screen.mouse_protocol_encoding(),
        }
    }

    /// Escape codes that turn `self` into `to`.
    fn transition(&self, to: &Modes, out: &mut String) {
        use vt100::{MouseProtocolEncoding as Enc, MouseProtocolMode as Mouse};
        let hl = |on: bool| if on { 'h' } else { 'l' };
        if self.hide_cursor != to.hide_cursor {
            out.push_str(&format!("\x1b[?25{}", hl(!to.hide_cursor)));
        }
        if self.app_keypad != to.app_keypad {
            out.push_str(if to.app_keypad { "\x1b=" } else { "\x1b>" });
        }
        if self.app_cursor != to.app_cursor {
            out.push_str(&format!("\x1b[?1{}", hl(to.app_cursor)));
        }
        if self.bracketed_paste != to.bracketed_paste {
            out.push_str(&format!("\x1b[?2004{}", hl(to.bracketed_paste)));
        }
        if self.mouse != to.mouse {
            let code = |m: Mouse| match m {
                Mouse::None => None,
                Mouse::Press => Some(9),
                Mouse::PressRelease => Some(1000),
                Mouse::ButtonMotion => Some(1002),
                Mouse::AnyMotion => Some(1003),
            };
            if let Some(c) = code(self.mouse) {
                out.push_str(&format!("\x1b[?{c}l"));
            }
            if let Some(c) = code(to.mouse) {
                out.push_str(&format!("\x1b[?{c}h"));
            }
        }
        if self.mouse_encoding != to.mouse_encoding {
            let code = |e: Enc| match e {
                Enc::Default => None,
                Enc::Utf8 => Some(1005),
                Enc::Sgr => Some(1006),
            };
            if let Some(c) = code(self.mouse_encoding) {
                out.push_str(&format!("\x1b[?{c}l"));
            }
            if let Some(c) = code(to.mouse_encoding) {
                out.push_str(&format!("\x1b[?{c}h"));
            }
        }
    }
}

pub(crate) struct PtyTracker {
    sink: Sink,
    style: GutterStyle,
    rec: Recorder,
    parser: vt100::Parser<Hooks>,
    scanner: Scanner,
    rows: VecDeque<Row>,
    /// Absolute number of the first emulated row.
    base: u64,
    /// The last row that scrolled off wrapped into the current first row.
    above_wraps: bool,
    last_line: Option<LineId>,
    /// Absolute row of the emulated cursor after the previous sync.
    cursor_abs: u64,
    cols: u16,

    /// Absolute row the user's cursor is on, and the lowest row that exists there.
    outer_row: u64,
    outer_max: u64,
    /// Rows above this one may have been reflowed by a resize and are left alone.
    outer_floor: u64,
    modes: Modes,
    alt: bool,
    status_row: Option<u64>,
    last_output_ms: f64,
    last_clear_ms: f64,
    /// Last byte of raw passthrough output, to know whether a newline is missing.
    last_raw: u8,
}

impl PtyTracker {
    pub fn new(opts: &RunOptions, sink: Sink) -> Self {
        let cols = inner_cols(opts, opts.term_cols);
        let rows = opts.term_rows.max(5);
        let parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(rows).unwrap_or(NonZeroU16::MIN),
            NonZeroU16::new(cols).unwrap_or(NonZeroU16::MIN),
            0,
            Hooks::default(),
        );
        Self {
            sink,
            style: GutterStyle {
                color: opts.color,
                ascii: opts.ascii,
                amber_ms: opts.amber_ms,
                red_ms: opts.red_ms,
            },
            rec: Recorder::new(opts.max_recorded_lines),
            parser,
            scanner: Scanner::default(),
            rows: (0..rows).map(|_| Row::default()).collect(),
            base: 0,
            above_wraps: false,
            last_line: None,
            cursor_abs: 0,
            cols,
            outer_row: 0,
            outer_max: 0,
            outer_floor: 0,
            modes: Modes::DEFAULT,
            alt: false,
            status_row: None,
            last_output_ms: 0.0,
            last_clear_ms: f64::NEG_INFINITY,
            last_raw: b'\n',
        }
    }

    /// Bytes currently go to the user's terminal unmodified.
    fn is_raw(&self) -> bool {
        self.sink.display == Display::Raw || (self.alt && self.sink.display == Display::Live)
    }

    fn write_raw(&mut self, bytes: &[u8]) {
        if let Some(&b) = bytes.last() {
            self.last_raw = b;
            self.sink.write(bytes);
        }
    }

    /// Bring recorded rows and the user's terminal in line with the emulated screen.
    fn sync(&mut self, now_ms: f64) {
        if self.alt {
            return;
        }
        let mut out = String::new();
        let jumped = std::mem::take(&mut self.scanner.jumped);

        // A status line occupies an empty row; make sure it is painted over.
        if let Some(abs) = self.status_row.take() {
            if let Some(row) =
                abs.checked_sub(self.base).and_then(|i| self.rows.get_mut(i as usize))
            {
                row.dirty = true;
            }
        }

        let scrolled = std::mem::take(&mut self.parser.callbacks_mut().scrolled);
        for s in scrolled {
            let mut row = self.rows.pop_front().unwrap_or_default();
            self.rows.push_back(Row::default());
            // The two capture formats differ in escape codes, so compare the text.
            if row.plain != s.content.plain {
                self.set_content(&mut row, s.content, now_ms);
            }
            let cont = self.above_wraps;
            self.commit(&mut row, cont, s.wraps, now_ms, &mut out);
            self.finish_log_row(&row, &mut out);
            self.paint(self.base, &mut row, &mut out);
            self.above_wraps = s.wraps;
            self.base += 1;
        }

        let cursor_row = self.parser.screen().cursor_position().0;
        let from = if jumped { 0 } else { self.cursor_abs.saturating_sub(self.base) as u16 };
        let to = if jumped { self.rows.len() as u16 } else { cursor_row + 1 };
        for r in from..to.min(self.rows.len() as u16) {
            let content = extract_row(self.parser.screen(), r, self.cols);
            if content.ansi != self.rows[r as usize].ansi {
                let mut row = std::mem::take(&mut self.rows[r as usize]);
                self.set_content(&mut row, content, now_ms);
                self.rows[r as usize] = row;
            }
        }

        // Every row above the cursor is a completed line. Blank rows have to wait for
        // text below them: ConPTY moves the cursor across empty rows when it repaints.
        for (r, row) in self.rows.iter_mut().enumerate() {
            row.passed_ms = match row.passed_ms {
                _ if r >= usize::from(cursor_row) => None,
                None => Some(now_ms),
                seen => seen,
            };
        }
        let completed = (0..usize::from(cursor_row).min(self.rows.len()))
            .rfind(|&r| !self.rows[r].is_blank())
            .map_or(0, |r| r as u16 + 1);
        self.commit_rows(0, completed, now_ms, &mut out);
        self.cursor_abs = self.base + u64::from(cursor_row);

        if self.sink.display == Display::Live {
            for r in 0..self.rows.len() {
                if self.rows[r].dirty {
                    let mut row = std::mem::take(&mut self.rows[r]);
                    self.paint(self.base + r as u64, &mut row, &mut out);
                    self.rows[r] = row;
                }
            }
            self.place_cursor(&mut out);
        }
        self.sink.write(out.as_bytes());
    }

    fn set_content(&mut self, row: &mut Row, content: RowContent, now_ms: f64) {
        let blank = content.ansi.is_empty();
        if row.committed {
            let refilled_late =
                row.blanked_ms.is_some_and(|t| now_ms - t > REDRAW_WINDOW_MS) && !blank;
            if refilled_late {
                // The old line was erased a while ago, this is a new one.
                *row = Row::default();
            } else if let (Some(id), false, false) = (row.line, row.cont, blank) {
                self.rec.update(id, &content.plain);
            }
        } else if !row.is_blank() && !content.plain.starts_with(row.plain.trim_end()) {
            row.redraws = row.redraws.saturating_add(1);
        }
        row.blanked_ms = if blank { row.blanked_ms.or(Some(now_ms)) } else { None };
        row.plain = content.plain;
        row.ansi = content.ansi;
        row.width = content.width;
        row.changed_ms = now_ms;
        row.dirty = true;
    }

    fn commit_rows(&mut self, from: u16, to: u16, now_ms: f64, out: &mut String) {
        for r in from..to.min(self.rows.len() as u16) {
            if self.rows[r as usize].committed {
                continue;
            }
            let cont =
                if r == 0 { self.above_wraps } else { self.parser.screen().row_wrapped(r - 1) };
            let wraps = self.parser.screen().row_wrapped(r);
            let mut row = std::mem::take(&mut self.rows[r as usize]);
            self.commit(&mut row, cont, wraps, now_ms, out);
            self.rows[r as usize] = row;
        }
    }

    /// Record a completed row.
    fn commit(&mut self, row: &mut Row, cont: bool, wraps: bool, now_ms: f64, out: &mut String) {
        if row.committed {
            return;
        }
        row.committed = true;
        row.cont = cont && self.last_line.is_some();
        if row.cont {
            row.line = self.last_line;
            if let Some(id) = self.last_line {
                self.rec.append(id, &row.plain);
            }
        } else {
            // The line is as old as its last change, not as the newline after it.
            let ts = if row.is_blank() { row.passed_ms.unwrap_or(now_ms) } else { row.changed_ms };
            let (delta, id) = self.rec.push(StreamKind::Pty, ts, &row.plain, row.redraws);
            row.delta_ms = delta;
            row.line = id;
            self.last_line = id;
        }
        row.dirty = true;
        if self.sink.display == Display::Log {
            if !row.cont {
                out.push_str(&self.style.first(row.delta_ms));
            }
            self.push_text(row, out);
            if !wraps {
                out.push('\n');
            }
            row.printed = Some(row.plain.clone());
        }
    }

    /// Append-only output cannot repaint, so print the final state of changed rows.
    fn finish_log_row(&mut self, row: &Row, out: &mut String) {
        if self.sink.display != Display::Log || row.cont || row.is_blank() {
            return;
        }
        if row.printed.as_ref().is_some_and(|p| *p != row.plain) {
            out.push_str(&self.style.first(row.delta_ms));
            self.push_text(row, out);
            out.push('\n');
        }
    }

    fn push_text(&self, row: &Row, out: &mut String) {
        if self.style.color {
            out.push_str(&row.ansi);
            if row.ansi.contains('\x1b') {
                out.push_str("\x1b[0m");
            }
        } else {
            out.push_str(&row.plain);
        }
    }

    /// Repaint one row in the user's terminal.
    fn paint(&mut self, abs: u64, row: &mut Row, out: &mut String) {
        if !row.dirty {
            return;
        }
        row.dirty = false;
        if self.sink.display != Display::Live || abs < self.outer_floor {
            return;
        }
        self.move_to(abs, out);
        out.push('\r');
        if row.is_blank() && !row.committed {
            out.push_str("\x1b[K");
            return;
        }
        if row.cont {
            out.push_str(&self.style.continuation());
        } else if row.committed {
            out.push_str(&self.style.first(row.delta_ms));
        } else {
            out.push_str(&self.style.first(self.rec.since_last(row.changed_ms)));
        }
        self.push_text(row, out);
        // With the cursor parked behind a full row, erasing would eat its last cell.
        if row.width < self.cols {
            out.push_str("\x1b[K");
        }
    }

    /// Move the user's cursor to an absolute row, creating rows at the bottom if needed.
    fn move_to(&mut self, abs: u64, out: &mut String) {
        if abs < self.outer_row {
            out.push_str(&format!("\x1b[{}A", self.outer_row - abs));
        } else if abs > self.outer_row {
            let existing = abs.min(self.outer_max) - self.outer_row.min(self.outer_max);
            if existing > 0 {
                out.push_str(&format!("\x1b[{existing}B"));
            }
            for _ in self.outer_max..abs {
                out.push_str("\r\n");
            }
            self.outer_max = self.outer_max.max(abs);
        }
        self.outer_row = abs;
    }

    fn place_cursor(&mut self, out: &mut String) {
        let (row, col) = self.parser.screen().cursor_position();
        let abs = self.base + u64::from(row);
        if abs < self.outer_floor {
            return;
        }
        self.move_to(abs, out);
        out.push_str(&format!("\x1b[{}G", GUTTER_WIDTH + col.min(self.cols - 1) + 1));
        let want = Modes::of(self.parser.screen());
        self.modes.transition(&want, out);
        self.modes = want;
    }

    /// The child is about to clear the screen. Keep what it printed so far and
    /// continue below it, unless it clears constantly to draw frames.
    fn before_clear(&mut self, now_ms: f64) {
        self.sync(now_ms);
        let Some(last) = self.rows.iter().rposition(|r| !r.is_blank()) else {
            return;
        };
        let frames = now_ms - self.last_clear_ms < CLEAR_INTERVAL_MS;
        self.last_clear_ms = now_ms;
        if frames {
            return;
        }
        let mut out = String::new();
        self.commit_rows(0, last as u16 + 1, now_ms, &mut out);
        for r in 0..=last {
            let mut row = std::mem::take(&mut self.rows[r]);
            self.finish_log_row(&row, &mut out);
            self.paint(self.base + r as u64, &mut row, &mut out);
        }
        for row in &mut self.rows {
            *row = Row::default();
        }
        self.base += last as u64 + 1;
        self.above_wraps = false;
        self.outer_floor = self.outer_floor.max(self.base);
        // The emulated cursor is back at the top once the clear was processed.
        self.cursor_abs = self.base;
        self.scanner.jumped = true;
        self.sink.write(out.as_bytes());
    }

    fn enter_alt(&mut self) {
        self.alt = true;
        if self.sink.display == Display::Live {
            self.sink.write(b"\x1b[?1049h");
        }
    }

    fn leave_alt(&mut self) {
        self.alt = false;
        if self.sink.display == Display::Live {
            self.sink.write(b"\x1b[0m\x1b[?1049l");
            // Raw passthrough already switched the modes of the real terminal.
            self.modes = Modes::of(self.parser.screen());
        }
    }
}

impl OutputHandler for PtyTracker {
    fn on_bytes(&mut self, _stream: StreamKind, now_ms: f64, chunk: &[u8]) {
        self.last_output_ms = now_ms;
        let mut raw: Vec<u8> = Vec::new();
        // Start of the bytes the emulator has not seen yet.
        let mut fed = 0usize;

        for (i, &b) in chunk.iter().enumerate() {
            let seq = match self.scanner.step(b) {
                Step::Hold => continue,
                Step::Pass => {
                    if self.is_raw() {
                        raw.push(b);
                    }
                    continue;
                }
                Step::Seq(seq) => seq,
            };
            let start = (i + 1).saturating_sub(self.scanner.seq.len()).max(fed);
            match seq {
                Seq::AltEnter if !self.alt => {
                    self.parser.process(&chunk[fed..start]);
                    self.sync(now_ms);
                    self.parser.process(&chunk[start..=i]);
                    fed = i + 1;
                    if self.sink.display == Display::Raw {
                        raw.extend_from_slice(&self.scanner.seq);
                        self.alt = true;
                    } else {
                        self.enter_alt();
                    }
                }
                Seq::AltLeave if self.alt => {
                    self.parser.process(&chunk[fed..=i]);
                    fed = i + 1;
                    if self.sink.display == Display::Raw {
                        raw.extend_from_slice(&self.scanner.seq);
                        self.alt = false;
                    } else {
                        let pending = std::mem::take(&mut raw);
                        self.write_raw(&pending);
                        self.leave_alt();
                    }
                }
                Seq::EraseAll | Seq::EraseBelow if !self.alt => {
                    self.parser.process(&chunk[fed..start]);
                    fed = start;
                    if seq == Seq::EraseAll || self.parser.screen().cursor_position() == (0, 0) {
                        self.before_clear(now_ms);
                    }
                    if self.is_raw() {
                        raw.extend_from_slice(&self.scanner.seq);
                    }
                }
                Seq::Win32Input => {}
                _ => {
                    if self.is_raw() {
                        raw.extend_from_slice(&self.scanner.seq);
                    }
                }
            }
        }

        self.parser.process(&chunk[fed..]);
        self.write_raw(&raw);
        self.sync(now_ms);
    }

    fn on_tick(&mut self, now_ms: f64, active: &dyn Fn() -> String) {
        if self.sink.display != Display::Live
            || self.alt
            || now_ms - self.last_output_ms < STATUS_AFTER_MS
        {
            return;
        }
        let abs = self.cursor_abs;
        let Some(row) = abs.checked_sub(self.base).and_then(|i| self.rows.get(i as usize)) else {
            return;
        };
        if row.committed || abs < self.outer_floor {
            return;
        }
        let blank = row.is_blank();
        let mut out = String::new();
        self.move_to(abs, &mut out);
        out.push('\r');
        out.push_str(&self.style.first(self.rec.since_last(now_ms)));
        if blank {
            let dots = if self.style.ascii { "..." } else { "⋯" };
            let what = strip_ansi(&active(), 200);
            let text = if what.is_empty() { dots.to_string() } else { format!("{dots} {what}") };
            let text = truncate_display_width(&text, usize::from(self.cols).saturating_sub(1));
            out.push_str(&self.style.dim(&text));
            out.push_str("\x1b[K");
            self.status_row = Some(abs);
        }
        self.place_cursor(&mut out);
        self.sink.write(out.as_bytes());
    }

    fn finish(&mut self, now_ms: f64) {
        if self.alt {
            self.leave_alt();
        }
        self.sync(now_ms);
        let mut out = String::new();
        let last = self.rows.iter().rposition(|r| !r.is_blank());
        if let Some(last) = last {
            self.commit_rows(0, last as u16 + 1, now_ms, &mut out);
            for r in 0..=last {
                let mut row = std::mem::take(&mut self.rows[r]);
                self.finish_log_row(&row, &mut out);
                self.paint(self.base + r as u64, &mut row, &mut out);
                self.rows[r] = row;
            }
        }
        match self.sink.display {
            Display::Live => {
                // Leave the cursor at the start of the first free row.
                let end = self.base + last.map_or(0, |l| l as u64 + 1);
                self.move_to(end.max(self.outer_floor), &mut out);
                out.push('\r');
                self.modes.transition(&Modes::DEFAULT, &mut out);
                self.modes = Modes::DEFAULT;
            }
            Display::Raw => {
                Modes::of(self.parser.screen()).transition(&Modes::DEFAULT, &mut out);
                if self.sink.is_terminal && self.last_raw != b'\n' {
                    out.push_str("\x1b[0m\r\n");
                }
            }
            Display::Log | Display::Hidden => {}
        }
        self.sink.write(out.as_bytes());
    }

    fn take_replies(&mut self) -> Vec<u8> {
        let replies = std::mem::take(&mut self.parser.callbacks_mut().replies);
        if self.is_raw() && self.sink.is_terminal {
            // The real terminal saw the query and answers it itself.
            return Vec::new();
        }
        replies
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        let gutter = matches!(self.sink.display, Display::Live | Display::Log);
        self.cols = if gutter { cols.saturating_sub(GUTTER_WIDTH) } else { cols }.max(20);
        let rows = rows.max(5);
        self.parser.set_size(
            NonZeroU16::new(rows).unwrap_or(NonZeroU16::MIN),
            NonZeroU16::new(self.cols).unwrap_or(NonZeroU16::MIN),
        );
        let gone = std::mem::take(&mut self.parser.callbacks_mut().scrolled);
        for s in gone {
            self.rows.pop_front();
            self.above_wraps = s.wraps;
            self.base += 1;
        }
        self.rows.resize_with(usize::from(rows), Row::default);
        if self.alt {
            return;
        }
        // The terminal may have reflowed what is already there: adopt the current
        // content without repainting it and only touch rows from the cursor down.
        for r in 0..rows {
            let content = extract_row(self.parser.screen(), r, self.cols);
            let row = &mut self.rows[usize::from(r)];
            row.plain = content.plain;
            row.ansi = content.ansi;
            row.width = content.width;
            row.dirty = false;
        }
        self.cursor_abs = self.base + u64::from(self.parser.screen().cursor_position().0);
        self.outer_row = self.cursor_abs;
        self.outer_max = self.cursor_abs;
        self.outer_floor = self.cursor_abs;
        self.scanner.jumped = true;
    }

    fn take_output(&mut self) -> RecordedOutput {
        self.rec.take()
    }
}

/// Convert one emulated row into text, trimming unstyled blanks at the end.
fn extract_row(screen: &vt100::Screen, row: u16, cols: u16) -> RowContent {
    let wraps = screen.row_wrapped(row);
    let mut plain = String::new();
    let mut ansi = String::new();
    let mut current = String::new();
    let mut width = 0u16;
    // Lengths up to the last cell that is actually visible.
    let (mut keep_plain, mut keep_ansi, mut keep_width) = (0, 0, 0);

    for col in 0..cols {
        let Some(cell) = screen.cell(row, col) else { break };
        if cell.is_wide_continuation() {
            width += 1;
            keep_width = width;
            continue;
        }
        let sgr = cell_sgr(cell);
        if sgr != current {
            ansi.push_str("\x1b[0");
            ansi.push_str(&sgr);
            ansi.push('m');
            current = sgr;
        }
        let text = if cell.has_contents() { cell.contents() } else { " " };
        plain.push_str(text);
        ansi.push_str(text);
        width += 1;
        let visible = text != " "
            || cell.bgcolor() != vt100::Color::Default
            || cell.underline()
            || cell.inverse();
        if visible || (wraps && cell.has_contents()) {
            keep_plain = plain.len();
            keep_ansi = ansi.len();
            keep_width = width;
        }
    }
    plain.truncate(keep_plain);
    ansi.truncate(keep_ansi);
    RowContent { plain, ansi, width: keep_width }
}

/// SGR parameters of a cell, each with a leading `;`. Empty for an unstyled cell.
fn cell_sgr(cell: &vt100::Cell) -> String {
    let mut s = String::new();
    for (on, code) in [
        (cell.bold(), ";1"),
        (cell.dim(), ";2"),
        (cell.italic(), ";3"),
        (cell.underline(), ";4"),
        (cell.inverse(), ";7"),
    ] {
        if on {
            s.push_str(code);
        }
    }
    let mut color = |c: vt100::Color, base: u16| match c {
        vt100::Color::Default => {}
        vt100::Color::Idx(i) if i < 8 => s.push_str(&format!(";{}", base + u16::from(i))),
        vt100::Color::Idx(i) if i < 16 => s.push_str(&format!(";{}", base + 52 + u16::from(i))),
        vt100::Color::Idx(i) => s.push_str(&format!(";{};5;{i}", base + 8)),
        vt100::Color::Rgb(r, g, b) => s.push_str(&format!(";{};2;{r};{g};{b}", base + 8)),
    };
    color(cell.fgcolor(), 30);
    color(cell.bgcolor(), 40);
    s
}

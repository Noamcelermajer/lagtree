//! Output handling for PTY/ConPTY mode.
//!
//! The child believes it owns a terminal that is a little narrower than the real
//! one. Its output is fed into a terminal emulator, and every row of that emulated
//! screen is mirrored into the user's terminal behind a timing gutter. Because only
//! rows that changed are repainted, `\r` progress bars, multi-line spinners and
//! colours work as usual. Full-screen programs (alternate screen) bypass all of
//! this and talk to the real terminal directly, only their rows are ended for them
//! where the narrower terminal ends.
//!
//! Rows are addressed by an absolute number: row `r` of the emulated screen is
//! `base + r`, and `base` grows whenever a row scrolls off the top.

mod leftovers;
mod relayout;

use std::collections::VecDeque;
use std::fmt;
use std::num::NonZeroU16;

use unicode_width::UnicodeWidthChar;

use self::leftovers::Leftovers;
use self::relayout::{count_known, KnownLine};
use super::ansi::{complete_utf8_len, strip_ansi, truncate_display_width};
use super::gutter::{GutterStyle, GUTTER_WIDTH};
use super::recorder::{LineId, Recorder};
use super::scanner::{Scanner, Seq, Step};
use super::{inner_cols, Display, OutputHandler, RecordedOutput, Sink};
use crate::model::{RunOptions, StreamKind};

/// A row that was erased and refilled within this time is the same line being
/// redrawn (one frame of a spinner), not a new line.
const REDRAW_WINDOW_MS: f64 = 250.0;
/// Programs clearing the screen more often than this are drawing frames.
const CLEAR_INTERVAL_MS: f64 = 1000.0;
/// Silence before the live status appears.
const STATUS_AFTER_MS: f64 = 400.0;
/// A repaint of the whole screen that is not continued after this time is over.
const REPAINT_TIMEOUT_MS: f64 = 30.0;
/// Even one that does not pause is over by then.
const REPAINT_MAX_MS: f64 = 300.0;
/// ConPTY has not reacted to a resize after this time, so it is not going to.
const RESIZE_TIMEOUT_MS: f64 = 1000.0;
/// ConPTY has shown one or two lines again that were gone, this leaves some room.
const GONE_LINES: usize = 16;
/// More than enough of a wrapped line to fill the recorded text.
const MAX_WRAPPED_TEXT: usize = 4096;
/// A painted row must not wrap, or all positions below it would be wrong. It could in a
/// terminal that was made narrower a moment ago, or that shows some characters wider than
/// the emulator does.
const WRAP_OFF: &str = "\x1b[?7l";
const WRAP_ON: &str = "\x1b[?7h";
/// The smallest terminal a child is given.
const MIN_ROWS: u16 = 5;
const MIN_COLS: u16 = 20;
/// Lines do not have that many blanks in the middle, see [`PtyTracker::line_ends_here`].
const BLANK_END: u16 = 20;
/// The same for lines that were hidden by a progress pane. Nothing else ends them.
const BLANK_END_IN_PANE: u16 = 2;
/// Silence after which text that follows a full row is a new line. The row was printed in one
/// go if it took less than that.
const LINE_PAUSE_MS: f64 = 50.0;
/// The emulator ignores U+FFFD, which also stands for every invalid byte. It travels
/// as this private-use character of the same width instead.
const REPLACEMENT_STAND_IN: char = '\u{10FFFD}';

#[derive(Debug, Default, Clone)]
struct Row {
    plain: String,
    ansi: String,
    width: u16,
    /// Filled up to the edge with a background colour, as PowerShell shows its progress.
    is_pane: bool,
    /// When it was that last, if it is not any more.
    pane_gone_ms: Option<f64>,
    /// The text continues in the row below.
    wraps: bool,
    /// When the content last changed.
    changed_ms: f64,
    /// The line was completed and recorded.
    committed: bool,
    /// Continuation of the row above, which wrapped at the edge.
    cont: bool,
    /// The text it was completed with, if that was the end of its line, and its age then.
    ended: Option<String>,
    ended_ms: f64,
    line: Option<LineId>,
    delta_ms: f64,
    redraws: u32,
    blanked_ms: Option<f64>,
    /// The text from before the row was blanked or covered with coloured blanks.
    erased: String,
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

    /// Coloured blanks are no text.
    fn text_is_blank(&self) -> bool {
        self.plain.trim_end().is_empty()
    }

    /// Coloured blanks count if the cursor went past them. The rest of a pane is no output.
    fn is_output(&self) -> bool {
        !self.text_is_blank() || (self.committed && !self.is_blank())
    }

    /// The last text the row had. Coloured blanks are none.
    fn text(&self) -> &str {
        match self.plain.trim_end() {
            "" => self.erased.trim_end(),
            text => text,
        }
    }

    /// The line that ended in this row is shown again, as after a progress bar that covered
    /// it.
    fn ended_with(&self, text: &str) -> bool {
        self.ended.as_deref() == Some(text.trim_end())
    }

    /// A row that the line above does not reach into any more is free for a new line. Old
    /// text that is still there stays a part of the old one until it `changes`.
    fn release(&mut self, above: (bool, Option<LineId>), changes: bool) {
        if self.cont && above != (true, self.line) && (changes || self.is_blank()) {
            let Row { wraps, is_pane, pane_gone_ms, .. } = *self;
            *self = Row { wraps, is_pane, pane_gone_ms, ..Row::default() };
        }
    }

    /// What is shown here was recorded before `ms`. It can have been erased and drawn again.
    fn is_older_than(&self, ms: f64) -> bool {
        let drawn_again = self.ended_ms < ms && !self.is_blank() && self.ended_with(&self.plain);
        self.changed_ms < ms || self.covers_line() || drawn_again
    }

    /// The pane is not the text of the line that is recorded for this row, it only hides it.
    fn covers_line(&self) -> bool {
        self.is_pane && self.committed && !self.ended_with(&self.plain)
    }

    /// It was there before it is recorded: an empty row, or what was under a pane that has gone.
    fn is_late(&self) -> bool {
        self.is_blank() || self.pane_gone_ms == Some(self.changed_ms)
    }

    /// Text that is printed here comes back from under a pane. That can have been erased a
    /// moment ago.
    fn was_covered(&self, now_ms: f64) -> bool {
        self.is_pane || self.pane_gone_ms.is_some_and(|ms| now_ms - ms < REDRAW_WINDOW_MS)
    }
}

/// What is known about the row that scrolled off last.
#[derive(Debug, Default)]
struct Above {
    wraps: bool,
    line: Option<LineId>,
    /// Text of its line so far.
    text: String,
}

#[derive(Default, PartialEq)]
struct RowContent {
    plain: String,
    ansi: String,
    width: u16,
    is_pane: bool,
}

struct ScreenRow {
    content: RowContent,
    wraps: bool,
}

impl ScreenRow {
    fn read(screen: &vt100::Screen, row: u16, wraps: bool) -> Self {
        Self { content: extract_row(screen, row, wraps), wraps }
    }
}

/// Collects what the emulator reports while it processes bytes.
struct Hooks {
    scrolled: Vec<ScreenRow>,
    replies: Vec<u8>,
    title: Option<Vec<u8>>,
    /// A screen of one row, see [`Hooks::on_scroll`].
    scratch: vt100::Parser,
}

impl Hooks {
    fn new(cols: u16) -> Self {
        Self {
            scrolled: Vec::new(),
            replies: Vec::new(),
            title: None,
            scratch: emulator(1, cols, ()),
        }
    }
}

/// Stops the writer after the first character.
struct FirstChar(Option<char>);

impl fmt::Write for FirstChar {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.0 = s.chars().next();
        Err(fmt::Error)
    }
}

impl vt100::Callbacks for Hooks {
    fn on_scroll(&mut self, contents: vt100::capture::RowContents<'_>, alternate_screen: bool) {
        if alternate_screen {
            return;
        }
        let mut state = vt100::capture::BasicFormattedCaptureState::new();
        // Going through a second screen gives the row the same form as the ones that are
        // read from the screen, otherwise every scrolled row would look like a change.
        let mut ansi = String::from("\x1b[m\x1b[2J\x1b[H");
        let _ = contents.write_formatted_basic(&mut ansi, &mut state);
        self.scratch.process(ansi.as_bytes());
        // Writing the same row again starts with a newline unless the row wrapped.
        let mut first = FirstChar(None);
        let _ = contents.write_formatted_basic(&mut first, &mut state);
        let wrapped = first.0 != Some('\n');
        self.scrolled.push(ScreenRow::read(self.scratch.screen(), 0, wrapped));
    }

    fn set_window_title(&mut self, _: &mut vt100::Screen, title: &[u8]) {
        self.title = Some(title.to_vec());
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
                let col = col.min(screen.size().1.get() - 1);
                self.replies.extend_from_slice(format!("\x1b[{};{}R", row + 1, col + 1).as_bytes());
            }
            (None, 'c', 0) => self.replies.extend_from_slice(b"\x1b[?1;2c"),
            _ => {}
        }
    }
}

/// An emulated terminal without scrollback.
fn emulator<C: vt100::Callbacks>(rows: u16, cols: u16, callbacks: C) -> vt100::Parser<C> {
    vt100::Parser::new_with_callbacks(at_least_one(rows), at_least_one(cols), 0, callbacks)
}

fn at_least_one(n: u16) -> NonZeroU16 {
    NonZeroU16::new(n).unwrap_or(NonZeroU16::MIN)
}

/// Terminal modes that have to be mirrored into the user's terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Modes {
    hide_cursor: bool,
    app_keypad: bool,
    app_cursor: bool,
    bracketed_paste: bool,
    mouse: vt100::MouseProtocolMode,
    mouse_encoding: vt100::MouseProtocolEncoding,
    cursor_style: vt100::CursorStyle,
}

impl Modes {
    const DEFAULT: Modes = Modes {
        hide_cursor: false,
        app_keypad: false,
        app_cursor: false,
        bracketed_paste: false,
        mouse: vt100::MouseProtocolMode::None,
        mouse_encoding: vt100::MouseProtocolEncoding::Default,
        cursor_style: vt100::CursorStyle::Default,
    };

    fn of(screen: &vt100::Screen) -> Self {
        Self {
            hide_cursor: screen.hide_cursor(),
            app_keypad: screen.application_keypad(),
            app_cursor: screen.application_cursor(),
            bracketed_paste: screen.bracketed_paste(),
            mouse: screen.mouse_protocol_mode(),
            mouse_encoding: screen.mouse_protocol_encoding(),
            cursor_style: screen.cursor_style(),
        }
    }

    /// Escape codes that turn `self` into `to`.
    fn transition(&self, to: &Modes, out: &mut String) {
        use vt100::{CursorStyle, MouseProtocolEncoding as Enc, MouseProtocolMode as Mouse};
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
        if self.cursor_style != to.cursor_style {
            let code = match to.cursor_style {
                CursorStyle::Default => 0,
                CursorStyle::BlinkBlock => 1,
                CursorStyle::SteadyBlock => 2,
                CursorStyle::BlinkUnderline => 3,
                CursorStyle::SteadyUnderline => 4,
                CursorStyle::BlinkVerticalBar => 5,
                CursorStyle::SteadyVerticalBar => 6,
            };
            out.push_str(&format!("\x1b[{code} q"));
        }
    }
}

/// A repaint of the whole screen that spans several sequences and possibly chunks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Repaint {
    None,
    /// The cursor went home and rows are being erased one by one. That is how ConPTY
    /// passes on a cleared screen. Any text means that it is something else. Counts the
    /// rows that were erased, from the top without a gap.
    Wipe {
        rows: u16,
    },
    /// ConPTY shows everything again after a resize. `last_row` tells that the repaint
    /// has reached the bottom.
    Relayout {
        last_row: bool,
    },
}

pub(crate) struct PtyTracker {
    sink: Sink,
    style: GutterStyle,
    rec: Recorder,
    parser: vt100::Parser<Hooks>,
    scanner: Scanner,
    /// The start of a character whose rest has not arrived yet.
    utf8_tail: Vec<u8>,
    /// The emulator has processed bytes since the last sync.
    unsynced: bool,
    rows: VecDeque<Row>,
    /// Absolute number of the first emulated row.
    base: u64,
    above: Above,
    /// The last lines that scrolled off. ConPTY can show them again after a resize.
    gone: VecDeque<KnownLine>,
    /// Absolute row of the emulated cursor after the previous sync.
    cursor_abs: u64,
    cols: u16,
    /// Width of the gutter, 0 if there is none.
    gutter: u16,
    repaint: Repaint,
    repaint_ms: f64,
    /// The cursor was sent to the top left corner, and nothing was printed since.
    homed: bool,
    /// The other side is a ConPTY, which answers every resize with a repaint.
    conpty: bool,
    /// Sizes `(rows, cols)` that were not answered yet. The emulator gets each of them with
    /// its repaint, what arrives before that still has the old layout.
    next_sizes: VecDeque<(u16, u16)>,
    resized_ms: Option<f64>,
    resized_in_alt: bool,
    /// Lines above the cursor, and the cursor's row, before a resize.
    known: Vec<KnownLine>,
    open: Row,
    /// Leave the user's cursor where the last painted row is.
    hold_cursor: bool,
    replies: Vec<u8>,

    /// Size of the user's terminal.
    outer_cols: u16,
    outer_rows: u16,
    /// Absolute row the user's cursor is on, and the lowest row that exists there.
    outer_row: u64,
    outer_max: u64,
    /// Rows above this one may have been reflowed by a resize and are left alone.
    outer_floor: u64,
    modes: Modes,
    leftovers: Leftovers,
    alt: bool,
    /// A full-screen program has set the title. It may put the old one back when it has left.
    title_changed: bool,
    status_row: Option<u64>,
    /// The last line written in `Display::Log` has no newline yet, its next row follows.
    log_open: bool,
    last_output_ms: f64,
    last_text_ms: f64,
    /// Characters that were printed in one go, and when that began.
    burst: usize,
    burst_ms: f64,
    /// The cursor was sent to where other text is, and that is being overwritten.
    paints_over: bool,
    /// A row of a pane was seen since the newest line was recorded.
    pane: bool,
    /// What is printed now can reach rows that were under a pane.
    over_pane: bool,
    last_clear_ms: f64,
}

impl PtyTracker {
    pub fn new(opts: &RunOptions, sink: Sink) -> Self {
        let cols = inner_cols(opts, opts.term_cols);
        let rows = opts.term_rows.max(MIN_ROWS);
        Self {
            sink,
            style: GutterStyle {
                color: opts.color,
                ascii: opts.ascii,
                amber_ms: opts.amber_ms,
                red_ms: opts.red_ms,
            },
            rec: Recorder::new(opts.max_recorded_lines),
            parser: emulator(rows, cols, Hooks::new(cols)),
            scanner: Scanner::default(),
            utf8_tail: Vec::new(),
            unsynced: false,
            rows: (0..rows).map(|_| Row::default()).collect(),
            base: 0,
            above: Above::default(),
            gone: VecDeque::new(),
            cursor_abs: 0,
            cols,
            gutter: if opts.gutter && !opts.summary_only { GUTTER_WIDTH } else { 0 },
            repaint: Repaint::None,
            repaint_ms: 0.0,
            homed: false,
            conpty: cfg!(windows),
            next_sizes: VecDeque::new(),
            resized_ms: None,
            resized_in_alt: false,
            known: Vec::new(),
            open: Row::default(),
            hold_cursor: false,
            replies: Vec::new(),
            outer_cols: opts.term_cols,
            outer_rows: opts.term_rows,
            outer_row: 0,
            outer_max: 0,
            outer_floor: 0,
            modes: Modes::DEFAULT,
            leftovers: Leftovers::default(),
            alt: false,
            title_changed: false,
            status_row: None,
            log_open: false,
            last_output_ms: 0.0,
            last_text_ms: 0.0,
            burst: 0,
            burst_ms: 0.0,
            paints_over: false,
            pane: false,
            over_pane: false,
            last_clear_ms: f64::NEG_INFINITY,
        }
    }

    /// Bytes currently go to the user's terminal unmodified.
    fn is_raw(&self) -> bool {
        self.sink.display == Display::Raw || (self.alt && self.sink.display == Display::Live)
    }

    /// The user's terminal answers queries itself.
    fn terminal_answers(&self) -> bool {
        self.is_raw() && self.sink.answers
    }

    /// Advance the emulator.
    fn feed(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.unsynced = true;
        let text = String::from_utf8_lossy(bytes);
        if text.contains(char::REPLACEMENT_CHARACTER) {
            let mut stand_in = [0; 4];
            let text = text.replace(
                char::REPLACEMENT_CHARACTER,
                REPLACEMENT_STAND_IN.encode_utf8(&mut stand_in),
            );
            self.parser.process(text.as_bytes());
        } else {
            self.parser.process(text.as_bytes());
        }
    }

    /// Called before the cursor leaves its row in another way than by printing. If nothing
    /// follows it there, the text does not continue in the row below. The emulator still
    /// thinks so if the row was full before and has been overwritten.
    fn end_row(&mut self) {
        let screen = self.parser.screen();
        let (row, col) = screen.cursor_position();
        if !screen.row_wrapped(row) {
            return;
        }
        if col >= screen.size().1.get() {
            // There is no room to insert anything, this only resets the mark.
            self.parser.process(b"\x1b[@");
        } else if is_blank_from(screen, row, col) {
            let attributes = screen.attributes_formatted();
            self.parser.process(b"\x1b[m\x1b[K");
            self.parser.process(attributes.as_bytes());
        }
    }

    /// Called before a character is printed, because ConPTY does not pass on every newline
    /// after a full row. Returns whether the emulator has received `unseen`.
    fn before_char(&mut self, now_ms: f64, unseen: &[u8]) -> bool {
        if !self.conpty {
            return false;
        }
        let paused = now_ms - self.last_text_ms > LINE_PAUSE_MS;
        self.last_text_ms = now_ms;
        let before = self.burst;
        if now_ms - self.burst_ms > LINE_PAUSE_MS {
            self.burst = 0;
            self.burst_ms = now_ms;
        }
        self.burst += 1;
        let landed = std::mem::take(&mut self.scanner.landed);
        if !(paused || landed || self.paints_over || self.over_pane) {
            return false;
        }
        self.feed(unseen);
        if landed {
            let screen = self.parser.screen();
            let row = screen.cursor_position().0;
            self.paints_over = !is_blank_from(screen, row, 0)
                || self.row_before(row).is_some_and(|row| row.was_covered(now_ms));
            self.over_pane = self.rows.iter().any(|row| row.was_covered(now_ms));
        }
        if self.repaint == Repaint::None && self.line_ends_here(now_ms, paused, before) {
            self.end_row();
            self.feed(b"\r\n");
        }
        true
    }

    /// What is known about a row of the emulator that has gone on since.
    fn row_before(&self, row: u16) -> Option<&Row> {
        self.rows.get(usize::from(row) + self.parser.callbacks().scrolled.len())
    }

    /// The cursor is behind a full row, and that is the end of its line.
    fn line_ends_here(&self, now_ms: f64, paused: bool, burst: usize) -> bool {
        let screen = self.parser.screen();
        let (row, col) = screen.cursor_position();
        if col < self.cols {
            return false;
        }
        let RowContent { plain: text, is_pane, .. } = extract_row(screen, row, false);
        // A pane is painted up to its last cell, and then the cursor can go on in the row below.
        if is_pane && screen.bgcolor() == vt100::Color::Default {
            return true;
        }
        // A newline that was written separately is missing. Dots and typed text do go on in
        // the row below, but their row was not printed in one go.
        if paused && burst >= text.chars().filter(|&c| c != ' ').count() {
            return true;
        }
        // Lines that come back from under a progress bar are painted in one go, with blanks
        // up to the edge.
        let old = self.row_before(row);
        let covered = old.is_some_and(|row| row.was_covered(now_ms));
        let blank_end = if covered { BLANK_END_IN_PANE } else { BLANK_END };
        (covered || self.paints_over)
            && (is_blank_from(screen, row, self.cols - blank_end.min(self.cols / 2))
                || old.is_some_and(|row| row.ended_with(&text)))
    }

    /// A full-screen program prints a character. It expects its rows to wrap where they
    /// end, but the real terminal is wider. Returns whether the character is in a new row.
    fn wraps_in_alt(&mut self, unseen: &[u8], character: &[u8]) -> bool {
        self.feed(unseen);
        let before = self.parser.screen().cursor_position().1;
        self.feed(character);
        !self.scanner.no_wrap && self.parser.screen().cursor_position().1 < before
    }

    /// A full-screen program has sent this, and the emulator has seen it. The real terminal
    /// is wider, so it would push text past the program's right edge, or go there itself.
    /// Returns what it has to receive before and after it.
    fn keep_in_alt(&self, seq: &[u8]) -> (String, String) {
        let col = self.parser.screen().cursor_position().1;
        let Some((last, body)) = seq.split_last() else { return Default::default() };
        let body = body.strip_prefix(b"\x1b[").unwrap_or(body);
        if !body.iter().all(|b| matches!(b, b'0'..=b'9' | b';')) {
            return Default::default();
        }
        match last {
            b'@' if col < self.cols => {
                let count = std::str::from_utf8(body).ok().and_then(|n| n.parse().ok());
                let n = count.unwrap_or(1).clamp(1, self.cols - col);
                // Make room first, so that nothing beyond the edge moves.
                let from = self.cols - n + 1;
                (format!("\x1b[{from}G\x1b[{n}P\x1b[{}G", col + 1), String::new())
            }
            b'\t' | b'C' | b'G' | b'`' | b'H' | b'f' if col + 1 >= self.cols => {
                (String::new(), format!("\x1b[{}G", self.cols))
            }
            _ => Default::default(),
        }
    }

    fn cursor_row(&self) -> u16 {
        self.parser.screen().cursor_position().0
    }

    fn is_in_last_row(&self) -> bool {
        // Not the length of `rows`, which has the old size during a relayout.
        self.cursor_row() + 1 == self.parser.screen().size().0.get()
    }

    /// Bring recorded rows and the user's terminal in line with the emulated screen.
    fn sync(&mut self, now_ms: f64) {
        if self.alt {
            return;
        }
        let mut out = String::new();
        self.read_screen(now_ms, &mut out);
        self.commit_above_cursor(now_ms, &mut out);
        if self.sink.display == Display::Live {
            self.show(&mut out);
        }
        self.sink.write(out.as_bytes());
    }

    /// Take over what has changed on the emulated screen.
    fn read_screen(&mut self, now_ms: f64, out: &mut String) {
        self.unsynced = false;
        self.discard_erased(now_ms);
        let jumped = std::mem::take(&mut self.scanner.jumped) || self.scanner.region;

        // A status line occupies an empty row; make sure it is painted over.
        if let Some(abs) = self.status_row.take() {
            if let Some(row) =
                abs.checked_sub(self.base).and_then(|i| self.rows.get_mut(i as usize))
            {
                row.dirty = true;
            }
        }

        for s in std::mem::take(&mut self.parser.callbacks_mut().scrolled) {
            self.scroll_off(s, now_ms, out);
        }

        if jumped {
            self.commit_covered(now_ms, out);
        }
        let from = if jumped { 0 } else { self.cursor_abs.saturating_sub(self.base) as u16 };
        let to = if jumped { self.rows.len() as u16 } else { self.cursor_row() + 1 };
        self.read_rows(from, to, now_ms);
    }

    /// Rows that were erased when something else was drawn are no lines any more: a list became
    /// shorter, or something else is shown in its place. All rows that have changed since get
    /// new lines. Waits a moment, because frames can be erased before they are drawn again.
    fn discard_erased(&mut self, now_ms: f64) {
        let drawn_ms = self.rows.iter().filter(|row| !row.text_is_blank()).map(|r| r.changed_ms);
        let is_drawn = now_ms - drawn_ms.fold(0.0, f64::max) >= LINE_PAUSE_MS;
        let erased = (self.rows.iter().filter(|row| self.was_replaced(row)))
            .filter_map(|row| row.blanked_ms)
            .filter(|ms| is_drawn || now_ms - ms > REDRAW_WINDOW_MS);
        let Some(ms) = erased.min_by(f64::total_cmp) else { return };
        if let Some(first) = self.rows.iter().position(|row| row.changed_ms >= ms) {
            self.uncommit(first, ms);
        }
    }

    /// A line is recorded for this row, but it was erased, and other text was drawn then.
    fn was_replaced(&self, row: &Row) -> bool {
        let Some(ms) = row.blanked_ms.filter(|_| row.is_blank()) else { return false };
        if !row.line.is_some_and(|id| self.rec.has_text(id)) {
            return false;
        }
        (self.rows.iter().filter(|row| !row.text_is_blank()))
            .any(|row| (0.0..=REDRAW_WINDOW_MS).contains(&(row.changed_ms - ms)))
    }

    /// What is shown above `first` has become a line of its own at `ms`, so the rows below it
    /// are recorded anew to follow it. Older lines that were waited for keep their place, and
    /// with it their time.
    fn uncommit(&mut self, first: usize, ms: f64) {
        let waited_for = (self.rows.iter().skip(first)).rfind(|row| {
            let delayed = row.delta_ms >= LINE_PAUSE_MS && !row.text_is_blank();
            row.line.is_some() && row.is_older_than(ms) && (delayed || row.covers_line())
        });
        let old = waited_for
            .and_then(|old| self.rows.iter().rposition(|row| row.line == old.line))
            .map_or(0, |r| r + 1);
        for r in first..self.rows.len() {
            let row = &self.rows[r];
            // A line above one that stays cannot be moved behind it.
            let keeps_place = r < old && row.line.is_some_and(|id| self.rec.has_text(id));
            if r >= old || !(keeps_place || row.is_older_than(ms)) {
                self.uncommit_row(r);
            }
        }
    }

    /// The row and those that continue it are recorded anew.
    fn uncommit_row(&mut self, r: usize) {
        let Some(id) = self.rows[r].line else { return };
        // A line that was erased without anything in its place was one, though.
        let mut rows = self.rows.iter().filter(|row| row.line == Some(id));
        let stays =
            self.rec.has_text(id) && rows.all(|row| row.is_blank() && !self.was_replaced(row));
        let begins_above =
            self.above.line == Some(id) || self.rows.iter().take(r).any(|row| row.line == Some(id));
        for row in self.rows.iter_mut().skip(r).filter(|row| row.line == Some(id)) {
            (row.line, row.committed, row.cont, row.dirty) = (None, false, false, true);
        }
        if !stays && !begins_above {
            self.discard(id);
        }
    }

    /// The line above has become longer and goes on in this row, which was a line of its own.
    fn join_above(&mut self, r: usize, content: &RowContent) {
        let row = &self.rows[r];
        let changes = row.ansi != content.ansi && !content.plain.trim_end().is_empty();
        if self.row_above(r).0 && row.committed && !row.cont && changes && !content.is_pane {
            self.uncommit_row(r);
        }
    }

    /// The cursor was in a line and is below it now, and something else is shown there. The
    /// line was complete before that, for example before a progress bar covered it.
    fn commit_covered(&mut self, now_ms: f64, out: &mut String) {
        let Some(r) = self.cursor_abs.checked_sub(self.base).map(|r| r as u16) else { return };
        if r >= self.cursor_row() {
            return;
        }
        let now = extract_row(self.parser.screen(), r, false);
        let Some(row) = self.rows.get_mut(usize::from(r)) else { return };
        let covered = !now.ansi.is_empty() && !now.plain.starts_with(row.plain.trim_end());
        // What came in the same moment belongs to a frame that is still being drawn.
        if covered && row.changed_ms < now_ms && !row.text().is_empty() {
            row.wraps = false;
            self.commit_rows(usize::from(r) + 1, now_ms, out);
        }
    }

    /// Every row above the cursor is a completed line. Blank rows have to wait for text
    /// below them: ConPTY moves the cursor across empty rows when it repaints.
    fn commit_above_cursor(&mut self, now_ms: f64, out: &mut String) {
        let cursor_row = self.cursor_row();
        for (r, row) in self.rows.iter_mut().enumerate() {
            row.passed_ms = match row.passed_ms {
                _ if r >= usize::from(cursor_row) => None,
                None => Some(now_ms),
                seen => seen,
            };
        }
        let completed = (0..usize::from(cursor_row).min(self.rows.len()))
            .rfind(|&r| !self.rows[r].is_blank())
            .map_or(0, |r| r + 1);
        self.commit_rows(completed, now_ms, out);
        self.cursor_abs = self.base + u64::from(cursor_row);
    }

    /// Bring the user's terminal up to date.
    fn show(&mut self, out: &mut String) {
        if let Some(title) = self.parser.callbacks_mut().title.take() {
            // The titles of a ConPTY start with the path of the program, those are not wanted.
            if !self.conpty || std::mem::take(&mut self.title_changed) {
                out.push_str(&format!("\x1b]2;{}\x07", String::from_utf8_lossy(&title)));
            }
        }
        for r in 0..self.rows.len() {
            if self.rows[r].dirty {
                let mut row = std::mem::take(&mut self.rows[r]);
                self.paint(self.base + r as u64, &mut row, out);
                self.rows[r] = row;
            }
        }
        if !self.hold_cursor {
            self.place_cursor(out);
        }
    }

    /// Like [`PtyTracker::sync`], but called when the scanner has seen a sequence that the
    /// emulator has not: what it says about moved rows is for the next time.
    fn sync_before_sequence(&mut self, now_ms: f64) {
        self.end_repaint(now_ms);
        if self.unsynced {
            self.sync(now_ms);
        }
        self.scanner.jumped = true;
    }

    /// The first row left the screen for good.
    fn scroll_off(&mut self, scrolled: ScreenRow, now_ms: f64, out: &mut String) {
        self.join_above(0, &scrolled.content);
        if self.was_replaced(&self.rows[0]) {
            self.uncommit_row(0);
        }
        let mut row = self.rows.pop_front().unwrap_or_default();
        self.rows.push_back(Row::default());
        row.wraps = scrolled.wraps;
        let changed = row.ansi != scrolled.content.ansi;
        row.release((self.above.wraps, self.above.line), changed);
        if changed && self.set_content(&mut row, scrolled.content, now_ms) {
            if let Some(delta) = row.line.and_then(|id| self.rec.touch(id, now_ms)) {
                row.delta_ms = delta;
            }
        }
        self.retire(row, changed, now_ms, out);
    }

    /// Finish a row that was taken from the top of `rows`.
    fn retire(&mut self, mut row: Row, changed: bool, now_ms: f64, out: &mut String) {
        let known = row.committed;
        if !known && !self.above.wraps && !row.is_late() {
            self.uncommit(0, row.changed_ms);
        }
        self.commit(&mut row, (self.above.wraps, self.above.line), 0, now_ms, out);

        if !row.cont {
            self.above.text.clear();
            if self.conpty {
                self.remember_gone(&row);
            }
        } else if let Some(line) = self.gone.back_mut().filter(|l| l.text.len() < MAX_WRAPPED_TEXT)
        {
            append_row(&mut line.text, &row.plain);
        }
        if self.above.text.len() < MAX_WRAPPED_TEXT {
            append_row(&mut self.above.text, &row.plain);
        }
        self.finish_log_row(&mut row, out);
        self.paint(self.base, &mut row, out);
        self.above.wraps = row.wraps;
        self.above.line = row.line;
        if let Some(id) = row.line.filter(|_| if known { changed } else { row.cont }) {
            if !known {
                self.touch(id, row.changed_ms);
            }
            self.update_record(id);
        }
        self.base += 1;
    }

    fn remember_gone(&mut self, row: &Row) {
        // The oldest entry is reused, this runs for every line.
        let mut line = match self.gone.len() {
            GONE_LINES => self.gone.pop_front().unwrap_or_default(),
            _ => KnownLine::default(),
        };
        line.text.clear();
        line.text.push_str(&row.plain);
        line.line = row.line;
        line.delta_ms = row.delta_ms;
        self.gone.push_back(line);
    }

    /// Take over rows from the emulated screen.
    fn read_rows(&mut self, from: u16, to: u16, now_ms: f64) {
        let mut changed = Vec::new();
        for r in from..to.min(self.rows.len() as u16) {
            let screen = self.parser.screen();
            let wraps = screen.row_wrapped(r) && !pane_ends_in(screen, r);
            let ScreenRow { content, wraps } = ScreenRow::read(screen, r, wraps);
            let r = usize::from(r);
            self.join_above(r, &content);
            let above = self.row_above(r);
            let mut row = std::mem::take(&mut self.rows[r]);
            row.wraps = wraps;
            let differs = content.ansi != row.ansi;
            row.release(above, differs);
            if differs {
                let new_text = self.set_content(&mut row, content, now_ms);
                changed.push((r, new_text));
            }
            self.rows[r] = row;
        }
        for (r, new_text) in changed {
            let Some(id) = self.rows[r].line else { continue };
            if new_text {
                if self.is_overtaken(r, id) {
                    self.uncommit_row(r);
                    continue;
                }
                self.touch(id, now_ms);
            }
            self.update_record(id);
        }
    }

    /// A row above this one has become a line of its own after it was recorded.
    fn is_overtaken(&self, r: usize, id: LineId) -> bool {
        let row = &self.rows[r];
        let mut above = self.rows.iter().take(r).filter_map(|row| row.line);
        !row.cont && !row.is_pane && above.any(|line| self.rec.is_after(line, id))
    }

    /// A completed line got a new text or one more row, so this is what was waited for.
    fn touch(&mut self, id: LineId, now_ms: f64) {
        if let Some(delta) = self.rec.touch(id, now_ms) {
            self.set_delta(id, delta);
        }
    }

    /// The newest line is what it was before something else covered it, so nobody has
    /// waited for it since. Only a pane covers lines, an animation can also end with the
    /// text it began with.
    fn uncover(&mut self) {
        if !std::mem::take(&mut self.pane) {
            return;
        }
        if let Some((id, delta)) = self.rec.uncover() {
            self.set_delta(id, delta);
        }
    }

    fn discard(&mut self, id: LineId) {
        if let Some((next, delta)) = self.rec.discard(id) {
            self.set_delta(next, delta);
        }
    }

    fn set_delta(&mut self, id: LineId, delta: f64) {
        for row in self.rows.iter_mut().filter(|row| row.line == Some(id)) {
            row.delta_ms = delta;
            // The gutter of the first row shows it.
            row.dirty |= !row.cont;
        }
    }

    /// Whether the row above `r` wraps, and its line.
    fn row_above(&self, r: usize) -> (bool, Option<LineId>) {
        match r {
            0 => (self.above.wraps, self.above.line),
            _ => (self.rows[r - 1].wraps, self.rows[r - 1].line),
        }
    }

    /// Returns whether the text is another one, and not the old one drawn again.
    fn set_content(&mut self, row: &mut Row, content: RowContent, now_ms: f64) -> bool {
        let text = content.plain.trim_end();
        let pane_gone_ms = if row.is_pane { Some(now_ms) } else { row.pane_gone_ms };
        let new_text = !text.is_empty() && text != row.text();
        let replaced = !row.is_blank() && !text.starts_with(row.plain.trim_end());
        if row.committed {
            let blank_for = row.blanked_ms.map_or(0.0, |t| now_ms - t);
            let was_empty = row.text().is_empty() && !row.cont;
            if new_text && (was_empty || blank_for > REDRAW_WINDOW_MS) {
                // The row was only passed, or its line was erased a while ago. This is a
                // new one.
                if let Some(id) = row.line.filter(|&id| was_empty || !self.rec.has_text(id)) {
                    self.discard(id);
                }
                *row = Row { wraps: row.wraps, ..Row::default() };
            } else if let (Some(id), true) = (row.line, replaced) {
                self.rec.redrawn(id);
            }
        } else if replaced {
            row.redraws = row.redraws.saturating_add(1);
        }
        if !text.is_empty() {
            row.blanked_ms = None;
        } else {
            row.blanked_ms = row.blanked_ms.or(Some(now_ms));
            row.erased = row.text().to_string();
        }
        row.plain = content.plain;
        row.ansi = content.ansi;
        row.width = content.width;
        row.is_pane = content.is_pane;
        row.pane_gone_ms = pane_gone_ms;
        self.pane |= row.is_pane;
        row.changed_ms = now_ms;
        row.dirty = true;
        new_text
    }

    /// Put the recorded text of a line together again after one of its rows changed.
    fn update_record(&mut self, id: LineId) {
        let (mut text, mut wraps, first) = if self.above.line == Some(id) {
            (self.above.text.clone(), self.above.wraps, 0)
        } else {
            let first = self.rows.iter().position(|row| row.line == Some(id));
            (String::new(), true, first.unwrap_or(0))
        };
        let mut uncovered = false;
        for row in self.rows.iter().skip(first) {
            // ConPTY does not wrap the rows again that come back from under a pane.
            let goes_on = wraps || (uncovered && row.cont);
            if !goes_on || row.line != Some(id) || text.len() > MAX_WRAPPED_TEXT {
                break;
            }
            append_row(&mut text, &row.plain);
            wraps = row.wraps;
            uncovered = row.pane_gone_ms == Some(row.changed_ms);
        }
        if uncovered && text.trim_end().is_empty() {
            // What was recorded is the text of the pane, the line under it is empty.
            self.rec.clear_text(id);
        }
        self.rec.set_text(id, &text);
    }

    /// A new line at `r` can be a part of something larger that was drawn at once: a list has
    /// one more entry, or a result was printed above it. What was waited for is the first row
    /// that has changed then. Returns it and when that began.
    fn first_drawn_with(&self, r: usize) -> (usize, f64) {
        let erased = self.rows.iter().skip(r + 1).filter(|row| self.was_replaced(row));
        let ms = erased.filter_map(|row| row.blanked_ms).fold(self.rows[r].changed_ms, f64::min);
        let is_part = |row: &Row| {
            let has_changed = row.line.is_some() && row.changed_ms > row.ended_ms;
            has_changed && !row.is_late() && !row.is_older_than(ms)
        };
        let before = self.rows.iter().take(r).rposition(|row| !is_part(row));
        (before.map_or(0, |above| above + 1), ms)
    }

    /// Record all rows above `to`.
    fn commit_rows(&mut self, to: usize, now_ms: f64, out: &mut String) {
        let mut next = 0;
        while next < to.min(self.rows.len()) {
            let mut r = next;
            next += 1;
            if self.rows[r].committed {
                continue;
            }
            if !self.row_above(r).0 && !self.rows[r].is_late() {
                let (first, ms) = self.first_drawn_with(r);
                self.uncommit(first, ms);
                r = (first..r).find(|&above| !self.rows[above].committed).unwrap_or(r);
                next = r + 1;
            }
            let (cont, line) = self.row_above(r);
            let mut row = std::mem::take(&mut self.rows[r]);
            self.commit(&mut row, (cont, line), r + 1, now_ms, out);
            let changed_ms = row.changed_ms;
            self.rows[r] = row;
            if let Some(id) = line.filter(|_| cont) {
                self.touch(id, changed_ms);
                self.update_record(id);
            }
        }
    }

    /// Record a completed row. With `cont` it continues `line`. The rows below it start at
    /// `below`.
    fn commit(
        &mut self,
        row: &mut Row,
        (cont, line): (bool, Option<LineId>),
        below: usize,
        now_ms: f64,
        out: &mut String,
    ) {
        if row.committed {
            return;
        }
        row.committed = true;
        row.cont = cont;
        row.ended = (!row.wraps).then(|| row.plain.trim_end().to_string());
        row.ended_ms = row.changed_ms;
        if cont {
            row.line = line;
        } else {
            let next = self.rows.iter().skip(below).find_map(|row| row.line);
            (row.delta_ms, row.line) = match next.filter(|_| row.is_late()) {
                Some(next) => (0.0, self.rec.insert(next, StreamKind::Pty, &row.plain)),
                None => {
                    self.uncover();
                    // The line is as old as its last change, not as the newline after it.
                    let passed_ms = row.passed_ms.unwrap_or(now_ms);
                    let ts = if row.is_blank() { passed_ms } else { row.changed_ms };
                    self.rec.push(StreamKind::Pty, ts, &row.plain, row.redraws)
                }
            };
        }
        row.dirty = true;
        if self.sink.display == Display::Log && row.printed.as_ref() != Some(&row.plain) {
            self.log_row(row, out);
        }
    }

    /// Append-only output cannot repaint, so print the final state of changed rows.
    fn finish_log_row(&mut self, row: &mut Row, out: &mut String) {
        if self.sink.display == Display::Log
            && !row.is_blank()
            && row.printed.as_ref().is_some_and(|p| *p != row.plain)
        {
            self.log_row(row, out);
        }
    }

    fn log_row(&mut self, row: &mut Row, out: &mut String) {
        // The rest of a wrapped line follows its beginning without a break.
        if !(row.cont && self.log_open) {
            if self.log_open {
                out.push('\n');
            }
            self.push_gutter(row, out);
        }
        self.push_text(row, out);
        if !row.wraps {
            out.push('\n');
        }
        self.log_open = row.wraps;
        row.printed = Some(row.plain.clone());
    }

    fn push_gutter(&self, row: &Row, out: &mut String) {
        if self.gutter == 0 {
            return;
        }
        let gutter = if row.cont {
            self.style.continuation()
        } else if row.committed {
            self.style.first(row.delta_ms)
        } else {
            self.style.first(self.rec.since_last(row.changed_ms))
        };
        out.push_str(&gutter);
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

    /// The row still exists in the user's window and was not reflowed.
    fn is_reachable(&self, abs: u64) -> bool {
        abs >= self.outer_floor && abs + u64::from(self.outer_rows) > self.outer_max
    }

    /// Repaint one row in the user's terminal.
    fn paint(&mut self, abs: u64, row: &mut Row, out: &mut String) {
        if !std::mem::take(&mut row.dirty)
            || self.sink.display != Display::Live
            || !self.is_reachable(abs)
        {
            return;
        }
        self.move_to(abs, out);
        out.push('\r');
        if row.is_blank() && (row.cont || !row.committed) {
            out.push_str("\x1b[K");
            return;
        }
        out.push_str(WRAP_OFF);
        self.push_gutter(row, out);
        self.push_text(row, out);
        // With the cursor parked behind a full row, erasing would eat its last cell.
        if self.gutter + row.width < self.outer_cols.min(self.gutter + self.cols) {
            out.push_str("\x1b[K");
        }
        out.push_str(WRAP_ON);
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
        if self.is_reachable(abs) {
            self.move_to(abs, out);
            out.push_str(&format!("\x1b[{}G", self.gutter + col.min(self.cols - 1) + 1));
        }
        let want = Modes::of(self.parser.screen());
        self.modes.transition(&want, out);
        self.modes = want;
    }

    /// The child clears the screen. Keep what it printed so far and continue below it,
    /// unless it clears constantly to draw frames.
    fn clear_screen(&mut self, now_ms: f64) {
        let Some(last) = self.rows.iter().rposition(Row::is_output) else {
            return;
        };
        let frames = now_ms - self.last_clear_ms < CLEAR_INTERVAL_MS;
        self.last_clear_ms = now_ms;
        if frames {
            return;
        }
        let mut out = String::new();
        self.close_rows(last, now_ms, &mut out);
        for row in &mut self.rows {
            *row = Row::default();
        }
        self.base += last as u64 + 1;
        self.above = Above::default();
        self.outer_floor = self.outer_floor.max(self.base);
        // The emulated cursor is back at the top once the clear was processed.
        self.cursor_abs = self.base;
        self.scanner.jumped = true;
        self.sink.write(out.as_bytes());
    }

    /// Record and show the final state of all rows up to `last`.
    fn close_rows(&mut self, last: usize, now_ms: f64, out: &mut String) {
        self.commit_rows(last + 1, now_ms, out);
        for r in 0..=last {
            let mut row = std::mem::take(&mut self.rows[r]);
            self.finish_log_row(&mut row, out);
            self.paint(self.base + r as u64, &mut row, out);
            self.rows[r] = row;
        }
    }

    /// Remember what is on the screen before its layout changes. Returns the first row
    /// that new output belongs to.
    ///
    /// The last line with text is the one that may be unfinished. The cursor does not
    /// tell, ConPTY moves it around before it repaints.
    fn remember_lines(&mut self) -> usize {
        let last = self.rows.iter().rposition(|r| !r.is_blank());
        let open = last.filter(|&r| !self.rows[r].committed);
        self.open = open.map(|r| self.rows[r].clone()).unwrap_or_default();
        let continues = |r: usize| self.row_above(r).0;
        let end = match open {
            Some(r) => match (0..=r).rev().find(|&r| !continues(r)) {
                Some(first) if !self.rows[first].committed => first,
                // The beginning of this line is recorded already, so it is a known one.
                _ => r + 1,
            },
            None => last.map_or(0, |r| r + 1),
        };
        let mut known: Vec<KnownLine> = self.gone.iter().cloned().collect();
        for (r, row) in self.rows.iter().enumerate().take(end) {
            match known.last_mut() {
                // Also the rest of a line whose beginning is in `gone`.
                Some(line) if continues(r) => append_row(&mut line.text, &row.plain),
                _ => known.push(KnownLine {
                    text: row.plain.clone(),
                    // A part of a line must not replace the record of all of it.
                    line: row.line.filter(|_| !continues(r)),
                    delta_ms: row.delta_ms,
                }),
            }
        }
        self.known = known;
        end
    }

    /// Take over the emulated screen after its layout changed. The user's terminal shows
    /// the lines that are known already, in a layout of its own. Only what comes after
    /// them is painted from here on.
    ///
    /// Without a repaint nothing is new, and long lines have been cut.
    fn adopt_screen(&mut self, now_ms: f64, repainted: bool) {
        self.repaint = Repaint::None;
        // Rows can have scrolled off while nobody was looking.
        let mut contents = std::mem::take(&mut self.parser.callbacks_mut().scrolled);
        let gone = contents.len();
        let screen = self.parser.screen();
        for r in 0..screen.size().0.get() {
            contents.push(ScreenRow::read(screen, r, screen.row_wrapped(r)));
        }
        let cursor = gone + usize::from(screen.cursor_position().0);

        // Number of the line every row belongs to, and the text of the lines.
        let mut line_of: Vec<usize> = Vec::with_capacity(contents.len());
        let mut texts: Vec<String> = Vec::new();
        for (r, row) in contents.iter().enumerate() {
            if r == 0 || !contents[r - 1].wraps {
                texts.push(String::new());
            }
            line_of.push(texts.len() - 1);
            append_row(&mut texts[line_of[r]], &row.content.plain);
        }
        let cursor_line = line_of[cursor];
        let below = texts.iter().rposition(|t| !t.is_empty()).map_or(0, |l| l + 1);
        let known = std::mem::take(&mut self.known);
        let open = std::mem::take(&mut self.open);
        // The line the cursor is in is only complete if something follows it.
        let complete = if below > cursor_line + 1 { below } else { cursor_line };
        // But it can also be the last old one, if the cursor is still at its end.
        let old = count_known(&known, &texts[..below.max(cursor_line)])
            .filter(|&n| repainted || n == complete);
        let first_new = match old {
            Some(n) => n,
            None if !repainted => complete,
            // Nothing scrolled, and no more lines than before: these are the same ones with
            // another text.
            None if gone == 0 && self.gone.is_empty() && complete <= known.len() => complete,
            None => 0,
        };
        let old_line = |l: usize| old.filter(|&n| l < n).map(|n| &known[known.len() - n + l]);
        for (l, text) in texts.iter().enumerate().take(first_new) {
            if let Some((id, k)) = old_line(l).and_then(|k| Some((k.line?, k))) {
                if repainted && !k.is(text) && !(l == 0 && k.ends_with(text)) {
                    self.rec.set_text(id, text);
                    if !text.starts_with(k.text.trim_end()) {
                        self.rec.redrawn(id);
                    }
                }
            }
        }
        let first_text = texts.iter().position(|t| !t.trim_end().is_empty()).unwrap_or(usize::MAX);
        let same_line = texts[cursor_line].trim_end() == open.plain.trim_end();
        let mut previous = usize::MAX;
        self.rows = (contents.into_iter().zip(&line_of).enumerate())
            .map(|(r, (row, &l))| {
                let cont = std::mem::replace(&mut previous, l) == l;
                let blank = row.content.ansi.is_empty();
                // Blank rows above the first text come from a repaint for a larger screen.
                let committed = l < first_new || (r < gone && known.is_empty() && l < first_text);
                // The record of a line must not be replaced by the rest of it.
                let known =
                    old_line(l).filter(|k| l > 0 || !k.ends_with(&texts[0]) || k.is(&texts[0]));
                Row {
                    plain: row.content.plain,
                    ansi: row.content.ansi,
                    width: row.content.width,
                    is_pane: row.content.is_pane,
                    wraps: row.wraps,
                    committed,
                    cont: committed && cont,
                    line: known.and_then(|k| k.line),
                    delta_ms: known.map_or(0.0, |k| k.delta_ms),
                    changed_ms: if l == cursor_line && same_line {
                        open.changed_ms
                    } else {
                        now_ms
                    },
                    // A line that is known already is not a part of what is printed next.
                    ended_ms: if committed { now_ms } else { 0.0 },
                    redraws: if l == cursor_line { open.redraws } else { 0 },
                    // What is left of the status line has to go.
                    dirty: !committed && (r == cursor || !blank),
                    ..Row::default()
                }
            })
            .collect();

        // The user's cursor is in the line that was not complete before.
        let first_row = line_of.iter().position(|&l| l == first_new).unwrap_or(cursor);
        self.above = Above::default();
        self.status_row = None;
        self.anchor(self.base + first_row.min(cursor) as u64);
        self.cursor_abs = self.base + cursor as u64;
        let mut out = String::new();
        for _ in 0..gone {
            if let Some(row) = self.rows.pop_front() {
                self.retire(row, false, now_ms, &mut out);
            }
        }
        self.sink.write(out.as_bytes());
        self.scanner.jumped = true;
        self.unsynced = true;
    }

    /// The user's cursor is on this row, and nothing above it can be reached any more.
    fn anchor(&mut self, abs: u64) {
        self.outer_row = abs;
        self.outer_max = abs;
        self.outer_floor = abs;
    }

    /// Change the size of the emulator. Rows that do not fit are known already.
    fn apply_size(&mut self, rows: u16, cols: u16) {
        // When the emulator grows it moves blank rows in from a scrollback it does not
        // have. Erasing the scrollback makes it grow at the bottom, like ConPTY.
        self.parser.process(b"\x1b[3J");
        self.parser.set_size(at_least_one(rows), at_least_one(cols));
        let hooks = self.parser.callbacks_mut();
        hooks.scratch.set_size(NonZeroU16::MIN, at_least_one(cols));
        hooks.scrolled.clear();
        self.scanner.region = false;
        self.cols = cols;
    }

    /// Change the size without a repaint that could tell what is new.
    fn resize_now(&mut self, rows: u16, cols: u16, now_ms: f64) {
        self.remember_lines();
        self.apply_size(rows, cols);
        self.resume_parser();
        self.adopt_screen(now_ms, false);
        self.sync(now_ms);
    }

    /// Bring the emulator back into the sequence that was interrupted by our own ones.
    fn resume_parser(&mut self) {
        self.parser.process(self.scanner.resume());
    }

    /// The cursor went to the top left corner, `seq` is what moved it there.
    fn on_home(&mut self, now_ms: f64, seq: &[u8]) {
        let in_relayout = matches!(self.repaint, Repaint::Relayout { .. });
        // The very first screen is painted with newlines only, without erasing its rows.
        let reached_end = self.repaint == Repaint::Relayout { last_row: true }
            || self.is_in_last_row()
            || !self.parser.callbacks().scrolled.is_empty();
        let expected = !self.next_sizes.is_empty();
        if expected && (!in_relayout || reached_end) {
            self.before_relayout(now_ms);
        }
        if let Some((rows, cols)) = self.next_sizes.pop_front() {
            self.apply_size(rows, cols);
        }
        if expected || (in_relayout && !reached_end) {
            self.start_relayout(now_ms);
        } else {
            self.end_repaint(now_ms);
            // Lines are not completed by this. The cursor can come from anywhere in a frame
            // that is drawn below it.
            if self.unsynced {
                let mut out = String::new();
                self.read_screen(now_ms, &mut out);
                self.sink.write(out.as_bytes());
            }
            self.scanner.jumped = true;
            self.repaint = Repaint::Wipe { rows: 0 };
            self.repaint_ms = now_ms;
        }
        // All of it, because a new size makes the emulator forget what it has begun.
        self.feed(seq);
        self.homed = true;
    }

    /// Record and show what was output up to now, and remember it.
    fn before_relayout(&mut self, now_ms: f64) {
        self.hold_cursor = true;
        self.sync_before_sequence(now_ms);
        self.hold_cursor = false;
        let end = self.remember_lines();
        let mut out = String::new();
        self.commit_rows(end, now_ms, &mut out);
        // Once more, with the lines that were not recorded before.
        self.remember_lines();
        let next = self.base + end as u64;
        if self.sink.display == Display::Live && self.is_reachable(next) {
            for r in 0..end {
                let mut row = std::mem::take(&mut self.rows[r]);
                self.paint(self.base + r as u64, &mut row, &mut out);
                self.rows[r] = row;
            }
            // New output goes on from here, wherever the layout puts it.
            self.move_to(next, &mut out);
        }
        self.sink.write(out.as_bytes());
    }

    fn start_relayout(&mut self, now_ms: f64) {
        self.parser.callbacks_mut().scrolled.clear();
        self.repaint = Repaint::Relayout { last_row: false };
        self.repaint_ms = now_ms;
    }

    /// Everything that was announced has been painted.
    fn repaint_complete(&self) -> bool {
        self.next_sizes.is_empty() && self.repaint == Repaint::Relayout { last_row: true }
    }

    /// A repaint was not continued, so stop waiting for the rest.
    fn end_repaint(&mut self, now_ms: f64) {
        match self.repaint {
            Repaint::None => {}
            Repaint::Wipe { .. } => {
                self.repaint = Repaint::None;
                self.sync(now_ms);
            }
            Repaint::Relayout { .. } => {
                self.adopt_screen(now_ms, true);
                self.sync(now_ms);
            }
        }
    }

    /// `seq` erases the cursor's row.
    fn on_erase_line(&mut self, now_ms: f64, seq: &[u8]) {
        let in_relayout = self.repaint == Repaint::Relayout { last_row: false };
        if self.is_at_home() && !self.next_sizes.is_empty() && !in_relayout {
            // ConPTY does not send the cursor home for a repaint if it is there already.
            self.on_home(now_ms, seq);
        } else {
            self.feed(seq);
        }
        self.row_erased(now_ms);
    }

    /// The cursor was sent to the top left corner and is still there.
    fn is_at_home(&self) -> bool {
        self.homed && self.parser.screen().cursor_position() == (0, 0)
    }

    /// The cursor's row may have been erased as a part of a repaint.
    fn row_erased(&mut self, now_ms: f64) {
        let row = self.cursor_row();
        let is_last = self.is_in_last_row();
        match &mut self.repaint {
            Repaint::None => {}
            Repaint::Relayout { last_row } => *last_row |= is_last,
            Repaint::Wipe { rows } => {
                if row > *rows {
                    self.repaint = Repaint::None;
                    return;
                }
                *rows = row + 1;
                if is_last {
                    self.repaint = Repaint::None;
                    self.clear_screen(now_ms);
                }
            }
        }
    }

    /// The newest size, if there are some that ConPTY has not answered.
    fn take_last_size(&mut self) -> Option<(u16, u16)> {
        std::mem::take(&mut self.next_sizes).pop_back()
    }

    /// `cursor` is where the program has left it. It stays there in a real terminal, but not
    /// in the emulator, and the user's cursor is somewhere else.
    fn enter_alt(&mut self, cursor: (u16, u16)) {
        if let Some((rows, cols)) = self.take_last_size() {
            self.remember_lines();
            self.apply_size(rows, cols);
            self.resized_in_alt = true;
        }
        self.alt = true;
        if !self.parser.screen().alternate_screen() {
            // The emulator does not know mode 1047.
            self.parser.process(b"\x1b[?47h");
        }
        let go = format!("\x1b[{};{}H", cursor.0 + 1, cursor.1.min(self.cols - 1) + 1);
        self.parser.process(go.as_bytes());
        if self.sink.display == Display::Live {
            self.sink.write(format!("\x1b[?1049h{go}").as_bytes());
        }
    }

    /// `modes` are the ones the raw output has left the real terminal in.
    fn leave_alt(&mut self, modes: Modes, now_ms: f64) {
        self.alt = false;
        if self.parser.screen().alternate_screen() {
            self.parser.process(b"\x1b[?47l");
        }
        if self.sink.display == Display::Live {
            // Resetting the scroll region moves the cursor, and not every ConPTY notices that
            // leaving restores it.
            let region = if self.scanner.region { "\x1b[r" } else { "" };
            self.sink.write(format!("\x1b[0m{region}\x1b[?1049l").as_bytes());
            self.modes = modes;
            // It was passed on already, and may have been restored since.
            self.title_changed |= self.parser.callbacks_mut().title.take().is_some();
        }
        if std::mem::take(&mut self.resized_in_alt) {
            if self.conpty {
                // It paints the screen below anew, in the new size.
                self.start_relayout(now_ms);
            } else {
                self.adopt_screen(now_ms, false);
            }
        }
    }

    fn undo_leftovers(&mut self) {
        let undo = self.leftovers.take();
        self.sink.write(undo.as_bytes());
    }
}

impl OutputHandler for PtyTracker {
    fn on_bytes(&mut self, _stream: StreamKind, now_ms: f64, chunk: &[u8]) {
        self.last_output_ms = now_ms;
        self.resized_ms.get_or_insert(now_ms);
        let mut joined = std::mem::take(&mut self.utf8_tail);
        joined.extend_from_slice(chunk);
        let (chunk, tail) = joined.split_at(complete_utf8_len(&joined));
        self.utf8_tail = tail.to_vec();
        let mut raw: Vec<u8> = Vec::new();
        // Start of the bytes the emulator has not seen yet.
        let mut fed = 0usize;

        for (i, &b) in chunk.iter().enumerate() {
            if b == 0x1b || (b < 0x20 && self.scanner.is_idle()) {
                self.feed(&chunk[fed..i]);
                fed = i;
                self.end_row();
            } else if starts_char(b) && self.scanner.is_idle() {
                if !self.alt {
                    if self.before_char(now_ms, &chunk[fed..i]) {
                        fed = i;
                    }
                } else if self.gutter > 0 && self.is_raw() {
                    let end = char_end(chunk, i);
                    if self.wraps_in_alt(&chunk[fed..i], &chunk[i..end]) {
                        raw.extend_from_slice(b"\r\n");
                    }
                    fed = end;
                }
            }
            let seq = match self.scanner.step(b) {
                Step::Hold => continue,
                step @ (Step::Text | Step::Payload) if self.is_raw() => {
                    raw.push(b);
                    if step == Step::Text && b == b'\t' && self.alt && self.gutter > 0 {
                        self.feed(&chunk[fed..=i]);
                        fed = i + 1;
                        raw.extend_from_slice(self.keep_in_alt(b"\t").1.as_bytes());
                    }
                    continue;
                }
                Step::Payload => continue,
                Step::Text => {
                    self.homed &= b < 0x20;
                    // The row below can be one that is painted over as well.
                    self.scanner.landed |= b == b'\n' && self.paints_over;
                    if b == 0x07 && self.sink.display == Display::Live {
                        self.sink.write(b"\x07");
                    }
                    match self.repaint {
                        Repaint::Wipe { .. } if !matches!(b, b'\r' | b'\n') => {
                            self.repaint = Repaint::None;
                        }
                        Repaint::Relayout { .. } if self.repaint_complete() => {
                            self.feed(&chunk[fed..i]);
                            fed = i;
                            self.adopt_screen(now_ms, true);
                        }
                        _ => {}
                    }
                    continue;
                }
                Step::Seq(seq) => seq,
            };
            let start = (i + 1).saturating_sub(self.scanner.sequence().len()).max(fed);
            let end = i + 1;
            let mut forward = self.is_raw();
            match seq {
                Seq::AltEnter if !self.alt => {
                    self.feed(&chunk[fed..start]);
                    self.sync_before_sequence(now_ms);
                    let cursor = self.parser.screen().cursor_position();
                    self.feed(&chunk[start..end]);
                    fed = end;
                    self.enter_alt(cursor);
                }
                Seq::AltLeave if self.alt => {
                    self.feed(&chunk[fed..end]);
                    fed = end;
                    forward = self.sink.display == Display::Raw;
                    self.sink.write(&std::mem::take(&mut raw));
                    self.leave_alt(Modes::of(self.parser.screen()), now_ms);
                }
                Seq::Reset if self.alt => {
                    self.feed(&chunk[fed..start]);
                    let modes = Modes::of(self.parser.screen());
                    self.feed(&chunk[start..end]);
                    fed = end;
                    forward = self.sink.display == Display::Raw;
                    self.sink.write(&std::mem::take(&mut raw));
                    self.undo_leftovers();
                    self.leave_alt(modes, now_ms);
                    self.clear_screen(now_ms);
                }
                Seq::Reset | Seq::EraseAll | Seq::EraseBelow if !self.alt => {
                    self.feed(&chunk[fed..start]);
                    // Spinners also erase below the cursor, and can be in the first row.
                    if seq != Seq::EraseBelow || self.is_at_home() {
                        self.sync_before_sequence(now_ms);
                        self.clear_screen(now_ms);
                    }
                    self.feed(&chunk[start..end]);
                    fed = end;
                }
                Seq::Home if !self.alt => {
                    self.feed(&chunk[fed..start]);
                    let seq = self.scanner.sequence().to_vec();
                    self.on_home(now_ms, &seq[..]);
                    fed = end;
                }
                Seq::EraseLine
                    if !self.alt
                        && (self.repaint != Repaint::None || !self.next_sizes.is_empty()) =>
                {
                    self.feed(&chunk[fed..start]);
                    let seq = self.scanner.sequence().to_vec();
                    self.on_erase_line(now_ms, &seq);
                    fed = end;
                }
                Seq::SetSize => {
                    // The user's window keeps its size, whatever the child has been told.
                    forward = self.sink.display == Display::Raw;
                }
                Seq::Query => {
                    self.feed(&chunk[fed..end]);
                    fed = end;
                    let replies = std::mem::take(&mut self.parser.callbacks_mut().replies);
                    if self.terminal_answers() {
                        // It sees the query and answers it itself.
                    } else {
                        self.replies.extend(replies);
                        // Nobody would read the answer of the real terminal.
                        forward &= !self.sink.is_terminal;
                    }
                }
                Seq::Alias(known) => {
                    self.feed(&chunk[fed..start]);
                    // Cancels the sequence if the emulator has seen the beginning of it.
                    self.feed(b"\x18");
                    self.feed(known);
                    fed = end;
                }
                Seq::Win32Input => forward = false,
                _ => {}
            }
            if forward {
                self.leftovers.track(self.scanner.sequence());
                let (mut before, mut after) = (String::new(), String::new());
                if self.alt && self.gutter > 0 && seq == Seq::Other {
                    self.feed(&chunk[fed..end]);
                    fed = end;
                    (before, after) = self.keep_in_alt(self.scanner.sequence());
                }
                raw.extend_from_slice(before.as_bytes());
                raw.extend_from_slice(self.scanner.held());
                raw.extend_from_slice(after.as_bytes());
            } else if self.sink.display == Display::Live && !self.alt {
                let undo = self.leftovers.settle(self.scanner.sequence());
                self.sink.write(undo.as_bytes());
            }
        }

        self.feed(&chunk[fed..]);
        self.sink.write(&raw);
        // In the middle of a repaint the screen is in a state nobody is meant to see.
        if self.repaint == Repaint::None {
            self.sync(now_ms);
        }
    }

    fn on_tick(&mut self, now_ms: f64, active: &dyn Fn() -> String) {
        let quiet = now_ms - self.last_output_ms;
        if self.repaint != Repaint::None && !self.alt {
            let unfinished = self.repaint == Repaint::Relayout { last_row: false };
            let paused = quiet >= REPAINT_TIMEOUT_MS && self.next_sizes.is_empty() && !unfinished;
            if paused || now_ms - self.repaint_ms >= REPAINT_MAX_MS {
                self.end_repaint(now_ms);
            }
        }
        let resized_ms = *self.resized_ms.get_or_insert(now_ms);
        if now_ms - resized_ms >= RESIZE_TIMEOUT_MS {
            if let Some((rows, cols)) = self.take_last_size() {
                self.resize_now(rows, cols, now_ms);
            }
        }
        if self.sink.display != Display::Live
            || self.gutter == 0
            || self.alt
            || quiet < STATUS_AFTER_MS
        {
            return;
        }
        let abs = self.cursor_abs;
        let Some(row) = abs.checked_sub(self.base).and_then(|i| self.rows.get(i as usize)) else {
            return;
        };
        if row.committed || !self.is_reachable(abs) {
            return;
        }
        let blank = row.is_blank();
        let mut out = String::new();
        self.move_to(abs, &mut out);
        out.push('\r');
        out.push_str(WRAP_OFF);
        out.push_str(&self.style.first(self.rec.since_last(now_ms)));
        if blank {
            let dots = if self.style.ascii { "..." } else { "⋯" };
            let what = strip_ansi(&active(), 200);
            let text = if what.is_empty() { dots.to_string() } else { format!("{dots} {what}") };
            let room = self.cols.min(self.outer_cols.saturating_sub(self.gutter));
            let text = truncate_display_width(&text, usize::from(room).saturating_sub(1));
            out.push_str(&self.style.dim(&text));
            out.push_str("\x1b[K");
            self.status_row = Some(abs);
        }
        out.push_str(WRAP_ON);
        self.place_cursor(&mut out);
        self.sink.write(out.as_bytes());
    }

    fn finish(&mut self, now_ms: f64) {
        let tail = std::mem::take(&mut self.utf8_tail);
        if self.is_raw() {
            self.sink.write(&tail);
        }
        self.feed(&tail);
        self.undo_leftovers();
        if self.alt {
            self.leave_alt(Modes::of(self.parser.screen()), now_ms);
        }
        self.end_repaint(now_ms);
        self.sync(now_ms);
        self.discard_erased(f64::INFINITY);
        self.uncover();
        let mut out = String::new();
        let last = self.rows.iter().rposition(Row::is_output);
        if let Some(last) = last {
            self.close_rows(last, now_ms, &mut out);
        }
        match self.sink.display {
            Display::Live => {
                // Leave the cursor at the start of the first free row.
                let end = self.base + last.map_or(0, |l| l as u64 + 1);
                self.move_to(end.max(self.outer_floor), &mut out);
                // Nothing was painted below the first row, and what is there is not ours.
                out.push_str(if self.outer_max > 0 { "\r\x1b[J" } else { "\r" });
                self.modes.transition(&Modes::DEFAULT, &mut out);
                self.modes = Modes::DEFAULT;
            }
            Display::Raw => {
                let screen = self.parser.screen();
                Modes::of(screen).transition(&Modes::DEFAULT, &mut out);
                if self.sink.is_terminal && screen.cursor_position().1 > 0 {
                    out.push_str("\x1b[0m\r\n");
                }
            }
            Display::Log if std::mem::take(&mut self.log_open) => out.push('\n'),
            Display::Log | Display::Hidden => {}
        }
        self.sink.write(out.as_bytes());
    }

    fn take_replies(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.replies)
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        if self.unsynced && self.repaint == Repaint::None {
            self.sync(self.last_output_ms);
        }
        self.outer_cols = cols;
        self.outer_rows = rows;
        let cols = cols.saturating_sub(self.gutter).max(MIN_COLS);
        let rows = rows.max(MIN_ROWS);
        if self.alt {
            self.remember_lines();
            self.apply_size(rows, cols);
            self.resume_parser();
            self.resized_in_alt = true;
            return;
        }
        // The terminal has wrapped its rows anew, only the cursor's row is certain.
        self.anchor(self.cursor_abs);
        self.status_row = None;
        if let Some(row) = self.rows.get_mut((self.cursor_abs - self.base) as usize) {
            row.dirty = true;
        }
        if !self.conpty {
            self.resize_now(rows, cols, self.last_output_ms);
            return;
        }
        let size = self.parser.screen().size();
        let last = self.next_sizes.back().copied().unwrap_or((size.0.get(), size.1.get()));
        if last != (rows, cols) {
            self.next_sizes.push_back((rows, cols));
            self.resized_ms = None;
        }
    }

    /// There is only one stream, whatever it is called.
    fn reader_gone(&self, _stream: StreamKind) -> bool {
        self.sink.gone
    }

    fn take_output(&mut self) -> RecordedOutput {
        self.rec.take()
    }
}

/// A printable character begins with this byte.
fn starts_char(b: u8) -> bool {
    b >= 0x20 && !is_continuation(b)
}

fn is_continuation(b: u8) -> bool {
    b & 0xc0 == 0x80
}

/// The end of the character at `start`.
fn char_end(bytes: &[u8], start: usize) -> usize {
    start + 1 + bytes[start + 1..].iter().take_while(|&&b| is_continuation(b)).count()
}

/// Append a row to the line it continues.
fn append_row(line: &mut String, row: &str) {
    // A wide character that did not fit into the last column has left a blank there.
    let is_wide = row.chars().next().and_then(UnicodeWidthChar::width) == Some(2);
    if is_wide && line.ends_with(' ') {
        line.pop();
    }
    line.push_str(row);
}

/// Nothing can be seen in the row from this column on.
fn is_blank_from(screen: &vt100::Screen, row: u16, col: u16) -> bool {
    (col..screen.size().1.get()).all(|c| screen.cell(row, c).is_none_or(|cell| !is_visible(cell)))
}

/// The row is filled up to the edge with a background colour that the row below does not begin
/// with, so it is the last one of a pane and not the beginning of a longer line.
fn pane_ends_in(screen: &vt100::Screen, row: u16) -> bool {
    let last = screen.cell(row, screen.size().1.get() - 1);
    let (Some(last), Some(next)) = (last, screen.cell(row + 1, 0)) else { return false };
    matches!(last.contents(), "" | " ")
        && last.bgcolor() != vt100::Color::Default
        && last.bgcolor() != next.bgcolor()
}

/// The colour of the text does not matter for a blank.
fn is_visible(cell: &vt100::Cell) -> bool {
    !matches!(cell.contents(), "" | " ")
        || cell.is_wide_continuation()
        || cell.bgcolor() != vt100::Color::Default
        || cell.underline()
        || cell.inverse()
}

/// Convert one emulated row into text, trimming invisible blanks at the end.
fn extract_row(screen: &vt100::Screen, row: u16, wraps: bool) -> RowContent {
    let mut plain = String::new();
    let mut ansi = String::new();
    let mut current = String::new();
    let mut width = 0u16;
    // Lengths up to the last cell that is actually visible.
    let (mut keep_plain, mut keep_ansi, mut keep_width) = (0, 0, 0);

    for col in 0..screen.size().1.get() {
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
        for s in [&mut plain, &mut ansi] {
            match text.strip_prefix(REPLACEMENT_STAND_IN) {
                Some(marks) => {
                    s.push(char::REPLACEMENT_CHARACTER);
                    s.push_str(marks);
                }
                None => s.push_str(text),
            }
        }
        width += 1;
        if is_visible(cell) || (wraps && cell.has_contents()) {
            keep_plain = plain.len();
            keep_ansi = ansi.len();
            keep_width = width;
        }
    }
    plain.truncate(keep_plain);
    ansi.truncate(keep_ansi);
    let last = screen.cell(row, screen.size().1.get() - 1);
    let is_pane = plain.ends_with(' ')
        && last.is_some_and(|cell| is_visible(cell) && cell.bgcolor() != vt100::Color::Default);
    RowContent { plain, ansi, width: keep_width, is_pane }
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

#[cfg(test)]
mod random_programs;
#[cfg(test)]
mod tests;

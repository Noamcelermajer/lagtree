//! The tracker's output is fed into a second emulator that stands for the user's
//! terminal. What ends up there is compared with what the child printed.

use std::sync::{Arc, Mutex};

use super::super::test_util::{self, options, Buffer, Random};
use super::*;
use crate::model::TimedLine;

const COLS: u16 = 50;
pub(super) const ROWS: u16 = 8;
pub(super) const INNER: usize = (COLS - GUTTER_WIDTH) as usize;

/// The user's terminal, with everything that scrolled off its top.
#[derive(Default)]
struct Scrollback(Vec<String>);

impl vt100::Callbacks for Scrollback {
    fn on_scroll(&mut self, row: vt100::capture::RowContents<'_>, alternate_screen: bool) {
        if !alternate_screen {
            let mut text = String::new();
            let _ = row.write_formatted_basic(&mut text, &mut Default::default());
            let plain: String = vt100::capture::basic_formatted_to_plain(&text).collect();
            self.0.push(plain.trim_end().to_string());
        }
    }
}

pub(super) struct Terminal {
    parser: vt100::Parser<Scrollback>,
}

impl Terminal {
    fn new(cols: u16, rows: u16) -> Self {
        let size = |n| NonZeroU16::new(n).unwrap();
        let parser =
            vt100::Parser::new_with_callbacks(size(rows), size(cols), 0, Scrollback::default());
        Self { parser }
    }

    /// All rows from the first one ever written to the last one with text.
    pub fn rows(&self) -> Vec<String> {
        let (_, cols) = self.parser.screen().size();
        let mut all = self.parser.callbacks().0.clone();
        all.extend(self.parser.screen().rows(0, cols.get()).map(|row| row.trim_end().to_string()));
        while all.last().is_some_and(String::is_empty) {
            all.pop();
        }
        all
    }
}

pub(super) struct Rig {
    tracker: PtyTracker,
    written: Arc<Mutex<Vec<u8>>>,
    pub terminal: Terminal,
}

impl Rig {
    pub fn new(display: Display) -> Self {
        Self::sized(display, COLS, ROWS)
    }

    fn sized(display: Display, cols: u16, rows: u16) -> Self {
        let mut opts = options(cols, rows);
        opts.gutter = display != Display::Raw;
        opts.summary_only = display == Display::Hidden;
        let (buffer, written) = Buffer::new();
        let sink = Sink::new(Box::new(buffer), display, display == Display::Live);
        Self { tracker: PtyTracker::new(&opts, sink), written, terminal: Terminal::new(cols, rows) }
    }

    pub fn feed(&mut self, now_ms: f64, bytes: &[u8]) {
        self.tracker.on_bytes(StreamKind::Pty, now_ms, bytes);
        self.flush();
    }

    pub fn tick(&mut self, now_ms: f64, active: &str) {
        self.tracker.on_tick(now_ms, &|| active.to_string());
        self.flush();
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        self.tracker.resize(cols, rows);
        let n = |n| NonZeroU16::new(n).unwrap();
        self.terminal.parser.set_size(n(rows), n(cols));
    }

    /// Hand new output to the user's terminal and return it.
    fn flush(&mut self) -> String {
        let bytes = std::mem::take(&mut *self.written.lock().unwrap());
        self.terminal.parser.process(&bytes);
        String::from_utf8_lossy(&bytes).into_owned()
    }

    pub fn finish(&mut self, now_ms: f64) -> Vec<TimedLine> {
        self.tracker.finish(now_ms);
        self.flush();
        self.tracker.take_output().lines
    }

    /// Rows of the user's terminal without the gutter.
    fn text_rows(&self) -> Vec<String> {
        let gutter = usize::from(GUTTER_WIDTH);
        let rows = self.terminal.rows();
        let mut rows: Vec<String> = rows.iter().map(|r| r.chars().skip(gutter).collect()).collect();
        while rows.last().is_some_and(String::is_empty) {
            rows.pop();
        }
        rows
    }
}

fn texts(lines: &[TimedLine]) -> Vec<&str> {
    lines.iter().map(|l| l.text.as_str()).collect()
}

/// What the child would have shown on a terminal of its own.
fn reference(bytes: &[u8]) -> Vec<String> {
    let mut plain = Terminal::new(INNER as u16, ROWS);
    plain.parser.process(bytes);
    plain.rows()
}

/// Cut `bytes` whole, into single bytes, and a few times at random.
fn splits(bytes: &[u8]) -> Vec<Vec<&[u8]>> {
    let mut all = vec![vec![bytes], bytes.chunks(1).collect()];
    let mut random = Random::new(bytes.len() as u64 + 1);
    for _ in 0..12 {
        let mut rest = bytes;
        let mut parts = Vec::new();
        while !rest.is_empty() {
            let n = (random.below(17) + 1).min(rest.len());
            parts.push(&rest[..n]);
            rest = &rest[n..];
        }
        all.push(parts);
    }
    // Every single position as the only border.
    if bytes.len() < 400 {
        all.extend((1..bytes.len()).map(|i| vec![&bytes[..i], &bytes[i..]]));
    }
    all
}

/// Run `bytes` through the tracker in all kinds of chunks. The recorded lines and the
/// user's screen must not depend on them. Returns both.
fn run_split(bytes: &[u8]) -> (Vec<String>, Vec<String>) {
    let mut first: Option<(Vec<String>, Vec<String>)> = None;
    for parts in splits(bytes) {
        let mut rig = Rig::new(Display::Live);
        for part in &parts {
            rig.feed(100.0, part);
        }
        let lines = rig.finish(200.0);
        let got = (lines.iter().map(|l| l.text.clone()).collect(), rig.text_rows());
        match &first {
            None => first = Some(got),
            Some(want) => {
                let sizes: Vec<usize> = parts.iter().map(|p| p.len()).collect();
                assert_eq!(&got, want, "chunks {sizes:?}");
            }
        }
    }
    first.unwrap()
}

/// For output that never clears the screen: recorded lines as given, and the user sees
/// exactly what a terminal without lagtree would show.
fn check(bytes: &[u8], want_lines: &[&str]) {
    let (lines, rows) = run_split(bytes);
    assert_eq!(lines, want_lines);
    assert_eq!(rows, reference(bytes));
}

#[test]
fn plain_lines_and_blank_lines() {
    check(b"one\r\ntwo\r\n\r\n\r\nthree\r\n", &["one", "two", "", "", "three"]);
    check(b"", &[]);
    check(b"no newline", &["no newline"]);
    check(b"one\r\nno newline", &["one", "no newline"]);
}

#[test]
fn progress_bar_is_one_line() {
    check(b"10%\r50%\r100%\r\ndone\r\n", &["100%", "done"]);
    check(b"10%\r50%\r100%", &["100%"]);
    check(b"working\r\x1b[Kdone\r\n", &["done"]);
    check(b"\rabc\rX\r\n", &["Xbc"]);
}

#[test]
fn several_lines_redrawn_in_place() {
    check(
        b"a 0%\r\nb 0%\r\n\x1b[2A\x1b[2Ka 50%\r\n\x1b[2Kb 50%\r\n\x1b[2Aa 100%\r\nb 100%\r\nend\r\n",
        &["a 100%", "b 100%", "end"],
    );
    // Only the upper line changes, the cursor comes back with an escape sequence.
    check(b"x\r\ny\r\nz\r\n\x1b[3Ax2\x1b[3B\rend", &["x2", "y", "z", "end"]);
}

#[test]
fn longer_than_several_screens() {
    let mut text = String::new();
    let mut want = Vec::new();
    for i in 0..45 {
        let line = format!("line {i} {}", "=".repeat(i % 30));
        text.push_str(&line);
        text.push_str("\r\n");
        want.push(line);
    }
    let want: Vec<&str> = want.iter().map(|s| s.trim_end()).collect();
    check(text.as_bytes(), &want);
}

#[test]
fn lines_at_and_over_the_width() {
    let exact = "x".repeat(INNER);
    let over = "y".repeat(INNER + 1);
    let long = "z".repeat(INNER * 3 + 5);
    check(
        format!("{exact}\r\n{over}\r\n{long}\r\nend\r\n").as_bytes(),
        &[&exact, &over, &long, "end"],
    );
    // The space at the wrap is part of the line.
    let spaced = format!("{} tail", "w".repeat(INNER - 1));
    check(format!("{spaced}\r\n").as_bytes(), &[&spaced]);
}

#[test]
fn wrapped_line_taller_than_the_screen() {
    let long: String =
        (0..INNER * (ROWS as usize + 4)).map(|i| (b'a' + (i % 26) as u8) as char).collect();
    let (lines, rows) = run_split(format!("top\r\n{long}\r\nend\r\n").as_bytes());
    assert_eq!(lines.len(), 3);
    assert!(lines[1].starts_with(&long[..200]) && lines[1].ends_with('…'));
    assert_eq!(rows[1..rows.len() - 1].concat(), long);
}

#[test]
fn redrawing_a_wrapped_line_keeps_all_of_it() {
    let a = format!("{}A tail one", "a".repeat(INNER - 1));
    let b = format!("{}B tail two", "b".repeat(INNER - 1));
    check(format!("{a}\r\n\x1b[2A{b}\r\nend\r\n").as_bytes(), &[&b, "end"]);
}

#[test]
fn unicode_survives_any_split() {
    check("日本語 ok\r\nפתיחה وصول\r\n".as_bytes(), &["日本語 ok", "פתיחה وصول"]);
    check("e\u{301} a\u{308}\r\n".as_bytes(), &["e\u{301} a\u{308}"]);
    check(
        "👨\u{200d}👩\u{200d}👧 family\r\n❤\u{fe0f} x\r\n".as_bytes(),
        &["👨\u{200d}👩\u{200d}👧 family", "❤\u{fe0f} x"],
    );
    // A wide character that does not fit into the last column. The emulator does not
    // tell that this row wrapped, so it is recorded as two lines.
    let x = "x".repeat(INNER - 1);
    check(format!("{x}界界\r\n").as_bytes(), &[&x, "界界"]);
}

#[test]
fn control_and_invalid_bytes() {
    check(b"a\0b\x07c\x01\r\n", &["abc"]);
    check(b"ab\x08c\r\n", &["ac"]);
    check(b"a\tb\r\n", &["a       b"]);
    let (lines, rows) = run_split(b"caf\xe9 \xff\xfe \xe2\x82 x\r\n\xf0\x9f");
    assert_eq!(lines, ["caf\u{fffd} \u{fffd}\u{fffd} \u{fffd} x", "\u{fffd}"]);
    // The emulator that plays the user's terminal does not show U+FFFD.
    assert_eq!(rows, ["caf   x"]);
}

#[test]
fn colours_span_lines() {
    let bytes = b"\x1b[31mred\r\nstill red\x1b[0m\r\nplain\r\n";
    check(bytes, &["red", "still red", "plain"]);
    for parts in splits(bytes) {
        let mut rig = Rig::new(Display::Live);
        parts.iter().for_each(|p| rig.feed(0.0, p));
        rig.finish(0.0);
        let screen = rig.terminal.parser.screen();
        let fg = |row| screen.cell(row, GUTTER_WIDTH).unwrap().fgcolor();
        assert_eq!(fg(0), vt100::Color::Idx(1));
        assert_eq!(fg(1), vt100::Color::Idx(1));
        assert_eq!(fg(2), vt100::Color::Default);
    }
}

#[test]
fn erased_cells_with_a_colour_are_not_a_change() {
    let mut text = String::new();
    for i in 0..30 {
        text.push_str(&format!("\x1b[32mline {i}\x1b[K\x1b[0m\r\n"));
    }
    for parts in splits(text.as_bytes()) {
        let mut rig = Rig::new(Display::Live);
        parts.iter().for_each(|p| rig.feed(0.0, p));
        let lines = rig.finish(0.0);
        assert_eq!(lines.len(), 30);
        assert!(lines.iter().all(|l| l.redraws == 0), "{lines:?}");
    }
}

#[test]
fn clearing_keeps_what_was_printed_before() {
    for clear in [
        "\x1b[2J\x1b[H",
        "\x1b[H\x1b[2J",
        "\x1b[H\x1b[J",
        "\x1b[H\x1b[2J\x1b[3J",
        "\x1b[2J\x1b[3J\x1b[H",
        "\x1b[3J\x1b[2J\x1b[H",
        "\x1bc",
    ] {
        let (lines, rows) = run_split(format!("one\r\ntwo\r\n{clear}three\r\n").as_bytes());
        assert_eq!(lines, ["one", "two", "three"], "{clear:?}");
        assert_eq!(rows, ["one", "two", "three"], "{clear:?}");
    }
}

#[test]
fn erasing_the_scrollback_is_not_a_clear() {
    check(b"one\r\ntwo\r\n\x1b[3Jthree\r\n", &["one", "two", "three"]);
}

/// ConPTY never sends an erase command for `cls`, it erases line by line.
#[test]
fn conpty_clears_line_by_line() {
    let wipe = format!("\x1b[?25l\x1b[H{}\x1b[K", "\x1b[K\r\n".repeat(ROWS as usize - 1));
    for tail in ["\x1b[2;1H\x1b[?25h\x1b[3J\x1b[H", "\x1b[H\x1b[?25h"] {
        let (lines, rows) = run_split(format!("one\r\ntwo\r\n{wipe}{tail}three\r\n").as_bytes());
        assert_eq!(lines, ["one", "two", "three"]);
        assert_eq!(rows, ["one", "two", "three"]);
    }
}

#[test]
fn frames_of_a_constantly_clearing_program_replace_each_other() {
    let mut rig = Rig::new(Display::Live);
    rig.feed(0.0, b"start\r\n");
    for i in 0..10 {
        rig.feed(100.0 * f64::from(i) + 50.0, format!("\x1b[2J\x1b[Hframe {i}\r\n").as_bytes());
    }
    assert_eq!(texts(&rig.finish(1100.0)), ["start", "frame 9"]);
    assert_eq!(rig.text_rows(), ["start", "frame 9"]);
}

#[test]
fn footer_below_a_scroll_region() {
    let mut text = format!("\x1b[1;{}r\x1b[{ROWS};1Hfooter\x1b[1;1H", ROWS - 1);
    for i in 0..20 {
        text.push_str(&format!("line {i}\r\n"));
    }
    let (lines, rows) = run_split(text.as_bytes());
    assert_eq!(rows, reference(text.as_bytes()));
    let want: Vec<String> = (0..20).map(|i| format!("line {i}")).collect();
    assert_eq!(lines[..20], want);
    assert_eq!(lines[20..], ["", "footer"]);
}

#[test]
fn scroll_region_below_a_header() {
    let mut text = format!("header\r\n\x1b[2;{ROWS}r\x1b[2;1H");
    for i in 0..20 {
        text.push_str(&format!("line {i}\r\n"));
    }
    let (_, rows) = run_split(text.as_bytes());
    assert_eq!(rows, reference(text.as_bytes()));
}

#[test]
fn alternate_screen_is_passed_through_and_not_recorded() {
    for (enter, leave) in
        [("\x1b[?1049h", "\x1b[?1049l"), ("\x1b[?47h", "\x1b[?47l"), ("\x1b[?1047h", "\x1b[?1047l")]
    {
        let text = format!("before\r\n{enter}\x1b[H\x1b[2JEDITOR\r\nmore{leave}\r\nafter\r\n");
        let (lines, rows) = run_split(text.as_bytes());
        assert!(!lines.iter().any(|l| l.contains("EDITOR") || l.contains("more")), "{lines:?}");
        assert_eq!(lines.first().unwrap(), "before");
        assert_eq!(lines.last().unwrap(), "after");
        assert!(!rows.iter().any(|r| r.contains("EDITOR")), "{rows:?}");
    }
    let mut rig = Rig::new(Display::Live);
    rig.feed(0.0, b"before\r\n\x1b[?1049h\x1b[HEDITOR");
    assert!(rig.terminal.parser.screen().alternate_screen());
    assert!(rig.terminal.parser.screen().contents().starts_with("EDITOR"));
    // No status line on top of a full-screen program.
    rig.tick(5_000.0, "vim");
    assert!(!rig.terminal.parser.screen().contents().contains("vim"));
}

/// The real terminal is wider than the one the program knows.
#[test]
fn full_screen_programs_wrap_where_their_screen_ends() {
    let full = "x".repeat(INNER);
    let almost = &full[1..];
    for text in [
        format!("\x1b[H{full}next\r\n{full}\r\nend"),
        format!("\x1b[8;1H{full}{full}y"),
        // Characters of no width stay with the one before, wide ones need two columns.
        format!("\x1b[H{full}\u{301}y\r\n{almost}日本"),
    ] {
        let mut plain = Terminal::new(INNER as u16, ROWS);
        plain.parser.process(b"\x1b[?1049h");
        plain.parser.process(text.as_bytes());
        for parts in splits(text.as_bytes()) {
            let mut rig = Rig::new(Display::Live);
            rig.feed(0.0, b"\x1b[?1049h");
            parts.iter().for_each(|p| rig.feed(0.0, p));
            assert_eq!(rig.terminal.rows(), plain.rows(), "{text:?}");
        }
    }
    // Without automatic wrapping the program does not expect a new row.
    let mut rig = Rig::new(Display::Live);
    rig.feed(0.0, b"\x1b[?1049h\x1b[?7l");
    rig.tracker.on_bytes(StreamKind::Pty, 0.0, format!("{full}y").as_bytes());
    assert_eq!(rig.flush(), format!("{full}y"));
    let again = format!("\x1b[?7h\x1b[H{full}y");
    rig.tracker.on_bytes(StreamKind::Pty, 0.0, again.as_bytes());
    assert!(rig.flush().ends_with(&format!("{full}\r\ny")));
}

/// Real terminals leave the cursor where it is, and ConPTY relies on that.
#[test]
fn a_full_screen_program_starts_at_its_own_cursor() {
    for (before, cursor) in [("", "\x1b[1;1H"), ("one\r\nab", "\x1b[2;3H")] {
        let mut rig = Rig::new(Display::Live);
        rig.feed(0.0, before.as_bytes());
        rig.tracker.on_bytes(StreamKind::Pty, 0.0, b"\x1b[?1049h\x1b[2JTOP");
        assert_eq!(rig.flush(), format!("\x1b[?1049h{cursor}\x1b[2JTOP"));
        assert!(rig.tracker.parser.screen().contents().ends_with("TOP"));
        let (row, col) = rig.tracker.parser.screen().cursor_position();
        assert_eq!(format!("\x1b[{};{}H", row + 1, col - 2), cursor);
    }
}

#[test]
fn resetting_the_terminal_leaves_the_alternate_screen() {
    let text = b"before\r\n\x1b[?1049h\x1b[HEDITOR\x1bcafter\r\n";
    let (lines, rows) = run_split(text);
    assert_eq!(lines, ["before", "after"]);
    assert_eq!(rows, ["before", "after"]);
}

#[test]
fn modes_are_mirrored_and_restored() {
    let mut rig = Rig::new(Display::Live);
    rig.feed(0.0, b"\x1b[?25l\x1b[?2004h\x1b[?1h\x1b=\x1b[?1000h\x1b[?1006hx");
    let screen = rig.terminal.parser.screen();
    assert!(screen.hide_cursor() && screen.bracketed_paste() && screen.application_cursor());
    rig.finish(1.0);
    let screen = rig.terminal.parser.screen();
    assert_eq!(Modes::of(screen), Modes::DEFAULT);

    // The same if the child dies inside the alternate screen.
    let mut rig = Rig::new(Display::Live);
    rig.feed(0.0, b"a\r\n\x1b[?1049h\x1b[?25l\x1b[2;4r\x1b[?1002hEDITOR");
    rig.finish(1.0);
    let screen = rig.terminal.parser.screen();
    assert!(!screen.alternate_screen());
    assert_eq!(Modes::of(screen), Modes::DEFAULT);
    assert_eq!(rig.text_rows(), ["a"]);
}

#[test]
fn terminal_queries_are_answered() {
    for parts in splits(b"\x1b[3;5H\x1b[6n\x1b[c\x1b[5n") {
        let mut rig = Rig::new(Display::Live);
        let mut replies = Vec::new();
        for part in parts {
            rig.feed(0.0, part);
            replies.extend(rig.tracker.take_replies());
        }
        assert_eq!(replies, b"\x1b[3;5R\x1b[?1;2c\x1b[0n");
        assert!(rig.tracker.take_replies().is_empty());
    }
}

#[test]
fn status_line_comes_and_goes() {
    let mut rig = Rig::new(Display::Live);
    rig.feed(100.0, b"building\r\n");
    rig.tick(200.0, "rustc");
    assert_eq!(rig.text_rows(), ["building"]);
    rig.tick(1_100.0, "rustc ×3");
    assert_eq!(rig.terminal.rows(), [" +0.10s │ building", " +1.00s │ ⋯ rustc ×3"]);
    rig.tick(3_100.0, "link");
    assert_eq!(rig.terminal.rows()[1], " +3.00s │ ⋯ link");
    rig.feed(4_100.0, b"done\r\n");
    assert_eq!(rig.terminal.rows(), [" +0.10s │ building", " +4.00s │ done"]);
    rig.tick(9_000.0, "x");
    rig.finish(9_100.0);
    assert_eq!(rig.terminal.rows(), [" +0.10s │ building", " +4.00s │ done"]);
    assert_eq!(rig.terminal.parser.screen().cursor_position(), (2, 0));
}

#[test]
fn status_gutter_keeps_an_unfinished_line() {
    let mut rig = Rig::new(Display::Live);
    rig.feed(100.0, b"Password: ");
    rig.tick(2_500.0, "ssh");
    assert_eq!(rig.terminal.rows(), [" +2.50s │ Password:"]);
    assert_eq!(rig.terminal.parser.screen().cursor_position(), (0, 20));
    rig.feed(2_600.0, b"\r\nok\r\n");
    let lines = rig.finish(2_600.0);
    assert_eq!(rig.terminal.rows(), [" +0.10s │ Password:", " +2.50s │ ok"]);
    assert_eq!(lines[1].delta_ms, 2_500.0);
}

#[test]
fn time_belongs_to_the_line_that_was_waited_for() {
    let mut rig = Rig::new(Display::Live);
    rig.feed(1_000.0, b"Compiling");
    rig.feed(4_000.0, b" done\r\n");
    rig.feed(4_500.0, b"\r\n");
    rig.feed(6_000.0, b"10%");
    rig.feed(7_000.0, b"\r100%");
    rig.feed(7_100.0, b"\r\n");
    let lines = rig.finish(7_200.0);
    let got: Vec<_> =
        lines.iter().map(|l| (l.text.as_str(), l.ts_ms, l.delta_ms, l.redraws)).collect();
    assert_eq!(
        got,
        [
            ("Compiling done", 4_000.0, 4_000.0, 0),
            ("", 4_500.0, 500.0, 0),
            ("100%", 7_000.0, 2_500.0, 1),
        ]
    );
}

/// Feed each text at its time and return `(text, time, delta)` of every recorded line.
fn timed(rig: &mut Rig, writes: &[(f64, &str)]) -> Vec<(String, f64, f64)> {
    writes.iter().for_each(|(ms, text)| rig.feed(*ms, text.as_bytes()));
    let lines = rig.finish(writes.last().unwrap().0);
    lines.into_iter().map(|l| (l.text, l.ts_ms, l.delta_ms)).collect()
}

fn line(text: &str, ts_ms: f64, delta_ms: f64) -> (String, f64, f64) {
    (text.to_string(), ts_ms, delta_ms)
}

/// Sequences ConPTY sends when a wrapped spinner is replaced: it prints over the old rows.
#[test]
fn a_line_printed_over_a_wrapped_one_does_not_continue() {
    let long = "p".repeat(INNER + 5);
    let full = "d".repeat(INNER);
    let blanks = " ".repeat(INNER);
    for (over, want) in [
        (format!("\x1b[2;1H{blanks}\r\n\x1b[K\x1b[2;1Hdone\r\n"), "done"),
        (format!("\x1b[2;1H{full}\r\n\x1b[K"), &full),
        (format!("\x1b[2;1H{full}\x1b[m\r\n\x1b[K"), &full),
    ] {
        let writes = [(0.0, "start\r\n"), (100.0, &long), (200.0, &over), (900.0, "next\r\n")];
        let mut rig = Rig::new(Display::Live);
        let lines = timed(&mut rig, &writes);
        let want_lines =
            [line("start", 0.0, 0.0), line(want, 200.0, 200.0), line("next", 900.0, 700.0)];
        assert_eq!(lines, want_lines);
        let rows = [" +0.00s │ start", &format!(" +0.20s │ {want}"), " +0.70s │ next"];
        assert_eq!(rig.terminal.rows(), rows);
    }
}

fn conpty_rig() -> Rig {
    let mut rig = Rig::new(Display::Live);
    rig.tracker.conpty = true;
    rig
}

/// ConPTY erases the progress pane of PowerShell with blanks that wrap over several rows.
#[test]
fn lines_printed_over_a_run_of_blanks_stay_separate() {
    let erase = format!("\x1b[2;1H{}\x1b[2;1H", " ".repeat(INNER * 3));
    let long = "l".repeat(INNER - 5);
    for first in ["first", &long] {
        let printed = format!("{first}\r\n");
        let writes = [
            (0.0, "head\r\n"),
            (500.0, &erase),
            (1_000.0, &printed),
            (2_000.0, "second\r\n"),
            (3_000.0, "third\r\n"),
        ];
        let want = [
            line("head", 0.0, 0.0),
            line(first, 1_000.0, 1_000.0),
            line("second", 2_000.0, 1_000.0),
            line("third", 3_000.0, 1_000.0),
        ];
        assert_eq!(timed(&mut conpty_rig(), &writes), want);
    }
}

#[test]
fn colours_go_on_after_a_run_of_blanks() {
    let erase = format!("\x1b[2;1H{}\x1b[31m\x1b[2;1H", " ".repeat(INNER * 3));
    let mut rig = Rig::new(Display::Live);
    rig.feed(0.0, format!("head\r\n{erase}red\r\nstill red\r\n").as_bytes());
    let cell = |row| rig.terminal.parser.screen().cell(row, GUTTER_WIDTH).unwrap();
    assert_eq!([1, 2].map(|row| cell(row).fgcolor()), [vt100::Color::Idx(1); 2]);
}

#[test]
fn a_frame_that_arrives_in_pieces_is_one_line() {
    let old = format!("{}the old tail", "a".repeat(INNER));
    let new = format!("{}new", "b".repeat(INNER));
    let blanks = " ".repeat(INNER);
    let writes = [
        (100.0, &old[..]),
        (200.0, &format!("\x1b[A\r{blanks}\r\n       ")),
        (200.0, &format!("     \r\x1b[A{new}\r\n")),
    ];
    assert_eq!(timed(&mut conpty_rig(), &writes), [line(&new, 200.0, 200.0)]);
}

/// Coloured cells from the third row on, as PowerShell shows its progress.
fn pane() -> String {
    let rows = ["", " Expand-Archive", "  [ooo   ]"].map(|text| format!("{text:INNER$}"));
    format!("\x1b[?25l\x1b[93;46m\x1b[3;1H{}\x1b[m", rows.concat())
}

/// What was under the pane comes back in one go, with blanks up to the edge.
fn uncovered(colour: &str, lines: &[&str]) -> String {
    let (last, covered) = lines.split_last().unwrap();
    let covered: String = covered.iter().map(|text| format!("{text:INNER$}")).collect();
    let rest = " ".repeat(INNER * (3 - lines.len()));
    let end = lines.len() + 3;
    format!("{colour}\x1b[3;1H{covered}{last}\x1b[m\x1b[K\r\n{rest}\x1b[{end};1H")
}

#[test]
fn lines_under_a_progress_pane_keep_their_end_and_their_time() {
    // The last one reaches almost to the edge.
    let long = "c".repeat(INNER - 5);
    for (checked, colour) in [("checked", ""), (&long, ""), ("checked", "\x1b[38;5;10m")] {
        let pane = pane();
        let covered = format!("{pane}\x1b[5;1H");
        let printed = format!("{checked}\r\n");
        let uncovered = uncovered(colour, &["checking", checked, "expanded"]);
        let writes = [
            (100.0, "one\r\ntwo\r\n"),
            (1_100.0, "checking\r\n"),
            (3_100.0, &printed),
            (3_500.0, &covered),
            (4_000.0, &covered),
            (9_000.0, &uncovered),
            (10_000.0, "configured\r\n"),
        ];
        let want = [
            line("one", 100.0, 100.0),
            line("two", 100.0, 0.0),
            line("checking", 1_100.0, 1_000.0),
            line(checked, 3_100.0, 2_000.0),
            line("expanded", 9_000.0, 5_900.0),
            line("configured", 10_000.0, 1_000.0),
        ];
        let mut rig = conpty_rig();
        assert_eq!(timed(&mut rig, &writes), want);
        assert_eq!(rig.terminal.rows()[3], format!(" +2.00s │ {checked}"));

        // The newline can arrive together with the pane.
        let writes = [writes[0], writes[1], (3_100.0, checked), writes[3], writes[5], writes[6]];
        assert_eq!(timed(&mut conpty_rig(), &writes), want);
    }
}

/// PowerShell ends its pane with a blank row. Four lines are under it here.
#[test]
fn a_line_under_the_end_of_a_progress_pane_keeps_its_time() {
    let blanks = " ".repeat(INNER);
    let pane = pane().replace("\x1b[m", &format!("{blanks}\x1b[m"));
    let covered = format!("{pane}\x1b[7;1H");
    let under = ["a", "b", "c", "d"].map(|text| format!("{text:INNER$}")).concat();
    let writes = [
        (100.0, "one\r\ntwo\r\n"),
        (1_000.0, "a\r\n"),
        (2_000.0, "b\r\n"),
        (3_000.0, "c\r\n"),
        (4_000.0, "d\r\n"),
        (4_200.0, &covered),
        (5_000.0, &pane),
        (6_000.0, &format!("\x1b[3;1H{under}\x1b[7;1H")),
        (7_000.0, "end\r\n"),
    ];
    let want = [
        line("one", 100.0, 100.0),
        line("two", 100.0, 0.0),
        line("a", 1_000.0, 900.0),
        line("b", 2_000.0, 1_000.0),
        line("c", 3_000.0, 1_000.0),
        line("d", 4_000.0, 1_000.0),
        line("end", 7_000.0, 3_000.0),
    ];
    assert_eq!(timed(&mut conpty_rig(), &writes), want);
}

/// ConPTY goes on behind the last cell of the pane without a newline.
#[test]
fn a_line_right_below_a_progress_pane_is_recorded() {
    let covered = format!("{}d\r\n", pane());
    let under = ["a", "b", "c"].map(|text| format!("{text:INNER$}")).concat();
    for first in ["one\r\ntwo\r\n", "one\r\n\r\n"] {
        for a in ["a\r\n", "\r\n"] {
            let writes = [
                (100.0, first),
                (1_000.0, a),
                (2_000.0, "b\r\n"),
                (3_000.0, "c\r\n"),
                (4_000.0, &covered),
                (
                    6_000.0,
                    &format!(
                        "\x1b[3;1H{}\x1b[7;1H",
                        under.replace('a', if a == "\r\n" { " " } else { "a" })
                    ),
                ),
                (7_000.0, "end\r\n"),
            ];
            let lines = timed(&mut conpty_rig(), &writes);
            let lines: Vec<&str> = lines.iter().map(|line| &line.0[..]).collect();
            assert_eq!(lines[3..], ["b", "c", "d", "end"], "{first:?} {a:?}");
        }
    }
}

/// It can reach almost to the edge, and the pane can be erased before it is shown.
#[test]
fn a_long_line_from_under_a_progress_pane_has_an_end() {
    let long = "w".repeat(INNER * 2 - 6);
    let start = "\x1b[3;1H";
    let covered = format!("{}{start}", pane());
    let erased = format!("{start}{}", " ".repeat(INNER * 3));
    for erased in ["", &erased] {
        let shown = format!("{erased}{start}{long:0$}after\x1b[K\r\n", INNER * 2);
        let writes = [
            (100.0, "one\r\ntwo\r\n"),
            (1_000.0, &covered),
            (3_000.0, &shown),
            (4_000.0, "end\r\n"),
        ];
        let want = [
            line("one", 100.0, 100.0),
            line("two", 100.0, 0.0),
            line(&long, 3_000.0, 2_900.0),
            line("after", 3_000.0, 0.0),
            line("end", 4_000.0, 1_000.0),
        ];
        assert_eq!(timed(&mut conpty_rig(), &writes), want);
    }
}

/// The pane is over an empty line or over the beginning of a long one, and a line is printed
/// under it. ConPTY paints only the rows again that were hidden.
#[test]
fn a_line_is_recorded_without_the_text_of_a_pane_and_to_its_end() {
    let long = "w".repeat(INNER * 3 - 5);
    for (before, printed) in [(2, ""), (3, ""), (3, &long[..]), (4, &long[INNER..])] {
        let start = "short\r\n".repeat(before) + printed + "\r\n";
        let end = before + printed.len().div_ceil(INNER).max(1) + 1;
        let covered = |row: usize| format!("{}\x1b[{row};1H", pane());
        let filled = |text: &str| format!("{text:0$}", text.len().div_ceil(INNER).max(1) * INNER);
        let hidden = filled("short").repeat(before - 2) + &filled(printed) + &filled("inside");
        let hidden = hidden + &" ".repeat(INNER * 3);
        let below = if end < 6 { String::new() } else { "inside".into() };
        let uncovered =
            format!("\x1b[3;1H{}\x1b[{end};1H{below}\x1b[{};1H", &hidden[..INNER * 3], end + 1);
        let writes = [
            (100.0, &start[..]),
            (1_000.0, &covered(end)),
            (2_000.0, &covered(end + 1)),
            (3_000.0, &uncovered),
            (3_001.0, "end\r\n"),
        ];
        let lines = timed(&mut conpty_rig(), &writes);
        let texts: Vec<&str> = lines.iter().map(|line| &line.0[..]).collect();
        let want = [vec!["short"; before], vec![printed, "inside", "end"]].concat();
        assert_eq!(texts, want);
    }
}

/// The first row of the pane is blank, so the line seems to go on in the second one.
#[test]
fn a_line_under_the_top_of_a_progress_pane_keeps_its_time() {
    let covered = format!("{}\x1b[6;1H", pane());
    let uncovered = uncovered("", &["checked", "expanded"]);
    // The frame can also begin above the pane.
    let from_above = uncovered.replacen("\x1b[3;1H", "\x1b[2;1Htwo\r\n", 1);
    for uncovered in [uncovered, from_above] {
        let writes = [
            (100.0, "one\r\ntwo\r\n"),
            (1_100.0, "checked\r\n"),
            (1_500.0, &covered),
            (3_980.0, &covered),
            (4_000.0, &uncovered),
            (5_000.0, "configured\r\n"),
        ];
        let want = [
            line("one", 100.0, 100.0),
            line("two", 100.0, 0.0),
            line("checked", 1_100.0, 1_000.0),
            line("expanded", 4_000.0, 2_900.0),
            line("configured", 5_000.0, 1_000.0),
        ];
        assert_eq!(timed(&mut conpty_rig(), &writes), want);
    }
}

/// Tables, and the mark under an error in a long line.
#[test]
fn printed_lines_can_have_many_blanks_at_the_edge() {
    let table = format!("{:<1$}Up", "web-frontend", INNER + 15);
    let mark = format!("{:>1$}", "^", INNER * 2 + 7);
    let text = format!("{table}\r\n{mark}\r\nend\r\n");
    for begin in [
        "",
        // ConPTY begins with this.
        "\x1b[2J\x1b[H",
        // Where it is printed, or right above, a spinner was.
        "one\r\nspinner\x1b[2;1H\x1b[K",
        "one\r\nspinner\x1b[2;1Hbuilt  \r\n",
    ] {
        for conpty in [true, false] {
            let mut rig = Rig::new(Display::Live);
            rig.tracker.conpty = conpty;
            rig.feed(0.0, format!("{begin}{text}").as_bytes());
            let lines = rig.finish(0.0);
            assert_eq!(texts(&lines)[lines.len() - 3..], [&table, &mark, "end"], "{begin:?}");
        }
    }
}

/// The end of a line is known by its row, also if that has moved up since.
#[test]
fn a_line_that_is_painted_again_after_scrolling_keeps_its_end() {
    let long = "l".repeat(INNER - 5);
    let again = format!("\x1b[{ROWS};1H\r\n\x1b[2;1H{long:INNER$}new\x1b[K\r\n");
    for parts in splits(again.as_bytes()) {
        let mut rig = conpty_rig();
        rig.feed(0.0, format!("one\r\ntwo\r\n{long}\r\n").as_bytes());
        parts.iter().for_each(|p| rig.feed(10.0, p));
        assert_eq!(texts(&rig.finish(20.0)), ["one", "two", &long, "new"]);
    }
}

/// Lines that the pane has hidden are seen for the first time when it goes away.
#[test]
fn hidden_lines_are_painted_in_one_go() {
    let pane = pane() + "\x1b[H";
    for colour in ["", "\x1b[38;5;10m"] {
        let uncovered = uncovered(colour, &["three", "four"]);
        let writes = [
            (400.0, &pane[..]),
            (1_400.0, "one\r\n"),
            (2_400.0, "two\r\n"),
            (4_400.0, &uncovered),
            (5_400.0, "five\r\n"),
        ];
        let want = [
            line("one", 1_400.0, 1_400.0),
            line("two", 2_400.0, 1_000.0),
            line("three", 4_400.0, 2_000.0),
            line("four", 4_400.0, 0.0),
            line("five", 5_400.0, 1_000.0),
        ];
        assert_eq!(timed(&mut conpty_rig(), &writes), want);
    }
}

#[test]
fn rows_above_a_progress_pane_are_no_lines_yet() {
    let erase = "\x1b[4;1H\x1b[K\r\n\x1b[K\x1b[H";
    let end = [(3_000.0, "first\r\n"), (4_000.0, "second\r\n"), (6_000.0, "third\r\n")];
    let want = [
        line("first", 3_000.0, 3_000.0),
        line("second", 4_000.0, 1_000.0),
        line("third", 6_000.0, 2_000.0),
    ];
    let writes = [&[(50.0, "\x1b[4;1HWorking\r\n10%\x1b[H"), (2_000.0, erase)], &end[..]].concat();
    assert_eq!(timed(&mut conpty_rig(), &writes), want);

    // If the cursor is seen below the pane, the text of the pane is a line. The rows above
    // are none, whether they are blank or coloured.
    for begin in ["\x1b[4;1HWorking\r\n10%", "\x1b[44m\x1b[3;1H   \x1b[m\r\nWorking\r\n10%"] {
        let erase = format!("\x1b[3;1H\x1b[K{erase}");
        let writes = [&[(50.0, begin), (51.0, "\x1b[H"), (2_000.0, &erase)], &end[..]].concat();
        let lines = timed(&mut conpty_rig(), &writes);
        assert_eq!(lines[0], line("Working", 50.0, 50.0));
        let first = line("first", 3_000.0, 2_950.0);
        assert_eq!(lines[1..], [first, want[1].clone(), want[2].clone()]);
    }
}

/// ConPTY leaves out the newline after a full row if it was not written together with it.
#[test]
fn a_full_row_ends_with_a_pause() {
    let full = "=".repeat(INNER);
    let writes = [
        (100.0, &full[..]),
        (1_100.0, "title\r\n"),
        (2_100.0, &full),
        (3_100.0, "\x1b[32mend\r\n"),
    ];
    let want = [
        line(&full, 100.0, 100.0),
        line("title", 1_100.0, 1_000.0),
        line(&full, 2_100.0, 1_000.0),
        line("end", 3_100.0, 1_000.0),
    ];
    let mut rig = conpty_rig();
    assert_eq!(timed(&mut rig, &writes), want);
    assert_eq!(rig.text_rows(), [&full, "title", &full, "end"]);

    // Without a pause it is one line, and so are dots and typed text.
    let writes = [(100.0, &full[..]), (110.0, "title\r\n")];
    assert_eq!(timed(&mut conpty_rig(), &writes), [line(&format!("{full}title"), 110.0, 110.0)]);
    for dot_ms in [
        |_| 80.0,
        // Some tests take longer than others.
        |i| if i % 3 == 0 { 60.0 } else { 1.0 },
        |i| if i == INNER { 60.0 } else { 2.0 },
    ] {
        let mut rig = conpty_rig();
        let mut now_ms = 0.0;
        for i in 0..INNER + 5 {
            now_ms += dot_ms(i);
            rig.feed(now_ms, b".");
        }
        assert_eq!(texts(&rig.finish(1e5)), [".".repeat(INNER + 5)]);
    }
    // Two columns for each character.
    let wide = "漢".repeat(INNER / 2);
    let writes = [(100.0, &wide[..]), (1_100.0, "title\r\n")];
    let want = [line(&wide, 100.0, 100.0), line("title", 1_100.0, 1_000.0)];
    assert_eq!(timed(&mut conpty_rig(), &writes), want);
    // Everybody else passes on the newline.
    let mut rig = Rig::new(Display::Live);
    rig.tracker.conpty = false;
    let writes = [(100.0, &full[..]), (1_100.0, "title\r\n")];
    assert_eq!(timed(&mut rig, &writes).len(), 1);
}

/// A wide character does not fit into the last column, and ConPTY puts a blank there.
#[test]
fn a_blank_before_a_wide_character_is_not_recorded() {
    let begin = "x".repeat(INNER - 1);
    let (lines, _) = run_split(format!("{begin} 漢字\r\n{begin} ab\r\n").as_bytes());
    assert_eq!(lines, [format!("{begin}漢字"), format!("{begin} ab")]);
    // The same if the line scrolls off before it is complete.
    let wide = "漢".repeat(INNER / 2);
    let (lines, _) = run_split(format!("{begin} {}\r\nend\r\n", wide.repeat(9)).as_bytes());
    assert!(!lines[0].contains(' '), "{lines:?}");
}

/// The blank is somewhere else when the line has another layout.
#[test]
fn a_line_with_wide_characters_keeps_its_beginning_after_a_resize() {
    let wide = "漢字".repeat(8);
    let text = format!("BEGIN {} {wide}", "x".repeat(INNER - 7));
    let short: Vec<String> = (0..5).map(|i| format!("line {i}")).collect();
    let before = format!("{text}\r\n{}\r\n", short.join("\r\n"));
    // In 29 columns the line takes three rows, and the first one is gone.
    let middle = format!("{} {}", "x".repeat(10), "漢字漢字漢字漢字漢");
    let rest = "字漢字漢字漢字";
    let rows: Vec<&str> =
        [&middle[..], rest].into_iter().chain(short.iter().map(String::as_str)).collect();
    let frame = repaint(ROWS, &rows, (7, 0)).replace("\x1b[K\r\n字", "字");
    let steps = [(Some((29, ROWS)), format!("{frame}end\r\n"))];
    let record = text.replace(" 漢", "漢");
    let want: Vec<&str> =
        [&record[..]].into_iter().chain(short.iter().map(String::as_str)).chain(["end"]).collect();
    check_resizes(&before, &steps, &want);
}

#[test]
fn a_line_can_wrap_between_blanks_and_colours() {
    let row = format!("{}image:latest", "c".repeat(INNER - 2) + "     ");
    check(format!("{row}\r\nnext\r\n").as_bytes(), &[&row, "next"]);
    let full = "x".repeat(INNER);
    let (lines, _) = run_split(format!("{full}\x1b[31my\x1b[0m\r\nnext\r\n").as_bytes());
    assert_eq!(lines, [&format!("{full}y"), "next"]);
}

/// @clack/prompts, listr2 and others leave the cursor below the line they redraw.
#[test]
fn time_belongs_to_the_last_change_of_the_newest_line() {
    let mut rig = Rig::new(Display::Live);
    let writes = [
        (100.0, "intro\r\n"),
        (200.0, "Installing\r\n\r\n"),
        (1_700.0, "\x1b[2A\x1b[JInstalling.\r\n\r\n"),
        (3_200.0, "\x1b[2A\x1b[JInstalled\r\n|\r\nbye\r\n"),
    ];
    let lines = timed(&mut rig, &writes);
    let want = [
        line("intro", 100.0, 100.0),
        line("Installed", 3_200.0, 3_100.0),
        line("|", 3_200.0, 0.0),
        line("bye", 3_200.0, 0.0),
    ];
    assert_eq!(lines, want);
    let rows = [" +0.10s │ intro", " +3.10s │ Installed", " +0.00s │ |", " +0.00s │ bye"];
    assert_eq!(rig.terminal.rows(), rows);
}

#[test]
fn a_line_drawn_again_unchanged_keeps_its_time() {
    let mut rig = Rig::new(Display::Live);
    let writes = [
        (10.0, "hint\r\n"),
        (3_000.0, "\x1b[A\x1b[K"),
        (3_001.0, "hint\r\n"),
        (3_500.0, "end\r\n"),
    ];
    let want = [line("hint", 10.0, 10.0), line("end", 3_500.0, 3_490.0)];
    assert_eq!(timed(&mut rig, &writes), want);
}

/// The time of a wrapped line is shown in its first row.
#[test]
fn a_change_in_a_later_row_counts_for_the_whole_line() {
    let long = "w".repeat(INNER);
    let mut rig = Rig::new(Display::Live);
    let begin = format!("{long}10%");
    let lines = timed(&mut rig, &[(100.0, &begin), (2_100.0, "\r99%\r\n"), (2_200.0, "end\r\n")]);
    assert_eq!(lines, [line(&format!("{long}99%"), 2_100.0, 2_100.0), line("end", 2_200.0, 100.0)]);
    assert_eq!(rig.terminal.rows()[0], format!(" +2.10s │ {long}"));
}

#[test]
fn an_erased_row_of_a_wrapped_line_has_no_gutter() {
    let mut rig = Rig::new(Display::Live);
    rig.feed(0.0, format!("{}\r\n", "w".repeat(INNER + 5)).as_bytes());
    assert_eq!(rig.terminal.rows()[1], "        │ wwwww");
    rig.feed(0.0, b"\x1b[A\x1b[2K");
    assert_eq!(rig.terminal.rows().len(), 1);
}

/// Erasing everything below the cursor also happens when a spinner redraws the first row.
#[test]
fn a_redraw_at_the_top_is_not_a_cleared_screen() {
    let spinner = |i: i32| format!("\x1b[1G\x1b[J* loading {i}");
    let prompt = |i: i32| match i {
        0 => "? pick one\r\n  choice 0\r\n".to_string(),
        _ => format!("\x1b[2A\x1b[1G\x1b[J? pick one\r\n  choice {i}\r\n"),
    };
    let mut rigs = [Rig::new(Display::Live), Rig::new(Display::Live)];
    for i in 0..5 {
        rigs[0].feed(1_200.0 * f64::from(i), spinner(i).as_bytes());
        rigs[1].feed(1_200.0 * f64::from(i), prompt(i).as_bytes());
    }
    rigs[0].feed(6_000.0, b"\x1b[1G\x1b[Jdone\r\n");
    let lines = rigs[0].finish(6_000.0);
    assert_eq!((texts(&lines), lines[0].delta_ms), (vec!["done"], 6_000.0));
    assert_eq!(rigs[0].text_rows(), ["done"]);
    assert_eq!(texts(&rigs[1].finish(6_000.0)), ["? pick one", "  choice 4"]);
    assert_eq!(rigs[1].text_rows(), ["? pick one", "  choice 4"]);
}

#[test]
fn sequences_the_emulator_does_not_know() {
    assert_eq!(run_split(b"a\x1b[sfoo\x1b[uX\r\n").0, ["aXoo"]);
    let (lines, rows) = run_split(b"a\x1bDb\x1bEc\r\n");
    assert_eq!(
        (lines, rows),
        (vec!["a".into(), " b".into(), "c".into()], vec!["a".into(), " b".into(), "c".into()])
    );
}

#[test]
fn bells_and_titles_reach_the_terminal() {
    for conpty in [false, true] {
        let mut rig = Rig::new(Display::Live);
        rig.tracker.conpty = conpty;
        let mut out = String::new();
        for part in ["a\x07b\x1b]0;my ti", "tle\x07c\r\n"] {
            rig.tracker.on_bytes(StreamKind::Pty, 0.0, part.as_bytes());
            out.push_str(&rig.flush());
        }
        let title = out.matches("\x1b]2;my title\x07").count();
        // A ConPTY also announces titles of its own.
        assert_eq!(title, usize::from(!conpty));
        assert_eq!(out.replace("\x1b]2;my title\x07", "").matches('\x07').count(), 1);
    }
}

/// ConPTY does not notice that leaving the alternate screen undoes the jump of `CSI r`.
#[test]
fn a_scroll_region_is_only_reset_if_there_is_one() {
    for (region, want) in [("", false), ("\x1b[2;5r", true), ("\x1b[2;5r\x1b[r", false)] {
        let mut rig = Rig::new(Display::Live);
        rig.feed(0.0, format!("one\r\n\x1b[?1049h{region}UI").as_bytes());
        rig.tracker.on_bytes(StreamKind::Pty, 0.0, b"\x1b[?1049l");
        assert_eq!(rig.flush().contains("\x1b[r"), want);
    }
}

/// The title is passed on while a full-screen program runs, so its old one is as well.
#[test]
fn a_title_is_restored_after_a_full_screen_program() {
    let mut rig = conpty_rig();
    let mut titles = |text: &str| {
        rig.tracker.on_bytes(StreamKind::Pty, 0.0, text.as_bytes());
        rig.flush().matches("\x1b]2;").count()
    };
    assert_eq!(titles("\x1b]0;program.exe\x07a\r\n\x1b[?1049hUI\x1b[?1049l"), 0);
    assert_eq!(titles("\x1b]0;program.exe\x07b\r\n"), 0);
    titles("\x1b[?1049h\x1b]0;INSIDE\x07UI\x1b[?1049l");
    assert_eq!(titles("\x1b]0;orig\x07c\r\n"), 1);
    assert_eq!(titles("\x1b]0;program.exe\x07d\r\n"), 0);
}

/// Many programs leave the alternate screen first and reset the rest afterwards.
#[test]
fn what_a_full_screen_program_switched_on_is_switched_off() {
    let on = "\x1b[?1049h\x1b[22;0;0t\x1b[>4;2m\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1015h\x1b[?1004h\x1b[6 qUI";
    let off =
        "\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1015l\x1b[?1004l\x1b[0 q\x1b[23;0;0t\x1b[>4;0m";
    let undone = [
        "\x1b[?1000l",
        "\x1b[?1002l",
        "\x1b[?1003l",
        "\x1b[?1015l",
        "\x1b[?1004l",
        "\x1b[0 q",
        "\x1b[23;0t",
        "\x1b[>4m",
    ];
    let leave = "\x1b[?1049l";
    let run = |parts: &[&str]| {
        let mut rig = Rig::new(Display::Live);
        let mut outputs = Vec::new();
        for part in parts {
            rig.tracker.on_bytes(StreamKind::Pty, 0.0, part.as_bytes());
            outputs.push(rig.flush());
        }
        rig.tracker.finish(1.0);
        outputs.push(rig.flush());
        outputs
    };
    // Afterwards, in the program's own time.
    let out = run(&[on, leave, off]);
    for code in undone {
        assert!(!out[1].contains(code) && out[2].contains(code), "{code:?}");
    }
    // Never, or the program dies.
    for parts in [vec![on, leave], vec![on]] {
        let out = run(&parts);
        for code in undone {
            assert!(out.last().unwrap().contains(code), "{code:?} in {out:?}");
        }
    }
    // Before, so there is nothing left to do.
    let out = run(&[on, off, leave]);
    for code in undone {
        assert!(!out[2].contains(code) && !out[3].contains(code), "{code:?}");
    }
}

#[test]
fn a_reader_that_is_gone_is_noticed() {
    for (error, gone) in test_util::WRITE_ERRORS {
        let sink = Sink::new(Box::new(test_util::Failing(error)), Display::Log, false);
        let mut tracker = PtyTracker::new(&options(COLS, ROWS), sink);
        assert!(!tracker.reader_gone(StreamKind::Pty));
        tracker.on_bytes(StreamKind::Pty, 0.0, b"one\r\n");
        assert_eq!(tracker.reader_gone(StreamKind::Pty), gone);
        tracker.finish(1.0);
        assert_eq!(texts(&tracker.take_output().lines), ["one"]);
    }
}

#[test]
fn log_display_is_append_only() {
    let mut opts = options(COLS, ROWS);
    opts.color = false;
    let (buffer, written) = Buffer::new();
    let mut t = PtyTracker::new(&opts, Sink::new(Box::new(buffer), Display::Log, false));
    let long = "w".repeat(INNER + 3);
    t.on_bytes(StreamKind::Pty, 100.0, format!("a\r\n\r\n\x1b[31m{long}\x1b[0m\r\n").as_bytes());
    t.on_bytes(StreamKind::Pty, 700.0, b"5%\r95%");
    t.on_tick(3_000.0, &|| "never shown".into());
    t.on_bytes(StreamKind::Pty, 3_700.0, b"\r100%\r\ntail");
    t.finish(3_800.0);
    let out = String::from_utf8(written.lock().unwrap().clone()).unwrap();
    assert_eq!(
        out,
        format!(" +0.10s │ a\n +0.00s │ \n +0.00s │ {long}\n +3.60s │ 100%\n +0.00s │ tail\n")
    );
}

#[test]
fn raw_display_passes_bytes_through() {
    let text = "\x1b]0;title\x07a\x1b[1\x18b\x1b\x1b[31m日本\x1b[?1049h\x1b[2J\x1b[?1049l\x1b[6n\r\n\x1bcx";
    let bytes = [text.as_bytes(), b"\xff"].concat();
    for parts in splits(&bytes) {
        let mut rig = Rig::new(Display::Raw);
        let mut out = Vec::new();
        for part in parts {
            rig.tracker.on_bytes(StreamKind::Pty, 0.0, part);
            out.append(&mut rig.written.lock().unwrap());
        }
        assert_eq!(String::from_utf8_lossy(&out), String::from_utf8_lossy(&bytes));
    }
}

#[test]
fn live_display_without_a_gutter() {
    let mut opts = options(COLS, ROWS);
    opts.gutter = false;
    let (buffer, written) = Buffer::new();
    let mut t = PtyTracker::new(&opts, Sink::new(Box::new(buffer), Display::Live, true));
    let full = "x".repeat(usize::from(COLS));
    t.on_bytes(StreamKind::Pty, 0.0, b"\x1b[?25l\x1b[2J\x1b[m\x1b[Hone\r\n");
    t.on_bytes(StreamKind::Pty, 0.0, format!("{full}y\r\n$ ").as_bytes());
    t.on_tick(5_000.0, &|| "nothing".into());
    t.finish(6_000.0);
    let out = written.lock().unwrap().clone();
    // What was on the screen before stays.
    assert!(!out.windows(3).any(|w| w == b"\x1b[2" || w == b"\x1b[H"));
    let mut terminal = Terminal::new(COLS, ROWS);
    terminal.parser.process(b"prompt> lagtree\r\n");
    terminal.parser.process(&out);
    assert_eq!(terminal.rows(), ["prompt> lagtree", "one", &full, "y", "$"]);
}

#[test]
fn queries_are_not_forwarded_when_nobody_reads_the_answer() {
    let mut opts = options(COLS, ROWS);
    opts.gutter = false;
    for answers in [true, false] {
        let (buffer, written) = Buffer::new();
        let mut sink = Sink::new(Box::new(buffer), Display::Raw, true);
        sink.answers = answers;
        let mut t = PtyTracker::new(&opts, sink);
        t.on_bytes(StreamKind::Pty, 0.0, b"ab\x1b[6nc");
        let (shown, replies): (&[u8], &[u8]) =
            if answers { (b"ab\x1b[6nc", b"") } else { (b"abc", b"\x1b[1;3R") };
        assert_eq!(*written.lock().unwrap(), shown);
        assert_eq!(t.take_replies(), replies);
    }
}

#[test]
fn a_size_request_never_reaches_the_users_window() {
    let mut rig = Rig::new(Display::Live);
    rig.feed(0.0, b"\x1b[?1049h");
    rig.flush();
    rig.tracker.on_bytes(StreamKind::Pty, 0.0, b"a\x1b[8;10;40tb");
    assert_eq!(rig.flush(), "ab");
}

#[test]
fn hidden_display_only_records() {
    let mut rig = Rig::new(Display::Hidden);
    rig.feed(0.0, b"a\r\n\x1b[?1049hX\x1b[?1049lb");
    rig.tick(5_000.0, "x");
    assert_eq!(texts(&rig.tracker.rec.take().lines), ["a"]);
    rig.tracker.finish(1.0);
    assert!(rig.written.lock().unwrap().is_empty());
}

#[test]
fn nothing_wider_than_the_window_is_sent_to_a_tiny_terminal() {
    // The child always gets at least 20 columns and 5 rows.
    let mut rig = Rig::sized(Display::Live, 16, 3);
    for i in 0..9 {
        rig.feed(0.0, format!("line {i}\r\n").as_bytes());
        rig.tick(1_000.0, "some long process name");
    }
    rig.finish(0.0);
    let want: Vec<String> = (0..9).map(|i| format!(" +0.00s │ line {i}")[..].to_string()).collect();
    assert_eq!(rig.terminal.rows(), want);
}

/// A resize on ConPTY is followed by a repaint of everything, with long lines
/// wrapped differently. None of that is new output.
fn conpty_repaint(rows: u16, cols: u16, lines: &[&str], cursor: (u16, u16)) -> String {
    let mut s = format!("\x1b[?25l\x1b[8;{rows};{cols}t\x1b[H");
    for (i, l) in lines.iter().enumerate() {
        s.push_str(l);
        s.push_str(if i + 1 == usize::from(rows) { "\x1b[K" } else { "\x1b[K\r\n" });
    }
    for i in lines.len()..usize::from(rows) {
        s.push_str(if i + 1 == usize::from(rows) { "\x1b[K" } else { "\x1b[K\r\n" });
    }
    s.push_str(&format!("\x1b[{};{}H\x1b[?25h", cursor.0 + 1, cursor.1 + 1));
    s
}

#[test]
fn resize_repaint_is_not_new_output() {
    let long = "q".repeat(INNER - 2);
    let (head, tail) = long.split_at(25);
    let text = format!("one\r\n{long}\r\nthree\r\n");
    // (new size, what ConPTY paints, its cursor)
    type Case<'a> = (u16, u16, Vec<&'a str>, (u16, u16));
    let cases: [Case; 4] = [
        (ROWS + 4, COLS, vec!["one", &long, "three"], (3, 0)),
        (5, COLS, vec!["one", &long, "three"], (3, 0)),
        (ROWS, 25 + GUTTER_WIDTH, vec!["one", head, tail, "three"], (4, 0)),
        (ROWS, COLS + 20, vec!["one", &long, "three"], (3, 0)),
    ];
    for (rows, cols, painted, cursor) in cases {
        let frame = conpty_repaint(rows, cols - GUTTER_WIDTH, &painted, cursor)
            // A full row wraps by itself.
            .replace(&format!("{head}\x1b[K\r\n{tail}"), &format!("{head}{tail}"));
        let bytes = format!("{frame}four\r\nfive\r\n");
        for parts in splits(bytes.as_bytes()) {
            let mut rig = Rig::new(Display::Live);
            rig.tracker.conpty = true;
            rig.feed(0.0, text.as_bytes());
            rig.resize(cols, rows);
            parts.iter().for_each(|p| rig.feed(10.0, p));
            let lines = rig.finish(20.0);
            assert_eq!(texts(&lines), ["one", &long, "three", "four", "five"], "{rows}x{cols}");
            let shown = rig.text_rows();
            assert_eq!(shown[shown.len() - 2..], ["four", "five"]);
            assert_eq!(shown.iter().filter(|r| *r == "three").count(), 1, "{shown:?}");
        }
    }
}

/// A line that is printed while ConPTY still paints, or one that was not complete then.
#[test]
fn lines_keep_their_times_in_a_resize() {
    for open in ["", "Press any key . . . "] {
        let (rows, cols) = (ROWS + 1, COLS);
        let mut rig = conpty_rig();
        for (ms, text) in [(100.0, "one"), (600.0, "two"), (2_100.0, "three")] {
            rig.feed(ms, format!("{text}\r\n").as_bytes());
        }
        rig.feed(2_400.0, open.as_bytes());
        rig.resize(cols, rows);
        let cursor = (3, open.len() as u16);
        let frame = conpty_repaint(rows, cols, &["one", "two", "three", open], cursor);
        rig.feed(3_000.0, frame.as_bytes());
        rig.feed(3_005.0, b"four\r\n");
        rig.tick(3_100.0, "busy");
        rig.feed(3_500.0, b"five\r\n");
        let lines = rig.finish(4_000.0);
        let four = format!("{open}four");
        assert_eq!(texts(&lines), ["one", "two", "three", &four, "five"]);
        let times: Vec<f64> = lines.iter().map(|line| line.ts_ms).collect();
        assert_eq!(times, [100.0, 600.0, 2_100.0, 3_005.0, 3_500.0]);
    }
}

#[test]
fn resize_after_scrolling_does_not_repeat_lines() {
    // With a ConPTY that does not react at all, and without one.
    for (rows, conpty) in [5, ROWS + 6, 30].into_iter().flat_map(|r| [(r, true), (r, false)]) {
        let mut rig = Rig::new(Display::Live);
        rig.tracker.conpty = conpty;
        for i in 0..25 {
            rig.feed(0.0, format!("line {i}\r\n").as_bytes());
        }
        rig.tracker.resize(COLS, rows);
        rig.tick(0.0, "");
        rig.tick(1_200.0, "");
        for i in 25..60 {
            rig.feed(0.0, format!("line {i}\r\n").as_bytes());
        }
        let lines = rig.finish(0.0);
        let want: Vec<String> = (0..60).map(|i| format!("line {i}")).collect();
        assert_eq!(texts(&lines), want, "{rows} rows");
    }
}

#[test]
fn resize_in_the_middle_of_a_sequence() {
    for (head, tail) in
        [("\x1b[3", "1mred\r\n"), ("\x1b]0;ti", "tle\x07red\r\n"), ("\x1b", "[31mred\r\n")]
    {
        for conpty in [true, false] {
            let mut rig = Rig::new(Display::Live);
            rig.tracker.conpty = conpty;
            (0..20).for_each(|_| rig.feed(0.0, b"x\r\n"));
            rig.feed(0.0, head.as_bytes());
            rig.tracker.resize(COLS, ROWS + 5);
            rig.feed(0.0, tail.as_bytes());
            assert_eq!(rig.finish(0.0).last().unwrap().text, "red");
        }
    }
}

/// Runs `before`, then resizes and answers of ConPTY in the given order, and expects every
/// line of `want` to be recorded once and painted at most once.
fn check_resizes(before: &str, steps: &[(Option<(u16, u16)>, String)], want: &[&str]) {
    let bytes: String = steps.iter().map(|(_, text)| text.as_str()).collect();
    let mut random = Random::new(5);
    for round in 0..30 {
        let mut rig = Rig::new(Display::Live);
        rig.tracker.conpty = true;
        rig.feed(0.0, before.as_bytes());
        for (size, text) in steps {
            if let Some((cols, rows)) = size {
                rig.resize(cols + GUTTER_WIDTH, *rows);
            }
            let parts: Vec<&[u8]> = match round {
                0 => vec![text.as_bytes()],
                1 => text.as_bytes().chunks(1).collect(),
                _ => text.as_bytes().chunks(random.below(40) + 1).collect(),
            };
            parts.iter().for_each(|p| rig.feed(10.0, p));
        }
        rig.tick(400.0, "");
        let lines = rig.finish(500.0);
        assert_eq!(texts(&lines), want, "{bytes:?}");
        let shown = rig.text_rows();
        for line in want.iter().filter(|l| !l.is_empty()) {
            let count = shown.iter().filter(|r| r == line).count();
            assert!(count <= 1, "{line:?} is shown {count} times: {shown:?}");
        }
        assert_eq!(shown.last().map(String::as_str), want.last().copied());
    }
}

/// Only the first repaint starts with a size.
fn repaint(rows: u16, lines: &[&str], cursor: (u16, u16)) -> String {
    let frame = conpty_repaint(rows, 0, lines, cursor);
    frame.replacen(&format!("\x1b[8;{rows};0t"), "", 1)
}

#[test]
fn every_resize_of_several_is_recognised() {
    let first = conpty_repaint(8, 24, &["one", "two"], (2, 0)) + "three\r\nfour\r\n";
    // The top line has scrolled off, the one below it is cut.
    let second = repaint(14, &["o", "three", "four"], (3, 0)) + "five\r\n";
    let steps = [(Some((24, 8)), first.clone()), (Some((60, 14)), second)];
    check_resizes("one\r\ntwo\r\n", &steps, &["one", "two", "three", "four", "five"]);
    let second = repaint(6, &["two", "three", "four"], (3, 0)) + "five\r\n";
    let steps = [(Some((60, 8)), first), (Some((24, 6)), second)];
    check_resizes("one\r\ntwo\r\n", &steps, &["one", "two", "three", "four", "five"]);
}

/// ConPTY answers two resizes one after the other, even if the second one comes first.
#[test]
fn each_repaint_has_the_size_it_answers() {
    let long = |n: usize| format!("{n} {}", "abcdefg ".repeat(4)).trim_end().to_string();
    let lines: Vec<String> = (0..6).map(long).collect();
    let before: String = lines[..5].iter().map(|l| format!("{l}\r\n")).collect();
    // In 20 columns every line takes two rows.
    let parts: Vec<&str> = lines[..5].iter().flat_map(|l| [&l[..20], &l[20..]]).collect();
    let first = repaint(12, &parts, (10, 0));
    let first = lines[..5]
        .iter()
        .fold(first, |f, l| f.replace(&format!("{}\x1b[K\r\n{}", &l[..20], &l[20..]), l));
    let all: Vec<&str> = lines.iter().map(String::as_str).collect();
    let second = repaint(7, &all, (6, 0));
    let steps = [
        (Some((20, 12)), String::new()),
        (Some((60, 7)), format!("{first}{}\r\n{second}end\r\n", lines[5])),
    ];
    let want: Vec<&str> = all.iter().copied().chain(["end"]).collect();
    check_resizes(&before, &steps, &want);
}

/// The first screen of a ConPTY leaves the cursor at the top, so the repaint after it does
/// not begin with sending it there.
#[test]
fn a_repaint_can_begin_without_moving_the_cursor() {
    let first = format!("\x1b[?25l\x1b[2J\x1b[m\x1b[H{}\x1b[H\x1b[?25h", "\r\n".repeat(5));
    let second = repaint(14, &[], (0, 0)).replace("\x1b[H", "") + "one\r\ntwo\r\n";
    let sizes = [Some((30, 6)), Some((40, 14))];
    for (between, after) in [(None, sizes[1]), (sizes[1], None)] {
        let steps = [(sizes[0], String::new()), (between, first.clone()), (after, second.clone())];
        check_resizes("", &steps, &["one", "two"]);
    }
    // Erasing the first row does not begin another repaint if one has just begun.
    let both = repaint(14, &[], (0, 0)) + &repaint(6, &[], (0, 0)) + "one\r\ntwo\r\n";
    let steps = [(sizes[1], String::new()), (sizes[0], both)];
    check_resizes("", &steps, &["one", "two"]);
}

#[test]
fn output_around_a_resize_is_not_lost() {
    // Before the repaint, in it, and while another one is due.
    let late = String::from("three\r\n")
        + &repaint(8, &["one", "two", "three", "four", "five"], (5, 0))
        + "six\r\n";
    let steps = [(Some((24, 8)), late.clone())];
    let all = ["one", "two", "three", "four", "five", "six"];
    check_resizes("one\r\ntwo\r\n", &steps, &all);
    // Two resizes, one answer.
    let steps = [(Some((60, 20)), String::new()), (Some((24, 8)), late.clone())];
    check_resizes("one\r\ntwo\r\n", &steps, &all);
    // Two resizes, both answers later.
    let more = repaint(8, &["two", "three", "four", "five", "six"], (5, 0)) + "seven\r\n";
    let steps = [(Some((60, 20)), String::new()), (Some((24, 8)), late + &more)];
    let all = ["one", "two", "three", "four", "five", "six", "seven"];
    check_resizes("one\r\ntwo\r\n", &steps, &all);
}

/// Sequences seen from ConPTY when a resize falls into steady output.
#[test]
fn conpty_scrolls_before_it_repaints() {
    for scroll in ["\r\n\n", "\x1b[8;1H\n", "\x1b[4;1H\n"] {
        let frame = repaint(8, &["one", "two", "three", "four"], (4, 0));
        let steps = [(Some((24, 8)), format!("{scroll}{frame}five\r\n"))];
        let all = ["one", "two", "three", "four", "five"];
        check_resizes("one\r\ntwo\r\nthree\r", &steps, &all);
        // The scrolling pushes a line out that the repaint shows again.
        let rows: Vec<String> = (0..13).map(|i| format!("row {i}")).collect();
        let rows: Vec<&str> = rows.iter().map(String::as_str).collect();
        let before = rows[..12].join("\r\n") + "\r\n";
        let first = format!("{scroll}{}", repaint(8, &rows[5..12], (7, 0)));
        let second = format!("{scroll}{}", repaint(8, &rows[6..13], (7, 0)));
        let steps = [(Some((24, 8)), first), (Some((30, 8)), second)];
        check_resizes(&before, &steps, &rows);
    }
}

/// ConPTY starts a new row and comes back to show that the last one goes on.
#[test]
fn a_wrapped_last_line_is_recognised_after_a_resize() {
    let long = "y".repeat(INNER) + "end";
    let before = format!("one\r\n{}\r\n\x1b[2;{INNER}Hyend", "y".repeat(INNER));
    for (tail, want) in [("", long.clone()), ("ing", format!("{long}ing"))] {
        let frame = repaint(8, &["one", &long], (1, long.len() as u16));
        let mut rig = Rig::new(Display::Live);
        rig.tracker.conpty = true;
        rig.feed(0.0, before.as_bytes());
        rig.resize(80 + GUTTER_WIDTH, 8);
        rig.feed(10.0, format!("{frame}{tail}\r\nlast\r\n").as_bytes());
        let lines = rig.finish(20.0);
        assert_eq!(texts(&lines), ["one", &want, "last"]);
        assert!(lines.iter().all(|l| l.redraws == 0));
    }
}

/// Without a ConPTY nothing is painted again, and the emulator cuts long lines.
#[test]
fn a_cut_line_stays_complete_in_the_record() {
    let long = "x".repeat(INNER);
    for alt in [false, true] {
        let mut rig = Rig::new(Display::Live);
        rig.tracker.conpty = false;
        rig.feed(0.0, format!("{long}\r\nshort\r\n").as_bytes());
        if alt {
            rig.feed(0.0, b"\x1b[?1049h");
        }
        rig.resize(COLS - 15, ROWS);
        if alt {
            rig.feed(0.0, b"\x1b[?1049l");
        }
        rig.resize(COLS - 10, ROWS - 3);
        rig.feed(0.0, b"end\r\n");
        assert_eq!(texts(&rig.finish(0.0)), [&long, "short", "end"]);
    }
}

#[test]
fn unfinished_line_goes_on_after_a_resize() {
    let steps = [(Some((24, 8)), repaint(8, &["one", "working 50%"], (1, 11)) + "\rworking 90%")];
    check_resizes("one\r\nworking 10%", &steps, &["one", "working 90%"]);
    let done = repaint(8, &["one", "working 100%", "next"], (3, 0)) + "last\r\n";
    check_resizes(
        "one\r\nworking 10%",
        &[(Some((24, 8)), done)],
        &["one", "working 100%", "next", "last"],
    );
}

#[test]
fn many_lines_scroll_off_during_a_repaint() {
    let flood: String = (0..20).map(|i| format!("row {i}\r\n")).collect();
    let steps = [
        (Some((60, 8)), String::new()),
        (Some((24, 6)), repaint(6, &["one", "two"], (2, 0)) + &flood),
    ];
    let mut want = vec!["one".to_string(), "two".to_string()];
    want.extend((0..20).map(|i| format!("row {i}")));
    let want: Vec<&str> = want.iter().map(String::as_str).collect();
    check_resizes("one\r\ntwo\r\n", &steps, &want);
}

/// The user can make the window narrower at any time, lagtree notices it a little later.
/// The emulator that plays the terminal ignores the mode, so this looks at the bytes.
#[test]
fn nothing_is_painted_with_automatic_wrapping() {
    let mut rig = Rig::new(Display::Live);
    let mut out = String::new();
    for text in ["first\r\n", "second line, a bit longer", "\r\n\x1b[31mthird\x1b[0m\r\n"] {
        rig.tracker.on_bytes(StreamKind::Pty, 0.0, text.as_bytes());
        out.push_str(&rig.flush());
    }
    rig.tracker.on_tick(5_000.0, &|| "waiting for something".to_string());
    out.push_str(&rig.flush());
    let mut painted = String::new();
    for part in out.split(WRAP_OFF).skip(1) {
        painted.push_str(part.split_once(WRAP_ON).unwrap().0);
    }
    for word in ["first", "second line, a bit longer", "third", "waiting for something"] {
        assert_eq!(out.matches(word).count(), painted.matches(word).count(), "{word}");
        assert!(painted.contains(word));
    }
}

/// Random mixtures of everything that does not clear the screen.
#[test]
fn random_output_matches_a_plain_terminal() {
    let pieces: &[&str] = &[
        "a",
        "word ",
        "日本",
        "é",
        "\r\n",
        "\r\n",
        "\r\n",
        "\n",
        "\r",
        "\x1b[K",
        "\x1b[2K",
        "\x1b[A",
        "\x1b[2A",
        "\x1b[3B",
        "\x1b[5C",
        "\x1b[2D",
        "\x1b[1;1H",
        "\x1b[4;7H",
        "\x1b[8;1H",
        "\x1b[31m",
        "\x1b[1;44m",
        "\x1b[0m",
        "\x1b7",
        "\x1b8",
        "\x1b[L",
        "\x1b[M",
        "\x1b[S",
        "\x1b[2P",
        "\x1b[3@",
        "\x1b[2;6r",
        "\x1b[1;5r",
        "\x1b[r",
        "\x1bM",
        "\t",
        "\x08",
        "\x1b[?25l",
        "\x1b[?25h",
        "\x1b[4X",
        "0123456789012345678901234567890123456789",
        "the quick brown fox jumps over",
    ];
    let check = |seed: u64| {
        let mut random = Random::new(seed);
        let text: String = (0..120).map(|_| pieces[random.below(pieces.len())]).collect();
        let want = reference(text.as_bytes());
        for parts in splits(text.as_bytes()) {
            let mut rig = Rig::new(Display::Live);
            for (i, part) in parts.iter().enumerate() {
                rig.feed(i as f64, part);
                if random.below(10) == 0 {
                    rig.tick(i as f64 + 5_000.0, "busy");
                }
            }
            rig.finish(1e6);
            assert_eq!(rig.text_rows(), want, "seed {seed}: {text:?}");
        }
    };
    // In four threads, because every seed is replayed with many ways to split the output.
    std::thread::scope(|scope| {
        for first in 0..4 {
            scope.spawn(move || (first..40).step_by(4).for_each(check));
        }
    });
}

/// One frame of an animation can look like the first one.
#[test]
fn an_animation_can_end_with_its_first_text() {
    let frame = |text: &str| format!("\x1b[1A\x1b[2K{text}\r\n");
    let (b, c, a) = (frame("B"), frame("C"), frame("A"));
    for conpty in [true, false] {
        let mut rig = Rig::new(Display::Live);
        rig.tracker.conpty = conpty;
        let writes = [
            (100.0, "A\r\n"),
            (1_000.0, &b),
            (2_000.0, &c),
            (3_000.0, &a),
            (3_100.0, "result\r\n"),
        ];
        assert_eq!(
            timed(&mut rig, &writes),
            [line("A", 3_000.0, 3_000.0), line("result", 3_100.0, 100.0)]
        );
    }
}

/// A list becomes shorter or is erased, and something is printed in its place.
#[test]
fn rows_that_a_list_has_lost_are_no_lines() {
    for conpty in [true, false] {
        let mut rig = Rig::new(Display::Live);
        rig.tracker.conpty = conpty;
        let list = |s: &str| format!("\x1b[2A\x1b[2Kfetch\r\n\x1b[2K{s} link\r\n");
        let (a, b) = (list("-"), list("/"));
        let clear = "\x1b[2K\x1b[1A\x1b[2K\x1b[1A\x1b[2K\x1b[G";
        let writes = [
            (50.0, "begin\r\n"),
            (100.0, "fetch\r\n* link\r\n"),
            (1_000.0, &a),
            (4_000.0, &b),
            (4_080.0, clear),
            (4_081.0, "result\r\n"),
            (5_000.0, "end\r\n"),
        ];
        let want = [
            line("begin", 50.0, 50.0),
            line("result", 4_081.0, 4_031.0),
            line("end", 5_000.0, 919.0),
        ];
        assert_eq!(timed(&mut rig, &writes), want);
        assert_eq!(rig.terminal.rows(), [" +0.05s │ begin", " +4.03s │ result", " +0.92s │ end"]);
        let mut rig = Rig::new(Display::Live);
        rig.tracker.conpty = conpty;
        assert_eq!(timed(&mut rig, &writes[..6]), want[..2]);
    }
}

/// The second row of the long entry is free for a new line, the row below it still has one.
#[test]
fn lines_in_the_place_of_a_wrapped_entry_keep_their_order() {
    let long = "p".repeat(INNER + 5);
    let clear = "\x1b[2K\x1b[1A\x1b[2K\x1b[1A\x1b[2K\x1b[1A\x1b[2K\x1b[G";
    let wide = format!("b{long}");
    for conpty in [true, false] {
        for b in ["b", &wide] {
            let mut rig = Rig::new(Display::Live);
            rig.tracker.conpty = conpty;
            let writes = [
                (50.0, "begin\r\n"),
                (100.0, &format!("{long}\r\nfetch\r\n")),
                (1_000.0, &format!("{clear}a\r\n{b}\r\nc\r\n")),
                (2_000.0, "end\r\n"),
            ];
            let want = [
                line("begin", 50.0, 50.0),
                line("a", 1_000.0, 950.0),
                line(b, 1_000.0, 0.0),
                line("c", 1_000.0, 0.0),
                line("end", 2_000.0, 1_000.0),
            ];
            assert_eq!(timed(&mut rig, &writes), want);
            let times = [1, 2].map(|r| rig.terminal.rows()[r][..7].to_string());
            assert_eq!(times, [" +0.95s", " +0.00s"]);
        }
    }
}

/// A row above gets its text late. The lines below it were waited for before that.
#[test]
fn lines_keep_their_time_if_a_row_above_them_changes() {
    for first in ["".to_string(), "p".repeat(INNER + 5)] {
        let up = if first.is_empty() { "\x1b[3A" } else { "\x1b[3A\x1b[1A\x1b[2K\x1b[1B" };
        let writes = [
            (50.0, format!("{first}\r\n")),
            (1_000.0, "a\r\n".into()),
            (2_000.0, "b\r\n".into()),
            (3_000.0, format!("{up}\x1b[2Kdone\x1b[3B\r")),
            (4_000.0, "end\r\n".into()),
        ];
        let writes: Vec<_> = writes.iter().map(|(ms, text)| (*ms, &text[..])).collect();
        let lines = timed(&mut Rig::new(Display::Live), &writes);
        let time = |text: &str| lines.iter().find(|line| line.0 == text).unwrap().2;
        assert_eq!([time("b"), time("done"), time("end")], [1_000.0; 3]);
    }
}

/// The steps of a build below a header with a clock, each row written on its own as
/// `docker build` does. Output of the running step is overwritten with blanks.
#[test]
fn a_header_with_a_clock_stays_above_the_steps() {
    let frames: [(f64, &[&str]); 6] = [
        (100.0, &["[+] 0.1s", "=> a"]),
        (800.0, &["[+] 0.8s", "=> a done", "=> b"]),
        (900.0, &["[+] 0.9s", "=> a done", "=> b done", "=> run"]),
        (1_900.0, &["[+] 1.9s", "=> a done", "=> b done", "=> run", "=> # out 1", "=> # out 2"]),
        (3_900.0, &["[+] 3.9s", "=> a done", "=> b done", "=> run done", "=> export"]),
        (4_300.0, &["[+] 4.3s", "=> a done", "=> b done", "=> run done", "=> export done"]),
    ];
    let mut rig = Rig::new(Display::Live);
    let mut drawn = 0;
    for (ms, rows) in frames {
        task_frame(drawn, rows).iter().for_each(|row| rig.feed(ms, row.as_bytes()));
        drawn = rows.len();
    }
    let lines = rig.finish(5_000.0);
    assert_eq!(texts(&lines), frames[5].1);
    let waited = lines.iter().max_by(|a, b| a.delta_ms.total_cmp(&b.delta_ms)).unwrap();
    assert_eq!((&waited.text[..], waited.ts_ms), ("=> run done", 3_900.0));
}

/// Writes for a frame in the place of `drawn` rows, which are wiped with blanks.
pub(super) fn task_frame<T: std::fmt::Display>(drawn: usize, rows: &[T]) -> Vec<String> {
    let mut writes = Vec::new();
    if drawn > 0 {
        writes.push(format!("\x1b[{drawn}A\r"));
    }
    writes.extend(rows.iter().map(|row| format!("{:<1$}\r\n", row.to_string(), INNER - 1)));
    let rest = drawn.saturating_sub(rows.len());
    if rest > 0 {
        writes.extend(vec![format!("{}\r\n", " ".repeat(INNER - 1)); rest]);
        writes.push(format!("\x1b[{rest}A\r"));
    }
    writes
}

/// What a runner of tests shows while it works: results above, a status with an empty row
/// below. In the end the status is shorter or gone.
#[test]
fn a_list_with_an_empty_row_takes_no_wait_with_it() {
    let clear = "\x1b[2K\x1b[1A\x1b[2K\x1b[1A\x1b[2K\x1b[1A\x1b[2K\x1b[G";
    let status = |n: usize| format!("RUNS a{n}\r\n\r\nTests: {n}\r\n");
    let writes = [
        (50.0, "begin\r\n".to_string()),
        (100.0, status(0)),
        (1_000.0, format!("{clear}{}", status(1))),
        (2_000.0, format!("{clear}PASS a1\r\n{}", status(2))),
        (3_000.0, "\x1b[3A\x1b[JPASS a2\r\n".to_string()),
        (3_100.0, "cleaning up\r\n".to_string()),
        (4_000.0, "end\r\n".to_string()),
    ];
    let writes: Vec<_> = writes.iter().map(|(ms, text)| (*ms, &text[..])).collect();
    for conpty in [true, false] {
        let mut rig = Rig::new(Display::Live);
        rig.tracker.conpty = conpty;
        let want = [
            line("begin", 50.0, 50.0),
            line("PASS a1", 2_000.0, 1_950.0),
            line("PASS a2", 3_000.0, 1_000.0),
            line("cleaning up", 3_100.0, 100.0),
            line("end", 4_000.0, 900.0),
        ];
        assert_eq!(timed(&mut rig, &writes), want);
        let times = rig.terminal.rows().iter().map(|row| row[..7].to_string()).collect::<Vec<_>>();
        assert_eq!(times, [" +0.05s", " +1.95s", " +1.00s", " +0.10s", " +0.90s"]);
    }
}

/// The rest of the list is erased a moment after its first row became the result.
#[test]
fn a_line_in_the_place_of_an_erased_one_is_a_new_one() {
    let writes = [
        (50.0, "begin\r\n"),
        (100.0, "\r\n"),
        (200.0, "fetch\r\n"),
        (300.0, "link\r\n"),
        (1_000.0, "\x1b[3A\x1b[2Kresult\r\n\x1b[J"),
        (1_100.0, "next\r\n"),
    ];
    let want =
        [line("begin", 50.0, 50.0), line("result", 1_000.0, 950.0), line("next", 1_100.0, 100.0)];
    assert_eq!(timed(&mut Rig::new(Display::Live), &writes), want);
}

/// One line of several rows takes the place of a list.
#[test]
fn a_long_line_in_the_place_of_a_list_is_one_line() {
    let long = "r".repeat(INNER * 2 + 5);
    let writes = [
        (100.0, "fetch\r\nlink\r\nwrite\r\n"),
        (1_000.0, &format!("\x1b[3A\x1b[J{long}\r\n")),
        (2_000.0, "end\r\n"),
    ];
    let mut rig = Rig::new(Display::Live);
    assert_eq!(
        timed(&mut rig, &writes),
        [line(&long, 1_000.0, 1_000.0), line("end", 2_000.0, 1_000.0)]
    );
}

/// PowerShell shows a line that was printed under its pane only when the pane has gone.
#[test]
fn a_hidden_line_is_recorded_where_it_is_shown() {
    let under = ["a", "b", "hidden"].map(|text| format!("{text:INNER$}")).concat();
    let writes = [
        (100.0, "one\r\ntwo\r\na\r\nb\r\n"),
        (1_000.0, &format!("{}\r\nbelow\r\n", pane())),
        (2_000.0, &format!("\x1b[3;1H{under}\x1b[7;1H")),
        (3_000.0, "end\r\n"),
    ];
    let lines = timed(&mut conpty_rig(), &writes);
    let lines: Vec<&str> = lines.iter().map(|line| &line.0[..]).collect();
    assert_eq!(lines, ["one", "two", "a", "b", "hidden", "below", "end"]);
}

/// `Write-Warning` erases the pane first. The newline after a row that ends with a few blanks
/// is missing then.
#[test]
fn a_line_below_text_from_under_a_pane_is_not_joined() {
    // The text begins in the first row of the pane or above it.
    for (wait, before) in [(0.0, "1\r\n2"), (20.0, "1\r\n2"), (150.0, "1\r\n2"), (20.0, "1")] {
        let (blanks, x) = (" ".repeat(INNER), "x".repeat(INNER - 6));
        let home = format!("\x1b[{};1H", before.lines().count() + 1);
        let writes = [
            (50.0, &format!("{before}\r\n")),
            (100.0, &format!("{}{home}", pane())),
            (900.0, &format!("\x1b[m\x1b[3;1H{blanks}{blanks}{blanks}{home}")),
            (900.0 + wait, &format!("\x1b[38;5;11mWARNING: names\r\n{x:INNER$}")),
            (915.0 + wait, &"\x1b[mafter\x1b[K\r\n".to_string()),
            (2_000.0, &"done\r\n".to_string()),
        ];
        let writes = writes.map(|(ms, text)| (ms, &text[..]));
        let lines = timed(&mut conpty_rig(), &writes);
        let lines: Vec<&str> = lines.iter().map(|line| &line.0[..]).collect();
        let want: Vec<&str> =
            before.lines().chain(["WARNING: names", &x, "after", "done"]).collect();
        assert_eq!(lines, want, "{wait}");
    }
}

/// Only what was under a pane has to end where the blanks begin.
#[test]
fn a_coloured_row_does_not_cut_the_lines_below_it() {
    let banner = format!("\x1b[44m{:INNER$}\x1b[m\r\n", " Summary");
    let table = format!("{:INNER$}some description", "pkg 1.0.0");
    let text = format!("{banner}building 1\r\n\x1b[1A\x1b[2Kbuilding 2\r\n{table}\r\n{table}\r\n");
    let mut rig = conpty_rig();
    rig.feed(0.0, text.as_bytes());
    assert_eq!(texts(&rig.finish(0.0)), [" Summary", "building 2", &table, &table]);
}

/// Blocks of colour like those at the end of neofetch, and a bar made of blanks.
#[test]
fn coloured_blanks_stay_on_the_screen() {
    let blocks = "\x1b[41m   \x1b[42m   \x1b[m\r\n\x1b[43m   \x1b[m\r\n";
    let bar = "a\r\nwaiting\r\n\x1b[2A\x1b[2Ka 40%\r\n\x1b[2K\x1b[42m      \x1b[m\r\n";
    for (writes, rows) in [
        (vec![(0.0, "begin\r\n"), (100.0, blocks)], 3),
        (vec![(0.0, blocks), (100.0, "\x1b[2J\x1b[Hafter\r\n")], 3),
        (vec![(0.0, bar), (1_000.0, "next\r\n")], 3),
    ] {
        let mut rig = Rig::new(Display::Live);
        let lines = timed(&mut rig, &writes);
        assert_eq!((lines.len(), rig.terminal.rows().len()), (rows, rows), "{writes:?}");
    }
}

/// The text in front of the cursor is not from the command.
#[test]
fn a_silent_command_erases_nothing() {
    let mut rig = Rig::new(Display::Live);
    rig.finish(1_000.0);
    assert!(!rig.written.lock().unwrap().contains(&b'J'));
    rig.terminal.parser.process(b"Checking ... ");
    let mut rig = Rig { terminal: rig.terminal, ..Rig::new(Display::Live) };
    rig.finish(1_000.0);
    assert_eq!(rig.terminal.rows(), ["Checking ..."]);
}

#[test]
fn coloured_rows_at_the_end_are_no_lines() {
    let rows = format!("\x1b[44m{}\x1b[m\x1b[2;1H", " ".repeat(INNER * 5));
    let mut rig = conpty_rig();
    rig.feed(0.0, format!("one\r\n{rows}two\r\n").as_bytes());
    assert_eq!(texts(&rig.finish(0.0)), ["one", "two"]);
    assert_eq!(rig.text_rows(), ["one", "two"]);
}

/// Two sizes are answered with one repaint, before anything was printed.
#[test]
fn blank_rows_of_a_repaint_are_no_lines() {
    let mut rig = conpty_rig();
    rig.feed(0.0, b"\x1b[2J\x1b[H");
    rig.resize(40, 5);
    rig.resize(40, 20);
    rig.feed(100.0, repaint(20, &[], (0, 0)).as_bytes());
    rig.tick(3_000.0, "");
    rig.feed(4_000.0, b"L001\r\n");
    rig.feed(5_000.0, b"L002\r\n");
    assert_eq!(texts(&rig.finish(6_000.0)), ["L001", "L002"]);
}

/// The user's terminal is wider than the program knows.
#[test]
fn a_full_screen_program_stays_within_its_right_edge() {
    let full: String = ('a'..='z').cycle().take(INNER).collect();
    for text in [
        format!("\x1b[H{full}\x1b[H\x1b[3@>>>\x1b[2;5Hx\x1b[@y"),
        // How ncurses writes the last cell, twice.
        "\x1b[8;39H1\x08\x1b[1@.\x1b[8;39H2\x08\x1b[1@.".to_string(),
        format!("\x1b[H{full}\x1b[1;5H\x1b[999@Z"),
        "\x1b[H\x1b[999CX\x1b[3;999HY\x1b[5;1H\x1b[999G\x1b[4D12:30".to_string(),
        "\x1b[1;38H\tX\x1b[2;3H\ty".to_string(),
    ] {
        let mut plain = Terminal::new(INNER as u16, ROWS);
        plain.parser.process(b"\x1b[?1049h");
        plain.parser.process(text.as_bytes());
        for parts in splits(text.as_bytes()) {
            let mut rig = Rig::new(Display::Live);
            rig.feed(0.0, b"\x1b[?1049h");
            parts.iter().for_each(|p| rig.feed(0.0, p));
            assert_eq!(rig.terminal.rows(), plain.rows(), "{text:?}");
        }
    }
}

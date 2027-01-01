use std::num::NonZeroU16;
use std::sync::{Arc, Mutex};

use super::super::test_util::{self, options, Buffer, Random};
use super::*;
use crate::model::TimedLine;

const COLS: u16 = 50;
const OUT: StreamKind = StreamKind::Stdout;
const ERR: StreamKind = StreamKind::Stderr;

/// Both streams end up in the same place, like on a terminal.
struct Rig {
    tracker: PipeTracker,
    written: Arc<Mutex<Vec<u8>>>,
}

impl Rig {
    fn new(display: Display) -> Self {
        Self::with_color(display, false)
    }

    fn with_color(display: Display, color: bool) -> Self {
        let mut opts = options(COLS, 10);
        opts.color = color;
        let (out, written) = Buffer::new();
        let err = Buffer::sharing(&written);
        let terminal = display == Display::Live;
        let tracker = PipeTracker::new(
            &opts,
            Sink::new(Box::new(out), display, terminal),
            Sink::new(Box::new(err), display, terminal),
        );
        Self { tracker, written }
    }

    fn feed(&mut self, stream: StreamKind, now_ms: f64, bytes: &[u8]) {
        self.tracker.on_bytes(stream, now_ms, bytes);
    }

    fn tick(&mut self, now_ms: f64) {
        self.tracker.on_tick(now_ms, &|| "cc ×2".to_string());
    }

    fn output(&self) -> String {
        // A status may be drawn between two halves of a character.
        String::from_utf8_lossy(&self.written.lock().unwrap()).into_owned()
    }

    /// Everything a terminal shows, including what scrolled off.
    fn screen(&self) -> Vec<String> {
        let size = |n| NonZeroU16::new(n).unwrap();
        // Tall enough that nothing scrolls off.
        let mut terminal = vt100::Parser::new(size(200), size(COLS), 0);
        // The console ends lines with "\n" alone.
        let bytes = self.output().replace("\r\n", "\n").replace('\n', "\r\n");
        terminal.process(bytes.as_bytes());
        let mut rows: Vec<String> =
            terminal.screen().rows(0, COLS).map(|r| r.trim_end().to_string()).collect();
        while rows.last().is_some_and(String::is_empty) {
            rows.pop();
        }
        rows
    }

    fn finish(&mut self, now_ms: f64) -> Vec<TimedLine> {
        self.tracker.finish(now_ms);
        self.tracker.take_output().lines
    }
}

fn texts(lines: &[TimedLine]) -> Vec<&str> {
    lines.iter().map(|l| l.text.as_str()).collect()
}

fn random_parts<'a>(bytes: &'a [u8], random: &mut Random, max: usize) -> Vec<&'a [u8]> {
    let mut rest = bytes;
    let mut parts = Vec::new();
    while !rest.is_empty() {
        let n = (random.below(max) + 1).min(rest.len());
        parts.push(&rest[..n]);
        rest = &rest[n..];
    }
    parts
}

const MIXED: &[u8] = b"one\r\n\n\x1b[31mred\nstill\x1b[0m\n10%\r50%\r100%\ncaf\xc3\xa9 \xe6\x97\xa5 \xf0\x9f\xa6\x80\
    \xff\xfe\0\x07\nsplit\r\r\ntab\there\r\n\xd7\xa9\xd7\x9c\xd7\x95\xd7\x9d\nno newline";

#[test]
fn log_keeps_every_byte_except_folded_progress() {
    let want = b" +0.00s | one\r\n +0.00s | \n +0.00s | \x1b[31mred\n +0.00s | still\x1b[0m\n\
        \x20+0.00s | 100%\n +0.00s | caf\xc3\xa9 \xe6\x97\xa5 \xf0\x9f\xa6\x80\xff\xfe\0\x07\n\
        \x20+0.00s | split\r\n +0.00s | tab\there\r\n +0.00s | \xd7\xa9\xd7\x9c\xd7\x95\xd7\x9d\n\
        \x20+0.00s | no newline\n";
    let mut random = Random::new(7);
    let mut all = vec![vec![MIXED], MIXED.chunks(1).collect()];
    all.extend((1..MIXED.len()).map(|i| vec![&MIXED[..i], &MIXED[i..]]));
    all.extend((0..50).map(|_| random_parts(MIXED, &mut random, 9)));
    let mut first: Option<Vec<TimedLine>> = None;
    for parts in all {
        let mut rig = Rig::new(Display::Log);
        rig.tracker.style.ascii = true;
        parts.iter().for_each(|p| rig.feed(OUT, 0.0, p));
        let lines = rig.finish(0.0);
        assert_eq!(
            String::from_utf8_lossy(&rig.written.lock().unwrap()),
            String::from_utf8_lossy(want)
        );
        assert_eq!(lines.len(), 10);
        assert_eq!(lines[4].redraws, 2);
        assert_eq!(first.get_or_insert_with(|| lines.clone()), &lines);
    }
}

#[test]
fn raw_passes_everything_through() {
    let bytes: Vec<u8> = (0..=255u8).cycle().take(5000).collect();
    let mut random = Random::new(3);
    for _ in 0..20 {
        let mut rig = Rig::new(Display::Raw);
        for part in random_parts(&bytes, &mut random, 300) {
            rig.feed(OUT, 0.0, part);
            rig.tick(10_000.0);
        }
        rig.finish(0.0);
        assert!(*rig.written.lock().unwrap() == bytes);
    }
}

#[test]
fn hidden_shows_nothing_and_records_everything() {
    let mut rig = Rig::new(Display::Hidden);
    rig.feed(OUT, 1.0, b"a\nb");
    rig.tick(5_000.0);
    assert_eq!(texts(&rig.finish(6_000.0)), ["a", "b"]);
    assert!(rig.output().is_empty());
}

#[test]
fn delta_is_the_time_since_the_previous_line_of_either_stream() {
    let mut rig = Rig::new(Display::Log);
    rig.feed(OUT, 100.0, b"out 1\n");
    rig.feed(ERR, 1_100.0, b"err ");
    rig.feed(OUT, 1_600.0, b"out 2\n");
    // Complete after the other line, and as late as its last piece of text.
    rig.feed(ERR, 4_600.0, b"1");
    rig.feed(ERR, 5_000.0, b"\n");
    rig.feed(OUT, 5_600.0, b"\nx");
    let lines = rig.finish(9_000.0);
    let got: Vec<_> = lines.iter().map(|l| (l.text.as_str(), l.stream, l.delta_ms)).collect();
    assert_eq!(
        got,
        [
            ("out 1", OUT, 100.0),
            ("out 2", OUT, 1_500.0),
            ("err 1", ERR, 3_000.0),
            ("", OUT, 1_000.0),
            ("x", OUT, 0.0),
        ]
    );
    assert_eq!(
        rig.output(),
        " +0.10s │ out 1\n +1.50s │ out 2\n +3.00s │ err 1\n +1.00s │ \n +0.00s │ x\n"
    );
}

#[test]
fn streams_do_not_tear_each_others_lines() {
    for display in [Display::Log, Display::Live] {
        let mut rig = Rig::new(display);
        for (stream, text) in
            [(OUT, "first "), (ERR, "warn"), (OUT, "half\nsec"), (ERR, "ing\n"), (OUT, "ond\n")]
        {
            rig.feed(stream, 0.0, text.as_bytes());
        }
        rig.finish(0.0);
        assert_eq!(rig.screen(), [" +0.00s │ first half", " +0.00s │ warning", " +0.00s │ second"]);
    }
}

#[test]
fn unfinished_lines_make_room_for_the_other_stream() {
    let mut rig = Rig::new(Display::Live);
    rig.feed(OUT, 0.0, b"Continue? ");
    rig.tick(100.0);
    assert_eq!(rig.screen(), [" +0.10s │ Continue?"]);
    rig.feed(ERR, 200.0, b"warning\n");
    rig.tick(300.0);
    assert_eq!(rig.screen(), [" +0.20s │ warning", " +0.10s │ Continue?"]);
    rig.feed(OUT, 400.0, b"y\n");
    assert_eq!(rig.screen(), [" +0.20s │ warning", " +0.20s │ Continue? y"]);
    assert_eq!(texts(&rig.finish(500.0)), ["warning", "Continue? y"]);
}

#[test]
fn a_growing_row_of_dots_is_kept_up_to_date() {
    let mut rig = Rig::new(Display::Live);
    for i in 0..6 {
        rig.feed(OUT, 50.0 * f64::from(i), b".");
        rig.tick(50.0 * f64::from(i) + 10.0);
    }
    assert_eq!(rig.screen(), [" +0.26s │ ......"]);
}

#[test]
fn progress_is_visible_without_waiting_for_silence() {
    let mut rig = Rig::new(Display::Live);
    rig.feed(OUT, 0.0, b"\r10%");
    rig.feed(OUT, 10.0, b"\r20%");
    assert_eq!(rig.screen(), [" +0.01s │ 20%"]);
    rig.feed(OUT, 20.0, b"\r30%\r");
    assert_eq!(rig.screen(), [" +0.02s │ 30%"]);
    // Too wide for one row: cut, because a wrapped row cannot be redrawn in place.
    rig.feed(OUT, 30.0, format!("[{}]\r", "#".repeat(60)).as_bytes());
    assert_eq!(rig.screen().len(), 1);
    rig.feed(OUT, 40.0, b"\x1b[K100%\n");
    let lines = rig.finish(50.0);
    assert_eq!(rig.screen(), [" +0.04s │ 100%"]);
    assert_eq!((texts(&lines), lines[0].redraws), (vec!["100%"], 4));
}

#[test]
fn live_screen_does_not_depend_on_chunks() {
    let mut text = Vec::new();
    for i in 0..30 {
        text.extend_from_slice(
            format!("line {i} \x1b[3{}mcolour\x1b[39m é日\r\n", i % 8).as_bytes(),
        );
        text.extend_from_slice(b"1%\r2%\r3%\n");
    }
    let mut random = Random::new(11);
    let mut want = None;
    for round in 0..40 {
        let mut rig = Rig::with_color(Display::Live, true);
        let parts = match round {
            0 => vec![&text[..]],
            1 => text.chunks(1).collect(),
            _ => random_parts(&text, &mut random, 40),
        };
        for part in parts {
            rig.feed(OUT, 0.0, part);
            if random.below(4) == 0 {
                rig.tick(random.below(900) as f64);
            }
        }
        let lines = rig.finish(0.0);
        assert_eq!(lines.len(), 60);
        let screen = rig.screen();
        assert_eq!(screen.len(), 60);
        assert_eq!(want.get_or_insert_with(|| screen.clone()), &screen);
    }
}

#[test]
fn colours_continue_behind_the_gutter() {
    let mut rig = Rig::with_color(Display::Log, true);
    rig.feed(OUT, 0.0, b"\x1b[1;32mgreen\nstill\x1b[0m\nplain\n");
    rig.finish(0.0);
    let gutter = "\x1b[2m +0.00s\x1b[0m \x1b[2m│\x1b[0m ";
    assert_eq!(
        rig.output(),
        format!("{gutter}\x1b[1;32mgreen\x1b[0m\n{gutter}\x1b[1;32mstill\x1b[0m\n{gutter}plain\n")
    );
}

#[test]
fn status_line_comes_and_goes() {
    let mut rig = Rig::new(Display::Live);
    rig.feed(OUT, 100.0, b"compiling\n");
    rig.tick(300.0);
    assert_eq!(rig.screen(), [" +0.10s │ compiling"]);
    rig.tick(1_100.0);
    assert_eq!(rig.screen(), [" +0.10s │ compiling", " +1.00s │ ⋯ cc ×2"]);
    rig.feed(ERR, 2_100.0, b"ok\n");
    assert_eq!(rig.screen(), [" +0.10s │ compiling", " +2.00s │ ok"]);
    rig.tick(9_000.0);
    rig.finish(9_100.0);
    assert_eq!(rig.screen(), [" +0.10s │ compiling", " +2.00s │ ok"]);
}

#[test]
fn prompt_keeps_its_cursor_while_the_gutter_counts() {
    let mut rig = Rig::new(Display::Live);
    rig.feed(OUT, 0.0, b"Name: ");
    rig.tick(100.0);
    rig.tick(3_000.0);
    assert_eq!(rig.screen(), [" +3.00s │ Name:"]);
    assert!(rig.output().ends_with("\x1b7\r +3.00s │ \x1b8"));
}

#[test]
fn huge_line_passes_through_in_bounded_memory() {
    let chunk = [b'x'; 64 * 1024];
    for display in [Display::Log, Display::Live] {
        let mut rig = Rig::new(display);
        for _ in 0..160 {
            rig.feed(OUT, 0.0, &chunk);
            rig.tick(1_000.0);
            assert!(rig.tracker.lanes[0].line.capacity() <= 4 * MAX_BUFFERED_LINE);
            assert!(rig.tracker.lanes[0].text.len() <= MAX_TEXT_BYTES);
        }
        rig.feed(OUT, 0.0, b"\nend\n");
        let lines = rig.finish(0.0);
        assert_eq!(lines.len(), 2);
        assert_eq!(rig.output().matches('x').count(), 160 * chunk.len());
        assert!(rig.output().ends_with("x\n +0.00s │ end\n"));
    }
}

#[test]
fn streamed_line_and_the_other_stream_share_a_terminal() {
    let mut rig = Rig::new(Display::Live);
    // Wider than the terminal, so it is not kept back.
    rig.feed(OUT, 0.0, &[b'a'; 45]);
    rig.tick(100.0);
    rig.feed(ERR, 200.0, b"warning\n");
    rig.tick(1_000.0);
    rig.feed(OUT, 1_100.0, b"bbb");
    rig.feed(OUT, 1_200.0, b"\nnext\n");
    rig.feed(OUT, 1_300.0, &[b'c'; 45]);
    rig.tick(1_400.0);
    rig.feed(ERR, 1_500.0, b"more\n");
    rig.feed(OUT, 1_600.0, b"\nlast\n");
    rig.finish(2_000.0);
    let a = "a".repeat(40);
    let c = "c".repeat(40);
    assert_eq!(
        rig.screen(),
        [
            &format!(" +0.10s │ {a}"),
            "aaaaa",
            " +0.20s │ warning",
            "        │ bbb",
            " +0.10s │ next",
            &format!(" +0.20s │ {c}"),
            "ccccc",
            " +0.30s │ more",
            " +0.10s │ last",
        ]
    );
}

#[test]
fn raw_terminal_gets_a_missing_newline_once() {
    for (parts, want) in [
        (vec![(OUT, "a")], "a\x1b[0m\n"),
        (vec![(OUT, "a"), (ERR, "b\n")], "ab\n"),
        (vec![(ERR, "b\n"), (OUT, "a")], "b\na\x1b[0m\n"),
        (vec![], ""),
    ] {
        let mut rig = Rig::new(Display::Raw);
        rig.tracker.lanes.iter_mut().for_each(|l| l.sink.is_terminal = true);
        parts.iter().for_each(|(s, t)| rig.feed(*s, 0.0, t.as_bytes()));
        rig.finish(0.0);
        assert_eq!(rig.output(), want);
    }
}

#[test]
fn a_reader_that_is_gone_is_noticed_per_stream() {
    for (error, gone) in test_util::WRITE_ERRORS {
        for display in [Display::Raw, Display::Log] {
            let (err, _) = Buffer::new();
            let out = Sink::new(Box::new(test_util::Failing(error)), display, false);
            let err = Sink::new(Box::new(err), display, false);
            let mut tracker = PipeTracker::new(&options(COLS, 10), out, err);
            tracker.on_bytes(ERR, 0.0, b"err\n");
            assert!(!tracker.reader_gone(OUT) && !tracker.reader_gone(ERR));
            tracker.on_bytes(OUT, 0.0, b"out\n");
            assert_eq!((tracker.reader_gone(OUT), tracker.reader_gone(ERR)), (gone, false));
            assert_eq!(texts(&tracker.take_output().lines), ["err", "out"]);
        }
    }
}

/// A Chinese console, and a tool that does not write UTF-8.
#[cfg(windows)]
mod code_page {
    use super::*;

    /// "hello" in code page 936.
    const HELLO: &[u8] = b"\xc4\xe3\xba\xc3";

    fn rig(display: Display, is_terminal: bool) -> Rig {
        let mut rig = Rig::new(display);
        for lane in &mut rig.tracker.lanes {
            lane.sink.is_terminal = is_terminal;
            lane.sink.code_page = || 936;
        }
        rig
    }

    #[test]
    fn a_console_shows_the_text() {
        let bytes = [HELLO, b" ok\r\n\xe4\xbd\xa0 utf-8\n"].concat();
        let mut parts: Vec<Vec<&[u8]>> =
            (1..bytes.len()).map(|i| vec![&bytes[..i], &bytes[i..]]).collect();
        parts.push(bytes.chunks(1).collect());
        for parts in parts {
            for display in [Display::Live, Display::Raw] {
                let mut rig = rig(display, true);
                parts.iter().for_each(|p| rig.feed(OUT, 0.0, p));
                assert_eq!(texts(&rig.finish(0.0)), ["你好 ok", "你 utf-8"]);
                if display == Display::Live {
                    assert_eq!(rig.screen(), [" +0.00s │ 你好 ok", " +0.00s │ 你 utf-8"]);
                } else {
                    assert_eq!(rig.output(), "你好 ok\r\n你 utf-8\n");
                }
            }
        }
    }

    #[test]
    fn unfinished_lines_are_text_too() {
        let mut rig = rig(Display::Live, true);
        rig.feed(OUT, 0.0, &HELLO[..3]);
        rig.tick(100.0);
        assert_eq!(rig.screen(), [" +0.10s │ 你"]);
        rig.feed(OUT, 200.0, &HELLO[3..]);
        rig.tick(300.0);
        assert_eq!(rig.screen(), [" +0.30s │ 你好"]);
        // Too long to be kept back, and cut inside of a character.
        rig.feed(OUT, 400.0, &HELLO.repeat(10));
        rig.feed(OUT, 400.0, &HELLO[..1]);
        rig.tick(500.0);
        rig.feed(OUT, 600.0, &HELLO[1..]);
        rig.feed(OUT, 600.0, b"\n");
        assert_eq!(texts(&rig.finish(700.0)), ["你好".repeat(12)]);
        assert!(rig.output().ends_with(&format!("{}\n", "你好".repeat(12))), "{}", rig.output());
    }

    #[test]
    fn files_and_pipes_get_the_bytes() {
        let mut rig = rig(Display::Log, false);
        rig.feed(OUT, 0.0, HELLO);
        assert_eq!(texts(&rig.finish(0.0)), ["你好"]);
        let gutter = " +0.00s │ ".as_bytes();
        assert_eq!(*rig.written.lock().unwrap(), [gutter, HELLO, b"\n"].concat());
    }
}

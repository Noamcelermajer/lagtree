//! Checks on whole cards, most of all with traces that try to break them.

use std::collections::HashSet;

use super::canvas::{color, mono, sans, WIDTH};
use super::*;
use crate::analyze::{Lane, Waterfall};
use crate::diff::{
    BeforeAfter, Confidence, Delta, GroupDiff, Side, StallDiff, DIFF_SCHEMA_VERSION,
};
use crate::model::{
    CaptureMethod, IoMode, MultiRunStats, ProcessSpan, StallContributor, StallEvent, StreamKind,
    TimedLine,
};
use crate::render::format;
use crate::testdata::{build_trace, even_cpu, line, span};

/// Text that is hard to display or to embed.
const NASTY: [&str; 12] = [
    "",
    "   ",
    "</text><script>alert(1)</script>",
    "\" onload=\"alert(1)\" x='&amp;",
    "]]> <!-- & &#0; &bogus;",
    "\0\x01\x08\x1b[31mred\x1b[0m\x7f\u{9f}\u{fffe}\u{ffff}\u{fdd0}",
    "\u{202e}gnp.exe\u{202c} \u{2066}x\u{2069}\u{2028}y",
    "שלום עולם (test) 123",
    "مرحبا بالعالم ﷽ abc",
    "日本語のとても長いファイル名がここにあります.txt",
    "🦀👩‍👩‍👧‍👦🇮🇱❤️ done",
    "WWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWW",
];

const DAMAGED: [f64; 7] =
    [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -5.0, 0.0, f64::MAX, f64::MIN_POSITIVE];

fn options(max_lanes: usize, max_stalls: usize) -> ReportOptions {
    ReportOptions { max_lanes, max_stalls, ..ReportOptions::default() }
}

fn lane(name: &str, depth: usize, intervals: &[(f64, f64)]) -> Lane {
    let end = intervals.iter().map(|i| i.1).fold(0.0, f64::max);
    Lane {
        name: name.to_string(),
        detail: Some("detail".to_string()),
        count: intervals.len(),
        depth,
        start_ms: intervals.first().map_or(0.0, |i| i.0),
        end_ms: end,
        busy_ms: end,
        cpu_ms: end,
        peak_rss_bytes: 1 << 20,
        io_bytes: 1 << 20,
        intervals: intervals.to_vec(),
        most_at_once: intervals.len(),
        cpu_pieces: even_cpu(intervals, 1.0),
        measured: true,
        still_running: false,
    }
}

/// One lane for every process. These tests are about drawing lanes, not building them.
fn unfolded(trace: &Trace) -> Waterfall {
    let depth = |p: &ProcessSpan| {
        let mut parent = p.parent_id;
        let mut depth = 0;
        while let Some(p) = parent.and_then(|id| trace.processes.iter().find(|p| p.id == id)) {
            parent = p.parent_id;
            depth += 1;
        }
        depth
    };
    let lanes = trace
        .processes
        .iter()
        .map(|p| {
            let mut lane = lane(&p.name, depth(p), &[(p.start_ms, p.end_ms)]);
            lane.cpu_ms = p.cpu_total_ms();
            lane.still_running = !p.exited;
            lane
        })
        .collect();
    Waterfall { lanes, ..Waterfall::default() }
}

fn draw(trace: &Trace, opts: &ReportOptions) -> String {
    report::render(trace, &unfolded(trace), opts)
}

fn nasty_trace(text: &str) -> Trace {
    let mut t = build_trace();
    t.id = text.into();
    t.os = text.into();
    t.arch = text.into();
    t.started_at_utc = text.into();
    t.command = vec![text.into(), text.into(), "x".repeat(300)];
    for p in &mut t.processes {
        p.name = text.into();
    }
    let other = t.stalls[1].active_processes[0].clone();
    t.stalls[0].active_processes.push(other);
    for s in &mut t.stalls {
        s.previous_line = Some(text.repeat(5));
        s.next_line = Some(text.into());
        for p in &mut s.active_processes {
            p.name = text.into();
            p.detail = Some(text.into());
            p.count = usize::MAX;
        }
    }
    t
}

fn damaged_trace(value: f64) -> Trace {
    let mut t = build_trace();
    t.wall_ms = value;
    t.total_cpu_ms = value;
    t.peak_rss_bytes = u64::MAX;
    t.total_io_bytes = u64::MAX;
    for (i, p) in t.processes.iter_mut().enumerate() {
        if i % 2 == 0 {
            p.start_ms = value;
        } else {
            p.end_ms = value;
        }
        p.cpu_user_ms = value;
    }
    for s in &mut t.stalls {
        s.start_ms = value;
        s.duration_ms = value;
        s.cpu_ms = value;
    }
    t.multi_run = Some(MultiRunStats {
        runs: usize::MAX,
        warmup: 0,
        wall_ms_samples: vec![value],
        median_ms: value,
        min_ms: value,
        max_ms: value,
    });
    t
}

fn sample_diff() -> TraceDiff {
    let side = |id: &str| Side {
        id: id.into(),
        started_at_utc: "2027-01-01T12:00:00Z".into(),
        command: "cargo build".into(),
        exit_code: 0,
        interrupted: false,
        runs: 1,
        wall_range_ms: None,
        os: "linux".into(),
        arch: "x86_64".into(),
        cpus: 16,
        io_mode: IoMode::Pty,
        capture_method: CaptureMethod::LinuxProcfsPoll,
    };
    let group = |name: &str, (b, a), before, after| GroupDiff {
        name: name.into(),
        count: BeforeAfter::new(b, a),
        busy_ms: Delta::new(before, after),
        cpu_ms: Delta::new(before, after),
        peak_rss_bytes: Delta::new(1e6, 1e6),
        io_bytes: Delta::new(1e6, 1e6),
        only_waited: false,
    };
    let stall = |line: &str, before, after| StallDiff {
        waiting_for: Some(line.into()),
        duration_ms: BeforeAfter::new(before, after),
        incomplete: false,
        culprit: Some("rustc".into()),
    };
    TraceDiff {
        schema_version: DIFF_SCHEMA_VERSION,
        before: side("20270101-120000-aaaa"),
        after: side("20270101-121500-bbbb"),
        same_command: true,
        wall_ms: Delta::new(12_000.0, 7_600.0),
        confidence: Confidence::SingleRun,
        cpu_ms: Delta::new(30_000.0, 31_000.0),
        peak_rss_bytes: Delta::new(8e8, 8e8),
        io_bytes: Delta::new(6e7, 5e7),
        processes: BeforeAfter::new(20, 19),
        groups: vec![
            group("cargo", (1, 1), 12_000.0, 7_600.0),
            group("git fetch", (1, 0), 2_480.0, 0.0),
            group("esbuild", (0, 3), 0.0, 900.0),
            group("rustc", (17, 16), 9_200.0, 9_400.0),
            group("ld", (1, 1), 950.0, 1_000.0),
            group("cc", (4, 4), 500.0, 500.0),
        ],
        stalls: vec![
            stall("Finished", Some(3_590.0), Some(1_690.0)),
            stall("Compiling", Some(2_540.0), None),
            stall("Bundling", None, Some(700.0)),
        ],
    }
}

fn nasty_diff(text: &str, value: f64) -> TraceDiff {
    let mut d = sample_diff();
    d.same_command = false;
    for side in [&mut d.before, &mut d.after] {
        side.id = text.into();
        side.started_at_utc = text.into();
        side.command = text.repeat(20);
        side.exit_code = i32::MIN;
        side.runs = usize::MAX;
    }
    d.wall_ms = Delta::new(value, 1.0);
    d.cpu_ms = Delta::new(1.0, value);
    d.peak_rss_bytes = Delta::new(value, value);
    d.io_bytes = Delta::new(u64::MAX as f64, value);
    d.processes = BeforeAfter::new(usize::MAX, 1);
    for g in &mut d.groups {
        g.name = text.into();
        g.count = BeforeAfter::new(usize::MAX, 7);
        g.busy_ms.after = value;
    }
    for s in &mut d.stalls {
        s.waiting_for = Some(text.into());
        s.culprit = Some(text.into());
        s.duration_ms.after = Some(value);
    }
    d
}

#[derive(Debug)]
struct Element {
    name: String,
    attrs: Vec<(String, String)>,
    /// Index of the enclosing element.
    parent: Option<usize>,
    /// Decoded text directly inside.
    text: String,
}

impl Element {
    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs.iter().find(|a| a.0 == name).map(|a| a.1.as_str())
    }

    fn number(&self, name: &str) -> f64 {
        let value = self.attr(name).unwrap_or_else(|| panic!("no {name} in {self:?}"));
        let n: f64 = value.parse().unwrap_or_else(|_| panic!("{name}={value:?}"));
        assert!(n.is_finite(), "{name}={value:?}");
        n
    }
}

/// Resolve entities and reject everything that is not allowed in XML character data.
fn decode(raw: &str) -> String {
    let legal = |c: char| {
        matches!(c, '\n' | ' '..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..)
            && !('\u{7f}'..='\u{9f}').contains(&c)
    };
    assert!(raw.chars().all(legal), "illegal character in {raw:?}");
    assert!(!raw.contains(['<', '>']), "stray markup in {raw:?}");
    let mut out = String::new();
    let mut rest = raw;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        let end = at + rest[at..].find(';').unwrap_or_else(|| panic!("bare & in {raw:?}"));
        out.push(match &rest[at..=end] {
            "&amp;" => '&',
            "&lt;" => '<',
            "&gt;" => '>',
            "&quot;" => '"',
            "&#39;" => '\'',
            other => panic!("unknown entity {other}"),
        });
        rest = &rest[end + 1..];
    }
    out + rest
}

/// A strict reader for the small part of XML that the cards need: no comments, no CDATA,
/// no processing instructions, double quotes only.
fn parse(svg: &str) -> Vec<Element> {
    let mut elements: Vec<Element> = Vec::new();
    let mut open: Vec<usize> = Vec::new();
    let mut rest = svg;
    while let Some(at) = rest.find('<') {
        let text = decode(&rest[..at]);
        match open.last() {
            Some(&i) => elements[i].text.push_str(&text),
            None => assert!(text.trim().is_empty(), "text outside of the root: {text:?}"),
        }
        let end = at + rest[at..].find('>').expect("unfinished tag");
        let tag = &rest[at + 1..end];
        rest = &rest[end + 1..];
        if let Some(name) = tag.strip_prefix('/') {
            let i = open.pop().expect("closing tag without an opening one");
            assert_eq!(elements[i].name, name, "wrong closing tag");
            continue;
        }
        let (tag, empty) = tag.strip_suffix('/').map_or((tag, false), |t| (t, true));
        let (name, mut attributes) = tag.split_once(' ').unwrap_or((tag, ""));
        assert!(!name.is_empty() && name.chars().all(|c| c.is_ascii_alphabetic()), "<{tag}>");
        assert!(!(open.is_empty() && !elements.is_empty()), "more than one root");
        let mut attrs: Vec<(String, String)> = Vec::new();
        while !attributes.trim().is_empty() {
            let (key, after) = attributes.trim_start().split_once("=\"").expect("unquoted value");
            let (value, after) = after.split_once('"').expect("unfinished value");
            assert!(key.chars().all(|c| c.is_ascii_alphabetic() || c == '-'), "attribute {key:?}");
            assert!(attrs.iter().all(|a| a.0 != key), "{key} twice in <{tag}>");
            assert!(after.is_empty() || after.starts_with(' '), "no space after {key}");
            attrs.push((key.to_string(), decode(value)));
            attributes = after;
        }
        let parent = open.last().copied();
        if !empty {
            open.push(elements.len());
        }
        elements.push(Element { name: name.to_string(), attrs, parent, text: String::new() });
    }
    assert!(rest.trim().is_empty() && open.is_empty(), "unclosed elements");
    elements
}

/// Left, top, right, bottom.
type Bounds = (f64, f64, f64, f64);

/// Extent of a path. Panics if there is anything but commands and plain decimals.
fn path_bounds(data: &str) -> Bounds {
    let (mut x, mut y) = (0.0f64, 0.0f64);
    let mut bounds = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
    let mut rest = data;
    while let Some(command) = rest.chars().next() {
        let after = &rest[1..];
        let end = after.find(|c: char| c.is_ascii_alphabetic()).unwrap_or(after.len());
        let n: Vec<f64> = after[..end]
            .split_whitespace()
            .map(|n| n.parse().unwrap_or_else(|_| panic!("{n:?} in path {data}")))
            .collect();
        match (command, &n[..]) {
            ('M' | 'L', [a, b]) => (x, y) = (*a, *b),
            ('H', [a]) => x = *a,
            ('V', [a]) => y = *a,
            ('h', [a]) => x += a,
            ('v', [a]) => y += a,
            ('z' | 'Z', []) => {}
            _ => panic!("unexpected {command}{n:?} in path {data}"),
        }
        bounds = (bounds.0.min(x), bounds.1.min(y), bounds.2.max(x), bounds.3.max(y));
        rest = &after[end..];
    }
    bounds
}

/// Where a `<text>` is expected to be drawn.
fn text_box(elements: &[Element], index: usize) -> Bounds {
    let e = &elements[index];
    let size = e.number("font-size");
    let font = if e.attr("font-family").is_some() { sans(size) } else { mono(size) };
    let weigh = |e: &Element, text: &str| {
        let bold = e.attr("font-weight").is_some();
        if bold { font.bold() } else { font }.width(text)
    };
    let mut width = weigh(e, &e.text);
    for t in elements.iter().filter(|t| t.parent == Some(index)) {
        assert_eq!(t.name, "tspan");
        let gap = if t.attr("dx").is_some() { t.number("dx") } else { 0.0 };
        width += gap + weigh(t, &t.text);
    }
    let (x, y) = (e.number("x"), e.number("y"));
    let left = match e.attr("text-anchor") {
        None => x,
        Some("middle") => x - width / 2.0,
        Some("end") => x - width,
        Some(other) => panic!("text-anchor {other}"),
    };
    (left, y - 0.75 * size, left + width, y + 0.2 * size)
}

/// Everything that must hold for any card.
fn check(svg: &str) -> Vec<Element> {
    let elements = parse(svg);
    let root = &elements[0];
    assert_eq!(root.name, "svg");
    let (width, height) = (root.number("width"), root.number("height"));
    assert_eq!(width, WIDTH);
    assert_eq!(root.attr("viewBox"), Some(format!("0 0 {width} {height}").as_str()));

    let inside = |what: &str, (left, top, right, bottom): Bounds| {
        assert!(
            left >= 0.0 && top >= 0.0 && right <= width && bottom <= height,
            "{what} at {left} {top} {right} {bottom} leaves the card of {width} x {height}"
        );
    };
    let mut ids = HashSet::new();
    let mut texts: Vec<(Bounds, &Element)> = Vec::new();
    for (i, e) in elements.iter().enumerate() {
        for (key, value) in &e.attrs {
            assert!(!key.starts_with("on") && !key.contains("href"), "attribute {key}");
            if let Some(target) = value.strip_prefix("url(") {
                let id = target.strip_prefix('#').and_then(|t| t.strip_suffix(')'));
                assert!(ids.contains(id.expect("external reference")), "missing {value}");
            }
            if key == "id" {
                assert!(ids.insert(value.as_str()), "id {value} used twice");
            }
        }
        match e.name.as_str() {
            "svg" | "title" | "desc" | "g" | "clipPath" | "tspan" => {}
            "rect" => {
                let (x, y) = (e.number("x"), e.number("y"));
                let (w, h) = (e.number("width"), e.number("height"));
                assert!(w >= 0.0 && h >= 0.0, "{e:?}");
                inside("rect", (x, y, x + w, y + h));
            }
            "circle" => {
                let (x, y, r) = (e.number("cx"), e.number("cy"), e.number("r"));
                inside("circle", (x - r, y - r, x + r, y + r));
            }
            "path" => inside("path", path_bounds(e.attr("d").unwrap())),
            "text" => {
                let bounds = text_box(&elements, i);
                inside("text", bounds);
                texts.push((bounds, e));
            }
            other => panic!("unexpected element {other}"),
        }
    }
    for (i, (a, first)) in texts.iter().enumerate() {
        for (b, second) in &texts[i + 1..] {
            let apart = a.2 <= b.0 + 0.1 || b.2 <= a.0 + 0.1 || a.3 <= b.1 || b.3 <= a.1;
            assert!(apart, "text overlaps: {a:?} {first:?} and {b:?} {second:?}");
        }
    }
    elements
}

fn all_text(elements: &[Element]) -> String {
    elements.iter().map(|e| e.text.as_str()).collect::<Vec<_>>().join("|")
}

#[test]
fn checker_finds_mistakes() {
    for bad in [
        "<svg><g></svg>",
        "<svg a=b></svg>",
        "<svg a=\"1\" a=\"2\"></svg>",
        "<svg>&nbsp;</svg>",
        "<svg>a & b</svg>",
        "<svg>\u{1}</svg>",
        "<svg>\u{fffe}</svg>",
        "<svg/><svg/>",
        "<svg>",
    ] {
        let result = std::panic::catch_unwind(|| parse(bad));
        assert!(result.is_err(), "{bad:?} was accepted");
    }
    assert_eq!(parse("<svg a=\"&lt;\"><g/>x&amp;</svg>")[0].text, "x&");
}

#[test]
fn ordinary_card() {
    let t = build_trace();
    let text = all_text(&check(&draw(&t, &options(0, 5))));
    for expected in [
        "lagtree: cargo build",
        "exit 0",
        "up to 9 at once",
        "Logical I/O",
        "win32-job-iocp (exact)",
        "20270101-120000-aaaa",
        "2027-01-01 12:00 UTC",
        "Compiling crate_0 v0.1.0",
        "git fetch",
        &format::duration(12_000.0),
        &format::duration(3_590.0),
    ] {
        assert!(text.contains(expected), "{expected:?} is missing in {text}");
    }
    check(&report(&t, &ReportOptions::default()));
}

#[test]
fn hostile_text() {
    for text in NASTY {
        for (lanes, stalls) in [(0, 5), (12, 0)] {
            check(&draw(&nasty_trace(text), &options(lanes, stalls)));
        }
        check(&report(&nasty_trace(text), &ReportOptions::default()));
        check(&diff_report(&nasty_diff(text, 5.0), &ReportOptions::default()));
    }
}

#[test]
fn damaged_numbers() {
    for value in DAMAGED {
        check(&draw(&damaged_trace(value), &options(0, 5)));
        check(&report(&damaged_trace(value), &ReportOptions::default()));
        check(&diff_report(&nasty_diff("x", value), &options(0, 9)));
    }
}

#[test]
fn nothing_to_show() {
    let mut t = build_trace();
    t.processes.clear();
    t.lines.clear();
    t.stalls.clear();
    t.command.clear();
    t.wall_ms = 0.0;
    t.total_cpu_ms = 0.0;
    let text = all_text(&check(&report(&t, &ReportOptions::default())));
    assert!(text.contains("No processes were captured."));
    assert!(text.contains("No long wait between output lines."));

    let mut d = sample_diff();
    d.groups.clear();
    d.stalls.clear();
    d.wall_ms = Delta::default();
    let text = all_text(&check(&diff_report(&d, &ReportOptions::default())));
    assert!(text.contains("No process group changed noticeably."));
    assert!(text.contains("no change"));
}

#[test]
fn many_lanes_and_deep_trees() {
    let mut t = build_trace();
    t.processes = (0..60u64)
        .map(|i| {
            let start = i as f64 * 100.0;
            span(i, i.checked_sub(1), &format!("level-{i}-{}", "x".repeat(40)), start, 12_000.0)
        })
        .collect();
    t.stalls = (0..40)
        .map(|i| StallEvent {
            start_ms: i as f64 * 3.0,
            end_ms: i as f64 * 3.0 + 2.0,
            duration_ms: 2.0,
            previous_line: None,
            next_line: Some("b".into()),
            redraws: 3,
            cpu_ms: 1.0,
            active_processes: vec![StallContributor {
                name: "x".into(),
                detail: None,
                count: 1,
                overlap_ms: 1.0,
                cpu_ms: 1.0,
                measured: true,
            }],
            more_groups: 0,
        })
        .collect();
    check(&draw(&t, &options(0, 40)));
    let mut fall = unfolded(&t);
    fall.lanes.truncate(40);
    (fall.hidden_lanes, fall.hidden_processes) = (1, 20);
    let text = all_text(&check(&report::render(&t, &fall, &options(40, 5))));
    assert!(text.contains("1 more row with 20 processes not shown."));
}

#[test]
fn folded_lanes_stay_small() {
    let t = build_trace();
    let few: Vec<(f64, f64)> = (0..8).map(|i| (i as f64 * 100.0, 9_000.0)).collect();
    let many: Vec<(f64, f64)> =
        (0..20_000).map(|i| (i as f64 * 0.5, i as f64 * 0.5 + 40.0)).collect();
    let short: Vec<(f64, f64)> = (0..20_000).map(|i| (i as f64 * 0.5, i as f64 * 0.5)).collect();
    let lanes = vec![lane("few", 0, &few), lane("many", 1, &many), lane("short", 1, &short)];
    let svg = report::render(&t, &Waterfall { lanes, ..Waterfall::default() }, &options(0, 5));
    check(&svg);
    assert!(svg.len() < 60_000, "{} bytes", svg.len());
}

#[test]
fn cards_do_not_reveal_paths() {
    let mut t = build_trace();
    t.cwd = r"C:\Users\Zelda Fitz\secret project".into();
    t.command = vec![r"C:\Users\Zelda Fitz\tools\cc.exe".into(), r"/home/zelda/x.c".into()];
    for p in &mut t.processes {
        p.exe_path = r"C:\Users\Zelda Fitz\tools\cc.exe".into();
        p.command_line = Some(r"C:\Users\Zelda Fitz\tools\cc.exe -c x.c".into());
    }
    t.warnings.push(r"cannot read C:\Users\Zelda Fitz\x".into());
    t.stalls[0].previous_line = Some(r"Compiling app (C:\Users\Zelda Fitz\secret project)".into());
    t.stalls[1].next_line = Some("wrote C:/Users/Zelda Fitz/secret project/out/app.js".into());
    let mut d = sample_diff();
    d.stalls[0].waiting_for = Some("wrote /home/zelda/out/app.js".into());
    d.before.command = "/home/zelda/tools/cc /home/zelda/x.c".into();
    d.after.command = d.before.command.clone();
    let commands_differ = TraceDiff { same_command: false, ..d.clone() };
    for svg in [
        draw(&t, &options(0, 5)),
        report(&t, &ReportOptions::default()),
        diff_report(&d, &ReportOptions::default()),
        diff_report(&commands_differ, &ReportOptions::default()),
    ] {
        let text = all_text(&check(&svg)).to_lowercase();
        for secret in ["zelda", "fitz", "users", "tools"] {
            assert!(!text.contains(secret), "{secret:?} in {text}");
        }
    }
}

#[test]
fn output_is_deterministic() {
    let t = nasty_trace(NASTY[7]);
    let opts = ReportOptions::default();
    assert_eq!(report(&t, &opts), report(&t, &opts));
    assert_eq!(diff_report(&sample_diff(), &opts), diff_report(&sample_diff(), &opts));
}

#[test]
fn states_of_a_run() {
    let mut t = build_trace();
    t.exit_code = 130;
    t.interrupted = true;
    t.processes[3].exited = false;
    t.capture_method = CaptureMethod::MacosLibprocPoll;
    t.multi_run = Some(MultiRunStats {
        runs: 5,
        warmup: 1,
        wall_ms_samples: vec![],
        median_ms: 11_000.0,
        min_ms: 10_000.0,
        max_ms: 13_000.0,
    });
    t.lines = vec![TimedLine { stream: StreamKind::Stderr, ..line(1.0, 1.0, "x") }];
    let text = all_text(&check(&draw(&t, &options(0, 5))));
    for expected in [
        "interrupted, exit 130",
        "median of 5 runs",
        "Disk I/O",
        "> still running when the measurement ended.",
        &format!("fastest {}", format::duration(10_000.0)),
        &format::duration(11_000.0),
    ] {
        assert!(text.contains(expected), "{expected:?} is missing in {text}");
    }
}

#[test]
fn short_runs_have_no_average() {
    let mut t = build_trace();
    let note = |t: &Trace| all_text(&check(&report(t, &ReportOptions::default())));
    t.total_cpu_ms = 18_000.0;
    assert!(note(&t).contains("1.5 cores on average"));
    // The CPU time is counted in ticks that are longer than this run.
    (t.wall_ms, t.total_cpu_ms) = (10.0, 15.6);
    let text = note(&t);
    assert!(text.contains("too short for an average") && !text.contains("cores on"), "{text}");
}

#[test]
fn waits_count_what_they_leave_out() {
    let mut t = build_trace();
    t.stalls.truncate(1);
    let other = t.stalls[0].active_processes[0].clone();
    for name in ["a_long_name", "another_rather_long_name", "ld"] {
        let name = name.to_string();
        t.stalls[0].active_processes.push(StallContributor { name, count: 1, ..other.clone() });
    }
    let text = |t: &Trace| all_text(&check(&draw(t, &options(0, 5))));
    assert!(text(&t).contains("+ a_long_name, 2 more"), "{}", text(&t));
    t.stalls[0].more_groups = 7;
    assert!(text(&t).contains("+ a_long_name, 9 more"), "{}", text(&t));
    // Not even the longest names hide the number.
    t.stalls[0].active_processes[0].name = "x".repeat(99);
    assert!(text(&t).contains("+ 10 more"), "{}", text(&t));
}

#[test]
fn unknown_cpu_time_is_mentioned() {
    let mut t = build_trace();
    t.stalls[0].active_processes[0].measured = false;
    t.stalls[0].cpu_ms = 0.0;
    t.processes[1].measured = false;
    t.peak_rss_bytes = 0;
    t.total_io_bytes = 0;
    let text = all_text(&check(&report(&t, &ReportOptions::default())));
    assert!(text.contains("CPU time unknown: process of another user"), "{text}");
    assert!(text.contains("CPU time of 1 process of another user unknown."), "{text}");
    assert!(!text.contains("0 B") && text.matches("|unknown|").count() == 2, "{text}");
}

#[test]
fn diff_card_warns_about_interrupted_runs() {
    let mut d = sample_diff();
    d.after.interrupted = true;
    let text = all_text(&check(&diff_report(&d, &ReportOptions::default())));
    assert!(text.contains("Warning: the run after the change was interrupted"), "{text}");
}

#[test]
fn diff_card_says_what_changed() {
    let svg = diff_report(&sample_diff(), &ReportOptions::default());
    let text = all_text(&check(&svg));
    for expected in [" faster", " gone", " new", "unchanged", "one run each", "×17 → ×16"] {
        assert!(text.contains(expected), "{expected:?} is missing in {text}");
    }
    // Groups that did not change, or by less than a percent of the run, are left out.
    assert!(!text.contains("|cc|") && !text.contains("|ld|"));
    assert!(!text.contains("Warning"));
}

#[test]
fn diff_card_warns_about_unlike_runs() {
    let mut d = sample_diff();
    d.after.io_mode = IoMode::Pipe;
    d.after.os = "windows".into();
    d.after.capture_method = CaptureMethod::Win32JobIocp;
    let text = all_text(&check(&diff_report(&d, &ReportOptions::default())));
    assert!(text.contains("Warning: one run used a terminal"), "{text}");
    assert!(text.contains("add --pty or --pipe to both"), "{text}");
    assert!(text.contains("different systems, linux x86_64 and windows x86_64"), "{text}");
}

#[test]
fn waits_are_only_gone_if_that_is_known() {
    let mut d = sample_diff();
    let word = |d: &TraceDiff| {
        let elements = check(&diff_report(d, &options(0, 5)));
        let after = elements.iter().rposition(|e| e.text == "2.54s").expect("the wait");
        elements[after + 1..].iter().map(|e| e.text.clone()).filter(|t| !t.is_empty()).nth(1)
    };
    assert_eq!(word(&d).as_deref(), Some("−2.54s gone"));
    d.stalls[1].incomplete = true;
    assert_eq!(word(&d).as_deref(), Some("unknown"));
    // Almost no wait is left, but the line is still there.
    d.stalls[1] = StallDiff {
        duration_ms: BeforeAfter::new(Some(2_540.0), Some(0.0)),
        incomplete: false,
        ..d.stalls[1].clone()
    };
    assert_eq!(word(&d).as_deref(), Some("−2.54s"));
}

#[test]
fn the_ends_of_a_run_do_not_look_like_output() {
    let mut t = build_trace();
    t.stalls[0].previous_line = None;
    t.stalls[0].next_line = Some("the exit".into());
    let elements = check(&draw(&t, &options(0, 5)));
    let fill = |text: &str| elements.iter().find(|e| e.text == text).and_then(|e| e.attr("fill"));
    assert_eq!(fill("the start"), Some(color::MUTED));
    assert_eq!(fill("the exit"), Some(color::TEXT));
}

/// The colour of the large percentage.
fn headline_color(d: &TraceDiff) -> String {
    let elements = check(&diff_report(d, &ReportOptions::default()));
    let headline = elements.iter().rfind(|e| e.attr("font-size") == Some("40")).unwrap();
    headline.attr("fill").unwrap().to_string()
}

#[test]
fn diff_headline_is_only_coloured_if_it_means_something() {
    let mut d = sample_diff();
    assert_eq!(headline_color(&d), color::GOOD);
    d.wall_ms = Delta::new(7_600.0, 12_000.0);
    assert_eq!(headline_color(&d), color::BAD);
    d.wall_ms = Delta::new(12_000.0, 12_010.0);
    assert_eq!(headline_color(&d), color::MUTED);

    d.wall_ms = Delta::new(12_000.0, 11_000.0);
    d.confidence = Confidence::WithinNoise;
    (d.before.runs, d.after.runs) = (5, 5);
    d.after.exit_code = 2;
    assert_eq!(headline_color(&d), color::MUTED);
    let text = all_text(&check(&diff_report(&d, &ReportOptions::default())));
    assert!(text.contains("faster, within noise"));
    d.confidence = Confidence::FewRuns;
    assert_eq!(headline_color(&d), color::MUTED);
    let svg = diff_report(&d, &ReportOptions::default());
    assert!(svg.contains("1.00s faster, may be chance"));
    for claim in [color::GOOD, color::BAD] {
        let claims = check(&svg).iter().filter(|e| e.attr("fill") == Some(claim)).count();
        // Memory and I/O have nothing to do with the spread of the run times.
        assert!(claims <= 1, "{claims} elements in {claim}");
    }
    assert!(text.contains("median wall time of 5 runs each"));
    assert!(text.contains("Warning: the exit code changed from 0 to 2"));
}

#[test]
fn text_has_enough_contrast() {
    let channel = |hex: &str, i: usize| {
        let v = f64::from(u8::from_str_radix(&hex[i..i + 2], 16).unwrap()) / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    let luminance =
        |hex: &str| 0.2126 * channel(hex, 1) + 0.7152 * channel(hex, 3) + 0.0722 * channel(hex, 5);
    let contrast = |a: &str, b: &str| {
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    };
    for background in [color::CARD, color::PANEL] {
        for text in [color::TEXT, color::MUTED, color::GOOD, color::BAD, color::WAIT] {
            assert!(contrast(text, background) >= 4.5, "{text} on {background}");
        }
    }
    assert!(contrast(color::CARD, color::WAIT) >= 4.5);
    // Bars and other marks.
    for mark in [color::BUSY, color::TRACK, color::IDLE] {
        assert!(contrast(mark, color::CARD) >= 3.0, "{mark}");
    }
}

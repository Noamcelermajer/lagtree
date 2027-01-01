//! The before/after card.

use super::canvas::{color, mono, sans, span, Anchor, Canvas, Font, Span, LEFT, PAD, RIGHT, WIDTH};
use super::parts::{self, finite, Note, Tile};
use crate::diff::{Delta, GroupDiff, Side, TraceDiff};
use crate::render::paths::{hide_paths, public_command};
use crate::render::{format, terminal, ReportOptions};

/// More group rows than this turn the card into a table.
const MAX_GROUPS: usize = 8;
/// Relative changes below this are shown as "no change" and get no colour.
const NOTICEABLE_PERCENT: f64 = 1.0;

const LABEL_WIDTH: f64 = 236.0;
const BARS_LEFT: f64 = LEFT + LABEL_WIDTH + 16.0;
const BARS_RIGHT: f64 = 620.0;
const BEFORE: f64 = 704.0;
const AFTER: f64 = 788.0;
/// The arrows stand in a column of their own to the right of this.
const CHANGE: f64 = RIGHT - 16.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tone {
    Better,
    Worse,
    Same,
}

impl Tone {
    fn of(d: Delta) -> Self {
        let change = signed(d.change());
        let noticeable = match d.percent() {
            Some(p) => p.abs() >= NOTICEABLE_PERCENT,
            None => true,
        };
        if change == 0.0 || !noticeable {
            Tone::Same
        } else if change < 0.0 {
            Tone::Better
        } else {
            Tone::Worse
        }
    }

    fn color(self) -> &'static str {
        match self {
            Tone::Better => color::GOOD,
            Tone::Worse => color::BAD,
            Tone::Same => color::MUTED,
        }
    }

    fn bar(self) -> &'static str {
        match self {
            Tone::Same => color::BUSY,
            _ => self.color(),
        }
    }
}

fn signed(ms: f64) -> f64 {
    finite(ms.abs()) * if ms < 0.0 { -1.0 } else { 1.0 }
}

pub(super) fn render(diff: &TraceDiff, opts: &ReportOptions) -> String {
    let mut c = Canvas::new(&format!("{}-{}", diff.before.id, diff.after.id));
    let y = header(&mut c, diff);
    let y = tiles(&mut c, diff, y);
    let y = chart(&mut c, diff, opts, y);
    let y = waits(&mut c, diff, opts, y);
    let y = footer(&mut c, diff, y);
    c.finish(y, &title(diff), &description(diff))
}

fn title(diff: &TraceDiff) -> String {
    format!("lagtree before/after: {}", parts::brief(&public_command(&diff.after.command, "")))
}

fn description(diff: &TraceDiff) -> String {
    format!(
        "Wall time {} before, {} after, {}. {}",
        format::duration(finite(diff.wall_ms.before)),
        format::duration(finite(diff.wall_ms.after)),
        verdict(diff),
        diff.confidence_note()
    )
}

/// The tone of a change in time. One that may be noise is neither good nor bad.
fn time_tone(diff: &TraceDiff, time: Delta) -> Tone {
    match terminal::doubt(diff.confidence) {
        Some(_) => Tone::Same,
        None => Tone::of(time),
    }
}

/// The change of the wall time in words.
fn verdict(diff: &TraceDiff) -> String {
    let change = signed(diff.wall_ms.change());
    let size = format::duration(change.abs());
    let words = match change {
        c if Tone::of(diff.wall_ms) == Tone::Same && c.abs() < 1.0 => return "no change".into(),
        c if c < 0.0 => format!("{size} faster"),
        _ => format!("{size} slower"),
    };
    match terminal::doubt(diff.confidence) {
        Some(doubt) => format!("{words}, {doubt}"),
        None => words,
    }
}

fn header(c: &mut Canvas, diff: &TraceDiff) -> f64 {
    let y = if diff.same_command {
        parts::command(c, &public_command(&diff.after.command, ""), 50.0, 0.0)
    } else {
        let font = mono(15.0).bold();
        for (y, word, side) in [(48.0, "before", &diff.before), (74.0, "after", &diff.after)] {
            c.text((LEFT, y), sans(13.0), Anchor::Start, word, color::MUTED);
            let (x, room) = (LEFT + 52.0, WIDTH - 2.0 * PAD - 52.0);
            let command = font.fit(&public_command(&side.command, ""), room);
            c.spans((x, y), room, font, Anchor::Start, &[span(command, color::TEXT)]);
        }
        74.0
    };

    let y = y + 58.0;
    let hero = sans(40.0).bold();
    let time = |ms: f64| hero.fit(&format::duration(finite(ms)), 260.0);
    let spans = [
        span(time(diff.wall_ms.before), color::MUTED),
        span("→", color::MUTED).gap(14.0),
        span(time(diff.wall_ms.after), color::TEXT).gap(14.0),
    ];
    c.spans((LEFT, y), 620.0, hero, Anchor::Start, &spans);
    let caption = match (diff.before.runs, diff.after.runs) {
        (0 | 1, 0 | 1) => "wall time, one run each".to_string(),
        (b, a) if b == a => format!("median wall time of {a} runs each"),
        (b, a) => format!("wall time, {} before and {} after", runs(b), runs(a)),
    };
    c.text((LEFT, y + 24.0), sans(13.0), Anchor::Start, &caption, color::MUTED);

    let tone = time_tone(diff, diff.wall_ms);
    let percent = percent(diff.wall_ms).unwrap_or_else(|| "n/a".into());
    c.text((RIGHT, y), hero, Anchor::End, &percent, tone.color());
    c.text((RIGHT, y + 24.0), sans(14.0).bold(), Anchor::End, &verdict(diff), tone.color());

    match terminal::diff_warnings(diff) {
        none if none.is_empty() => y + 46.0,
        some => warnings(c, &some, y + 32.0) + 20.0,
    }
}

/// Reasons why the comparison may not mean what it seems to mean. Returns the baseline of
/// the last line.
fn warnings(c: &mut Canvas, warnings: &[String], mut y: f64) -> f64 {
    let (font, x) = (sans(13.0), LEFT + 16.0);
    for warning in warnings {
        y += 5.0;
        c.circle((LEFT + 4.0, y + 13.5), 4.0, &format!("fill=\"{}\"", color::WAIT));
        for line in font.wrap(&format!("Warning: {warning}"), RIGHT - x, 2) {
            y += 18.0;
            c.spans((x, y), RIGHT - x, font, Anchor::Start, &[span(line, color::TEXT)]);
        }
    }
    y
}

fn runs(n: usize) -> String {
    match n {
        0 | 1 => "one run".to_string(),
        n => format!("median of {n}"),
    }
}

fn percent(d: Delta) -> Option<String> {
    let p = d.percent().filter(|p| p.is_finite())?;
    // Beyond this only the order of magnitude matters, and the digits need too much room.
    Some(if p > 9_999.0 {
        ">+9999%".to_string()
    } else {
        parts::signed_number(&format::percent_change(p))
    })
}

fn tiles(c: &mut Canvas, diff: &TraceDiff, y: f64) -> f64 {
    let tile = |label: &str, d: Delta, tone: Tone, show: &dyn Fn(f64) -> String| {
        let change = match percent(d) {
            _ if d.before == d.after => Some(("unchanged".to_string(), color::MUTED)),
            // `None` if there is nothing to relate the change to.
            p => p.map(|p| (p, tone.color())),
        };
        let note = Note { text: format!("was {}", show(d.before)), change };
        Tile { label: label.to_string(), value: show(d.after), note }
    };
    let time = |ms: f64| format::duration(finite(ms));
    let bytes = |n: f64| format::bytes(n as u64);
    let count = |n: f64| (n as u64).to_string();
    let processes = Delta::new(diff.processes.before as f64, diff.processes.after as f64);
    parts::tiles(
        c,
        y,
        &[
            tile("CPU time", diff.cpu_ms, time_tone(diff, diff.cpu_ms), &time),
            tile("Peak memory", diff.peak_rss_bytes, Tone::of(diff.peak_rss_bytes), &bytes),
            tile("I/O", diff.io_bytes, Tone::of(diff.io_bytes), &bytes),
            // Neither more nor fewer processes are better as such.
            tile("Processes", processes, Tone::Same, &count),
        ],
    )
}

fn chart(c: &mut Canvas, diff: &TraceDiff, opts: &ReportOptions, y: f64) -> f64 {
    let limit = if opts.max_lanes == 0 { usize::MAX } else { opts.max_lanes.min(MAX_GROUPS) };
    let changed = terminal::changed_groups(diff, 0);
    let shown = &changed[..changed.len().min(limit)];

    let y = y + 38.0;
    c.text((LEFT, y), sans(15.0).bold(), Anchor::Start, "Where the time changed", color::TEXT);
    columns(c, y);
    let tones: Vec<Tone> =
        shown.iter().map(|g| g.busy_ms).chain([diff.wall_ms]).map(|d| time_tone(diff, d)).collect();
    let present: Vec<(&str, &str)> =
        [(Tone::Better, "faster"), (Tone::Worse, "slower"), (Tone::Same, "no clear change")]
            .into_iter()
            .filter(|(tone, _)| tones.contains(tone))
            .map(|(tone, word)| (tone.bar(), word))
            .collect();
    // All but the first colour belong to the bar "after", which is said once.
    let mut keys = vec![(color::IDLE, "before".to_string())];
    for (i, (fill, word)) in present.into_iter().enumerate() {
        keys.push((fill, if i == 0 { format!("after, {word}") } else { word.to_string() }));
    }
    parts::legend(c, (BARS_LEFT, y), &keys);

    let longest = shown
        .iter()
        .map(|g| g.busy_ms)
        .chain([diff.wall_ms])
        .flat_map(|d| [finite(d.before), finite(d.after)])
        .fold(1e-3, f64::max);
    let mut y = y + 14.0;
    c.text((LEFT, y + 21.0), sans(13.0).bold(), Anchor::Start, "Wall time", color::TEXT);
    let d = diff.wall_ms;
    pair(c, y, &Values::new(Some(d.before), Some(d.after), time_tone(diff, d)), longest);
    y += 34.0;
    c.horizontal_rule(y);
    y += 2.0;
    for g in shown {
        let at = (LEFT, y + 21.0);
        c.spans(at, LABEL_WIDTH, mono(13.0), Anchor::Start, &group_label(g));
        let d = g.busy_ms;
        let before = (g.count.before > 0).then_some(d.before);
        let after = (g.count.after > 0).then_some(d.after);
        pair(c, y, &Values::new(before, after, time_tone(diff, d)), longest);
        y += 32.0;
    }
    let note = match changed.len() - shown.len() {
        _ if shown.is_empty() => "No process group changed noticeably.".to_string(),
        0 => "Group rows: time during which at least one process of the group ran.".to_string(),
        n => format!(
            "Group rows: time during which at least one process of the group ran. {n} more changed."
        ),
    };
    c.text((LEFT, y + 18.0), sans(12.5), Anchor::Start, &note, color::MUTED);
    y + 24.0
}

/// Headings of the number columns.
fn columns(c: &mut Canvas, y: f64) {
    for (x, word) in [(BEFORE, "before"), (AFTER, "after"), (CHANGE, "change")] {
        c.text((x, y), sans(12.5), Anchor::End, word, color::MUTED);
    }
}

fn group_label(g: &GroupDiff) -> Vec<Span> {
    let font = mono(13.0);
    let count = match (g.count.before, g.count.after) {
        // "gone" and "new" in the last column already say that one side has none.
        (b, a) if b == a || b == 0 || a == 0 => match b.max(a) {
            0 | 1 => String::new(),
            n => format!("×{n}"),
        },
        (b, a) => format!("×{b} → ×{a}"),
    };
    let reserved = if count.is_empty() { 0.0 } else { font.width(&count) + 8.0 };
    let name = font.fit(&hide_paths(&g.name, ""), LABEL_WIDTH - reserved);
    vec![span(name, color::TEXT), span(count, color::MUTED).gap(8.0)]
}

/// A row of numbers. `None` on a side where there is nothing to measure.
struct Values {
    before: Option<f64>,
    after: Option<f64>,
    change: String,
    tone: Tone,
}

impl Values {
    fn new(before: Option<f64>, after: Option<f64>, tone: Tone) -> Self {
        let change = signed(after.unwrap_or(0.0) - before.unwrap_or(0.0));
        let change = parts::signed_number(&format::duration_change(change));
        let word = match (before, after) {
            (Some(_), None) => " gone",
            (None, Some(_)) => " new",
            _ => "",
        };
        Self { before, after, change: change + word, tone }
    }
}

/// Two bars and their values.
fn pair(c: &mut Canvas, y: f64, v: &Values, longest: f64) {
    const BAR: f64 = 8.0;
    const GAP: f64 = 2.0;
    let bars: Vec<(f64, &str)> = [(v.before, color::IDLE), (v.after, v.tone.bar())]
        .into_iter()
        .filter_map(|(value, fill)| Some((finite(value?), fill)))
        .collect();
    let height = bars.len() as f64 * (BAR + GAP) - GAP;
    let mut top = y + 16.0 - height / 2.0;
    for (value, fill) in bars {
        let width = (value / longest * (BARS_RIGHT - BARS_LEFT)).max(1.5);
        let fill = format!("fill=\"{fill}\"");
        c.rect((BARS_LEFT, top), (width, BAR), (width / 2.0).min(2.0), &fill);
        top += BAR + GAP;
    }
    values(c, y + 21.0, v);
}

fn values(c: &mut Canvas, y: f64, v: &Values) {
    let font: Font = mono(13.0);
    for (x, value, fill) in [(BEFORE, v.before, color::MUTED), (AFTER, v.after, color::TEXT)] {
        let (text, fill) = match value {
            Some(ms) => (font.fit(&format::duration(finite(ms)), 78.0), fill),
            None => ("–".to_string(), color::MUTED),
        };
        c.text((x, y), font, Anchor::End, &text, fill);
    }
    let text = font.fit(&v.change, CHANGE - AFTER - 8.0);
    c.text((CHANGE, y), font, Anchor::End, &text, v.tone.color());
    if v.tone != Tone::Same {
        c.arrow((RIGHT - 4.0, y - 4.5), v.tone == Tone::Worse, v.tone.color());
    }
}

fn waits(c: &mut Canvas, diff: &TraceDiff, opts: &ReportOptions, y: f64) -> f64 {
    const INSET: f64 = 50.0;
    let stalls = terminal::changed_stalls(diff, opts.max_stalls);
    if stalls.is_empty() {
        return y;
    }
    let y = y + 40.0;
    let heading = "Waits for output that changed";
    c.text((LEFT, y), sans(15.0).bold(), Anchor::Start, heading, color::TEXT);
    columns(c, y);
    let mut y = y + 14.0;
    for (i, s) in stalls.into_iter().enumerate() {
        if i > 0 {
            c.horizontal_rule(y);
        }
        let (font, room) = (mono(13.0), BARS_RIGHT - LEFT);
        let (line, fill) = parts::line_name(s.waiting_for.as_deref(), "the exit", "");
        let line = font.fit(&line, room - INSET);
        c.text((LEFT, y + 21.0), sans(12.5), Anchor::Start, "until", color::MUTED);
        let at = (LEFT + INSET, y + 21.0);
        c.spans(at, room - INSET, font, Anchor::Start, &[span(line, fill)]);
        let word = if s.culprit.is_some() { "during" } else { "no process identified" };
        c.text((LEFT, y + 40.0), sans(12.5), Anchor::Start, word, color::MUTED);
        if let Some(culprit) = &s.culprit {
            let name = font.fit(&hide_paths(culprit, ""), room - INSET);
            let at = (LEFT + INSET, y + 40.0);
            c.spans(at, room - INSET, font, Anchor::Start, &[span(name, color::MUTED)]);
        }
        let (before, after) = (s.duration_ms.before, s.duration_ms.after);
        let d = Delta::new(before.unwrap_or(0.0), after.unwrap_or(0.0));
        let mut row = Values::new(before, after, time_tone(diff, d));
        if s.incomplete {
            (row.change, row.tone) = (terminal::stall_word(s).into(), Tone::Same);
        }
        values(c, y + 21.0, &row);
        y += 52.0;
    }
    y - 4.0
}

fn footer(c: &mut Canvas, diff: &TraceDiff, y: f64) -> f64 {
    let y = y + 22.0;
    c.horizontal_rule(y);
    let room = WIDTH - 2.0 * PAD;
    let note = diff.confidence_note();
    let mut y = y + 8.0;
    if !note.trim().is_empty() {
        let font = sans(12.5);
        for line in font.wrap(&note, room, 2) {
            y += 18.0;
            c.spans((LEFT, y), room, font, Anchor::Start, &[span(line, color::MUTED)]);
        }
        y += 4.0;
    }
    let side = |s: &Side| format!("{} ({})", s.id, parts::date(&s.started_at_utc));
    let text = format!("run {}  →  {}", side(&diff.before), side(&diff.after));
    let (font, room) = (sans(12.0), room - 90.0);
    let text = font.fit(&text, room);
    c.spans((LEFT, y + 18.0), room, font, Anchor::Start, &[span(text, color::MUTED)]);
    parts::signature(c, y + 18.0);
    y + 40.0
}

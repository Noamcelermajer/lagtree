//! Reports for humans in a terminal.
//!
//! Everything is laid out as [`Row`]s of inked spans first. That keeps measuring apart
//! from escape codes, and lets the Markdown report reuse the same waterfall.

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::format::{bytes, clean_text, duration, duration_change, percent_change};
use super::ReportOptions;
use crate::analyze::{self, Lane, StallHint, Waterfall};
use crate::diff::{
    BeforeAfter, Confidence, Delta, GroupDiff, Side, StallDiff, TraceDiff, MIN_CHANGE_MS,
};
use crate::model::{StallEvent, Trace};
use crate::stream::truncate_display_width;

/// Wider cards only move the numbers away from the bars.
const MAX_WIDTH: usize = 140;
/// A narrower time axis says nothing.
const MIN_CHART_WIDTH: usize = 10;
/// The heat levels of the live gutter.
const AMBER_MS: f64 = 500.0;
const RED_MS: f64 = 2000.0;
/// CPU time is counted in ticks of up to 16 ms per process, which makes the average number
/// of busy cores meaningless for shorter times.
const MIN_FOR_CORES_MS: f64 = 250.0;
const LEFT_TO_RIGHT_MARK: char = '\u{200E}';

/// The post-mortem card. Ends with a line break.
pub fn report(trace: &Trace, opts: &ReportOptions) -> String {
    card(trace, &analyze::waterfall(trace, opts.collapse, opts.max_lanes), opts)
}

/// The comparison card. Ends with a line break.
pub fn diff_report(diff: &TraceDiff, opts: &ReportOptions) -> String {
    let style = Style::new(opts);
    let mut page = Page::new(style);
    page.rows(vec![style.rule("lagtree diff")]);
    page.rows(diff_header(diff, style));
    page.section(diff_wall(diff, style));
    page.section(diff_totals(diff));
    page.section(diff_groups(diff, opts.max_lanes, style));
    page.section(diff_stalls(diff, opts.max_stalls, style));
    page.finish()
}

fn card(trace: &Trace, waterfall: &Waterfall, opts: &ReportOptions) -> String {
    let style = Style::new(opts);
    let stalls = longest_stalls(trace, opts.max_stalls);
    let mut page = Page::new(style);
    page.rows(vec![style.rule("lagtree")]);
    page.rows(header(trace, style));
    page.rows(style.flow(totals(trace)));
    page.rows(runs(trace, style));
    let has_chart = worth_drawing(waterfall);
    if has_chart {
        let mut rows = chart(trace.wall_ms, trace.cpus, waterfall, &stalls, style);
        if let Some(hidden) = hidden_text(waterfall) {
            rows.extend(style.wrap(Ink::Dim, &format!("{hidden}, --top 0 shows all")));
        }
        page.section(rows);
    }
    let waits = stall_list(trace, &stalls, style);
    if has_chart || !stalls.is_empty() {
        page.section(waits);
    } else {
        page.rows(waits);
    }
    page.section(footer(trace, style));
    page.finish()
}

// Styling and layout primitives

/// Colours are limited to those that stay readable on light and dark backgrounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Ink {
    Plain,
    Bold,
    Dim,
    /// Red text that must not be missed.
    Alert,
    Red,
    Amber,
    Green,
    Cyan,
}

impl Ink {
    fn code(self) -> Option<&'static str> {
        match self {
            Ink::Plain => None,
            Ink::Bold => Some("\x1b[1m"),
            Ink::Dim => Some("\x1b[2m"),
            Ink::Alert => Some("\x1b[1;31m"),
            Ink::Red => Some("\x1b[31m"),
            Ink::Amber => Some("\x1b[33m"),
            Ink::Green => Some("\x1b[32m"),
            Ink::Cyan => Some("\x1b[36m"),
        }
    }

    fn for_wait(ms: f64) -> Self {
        if ms >= RED_MS {
            Ink::Alert
        } else if ms >= AMBER_MS {
            Ink::Amber
        } else {
            Ink::Plain
        }
    }
}

/// Available width and character set.
#[derive(Debug, Clone, Copy)]
pub(super) struct Style {
    color: bool,
    ascii: bool,
    width: usize,
}

impl Style {
    fn new(opts: &ReportOptions) -> Self {
        Self { color: opts.color, ascii: opts.ascii, width: opts.width.clamp(1, MAX_WIDTH) }
    }

    /// For reports that are not shown in a terminal.
    pub(super) fn plain(width: usize) -> Self {
        Self { color: false, ascii: false, width }
    }

    fn pick<T>(self, unicode: T, ascii: T) -> T {
        if self.ascii {
            ascii
        } else {
            unicode
        }
    }

    /// Text from the trace, made harmless and cut to `max` columns.
    fn data(self, text: &str, max: usize) -> String {
        let text = clean_text(text);
        self.cut(&if self.ascii { to_ascii(&text) } else { text }, max)
    }

    /// Cut text that is already harmless.
    fn cut(self, text: &str, max: usize) -> String {
        if self.ascii {
            if text.len() <= max {
                return text.to_string();
            }
            let dots = max.min(3);
            return text.chars().take(max - dots).chain("...".chars().take(dots)).collect();
        }
        let mut text = truncate_display_width(text, max);
        if text.chars().any(is_rtl) && !text.ends_with(LEFT_TO_RIGHT_MARK) {
            // Terminals with bidi support would otherwise pull the numbers that follow
            // to the left of the name.
            text.push(LEFT_TO_RIGHT_MARK);
        }
        text
    }

    fn rule(self, title: &str) -> Row {
        let line = self.pick("─", "-");
        let rest = self.width.saturating_sub(title.len() + 4);
        Row::new(Ink::Dim, format!("{} {title} {}", line.repeat(2), line.repeat(rest)))
    }

    /// Lay out short facts next to each other, continuing on the next line when full.
    fn flow(self, facts: Vec<Row>) -> Vec<Row> {
        let airy = self.flow_with(self.pick("  ·  ", "  -  "), facts.clone());
        let dense = self.flow_with(self.pick(" · ", " - "), facts);
        if dense.len() < airy.len() {
            dense
        } else {
            airy
        }
    }

    fn flow_with(self, separator: &str, facts: Vec<Row>) -> Vec<Row> {
        let mut rows: Vec<Row> = Vec::new();
        for fact in facts {
            match rows.last_mut() {
                Some(row) if row.width() + separator.width() + fact.width() <= self.width => {
                    row.push(Ink::Dim, separator);
                    row.append(fact);
                }
                _ => rows.push(fact),
            }
        }
        rows
    }

    /// Break a sentence into rows.
    fn wrap(self, ink: Ink, text: &str) -> Vec<Row> {
        let mut lines = vec![String::new()];
        for word in text.split_whitespace() {
            let mut word = word.to_string();
            loop {
                let line = lines.last_mut().expect("never empty");
                let gap = usize::from(!line.is_empty());
                if line.width() + gap + word.width() <= self.width {
                    line.push_str(&" ".repeat(gap));
                    line.push_str(&word);
                    break;
                }
                if line.is_empty() {
                    let head = prefix_of_width(&word, self.width);
                    if head.is_empty() {
                        break;
                    }
                    word = word.split_off(head.len());
                    line.push_str(&head);
                }
                lines.push(String::new());
            }
        }
        lines.into_iter().filter(|l| !l.is_empty()).map(|l| Row::new(ink, l)).collect()
    }
}

/// The longest start of `text` that fits into `max` columns.
fn prefix_of_width(text: &str, max: usize) -> String {
    let mut width = 0;
    text.chars()
        .take_while(|c| {
            width += c.width().unwrap_or(0);
            width <= max
        })
        .collect()
}

fn is_rtl(c: char) -> bool {
    matches!(c,
        '\u{0590}'..='\u{08FF}' | '\u{FB1D}'..='\u{FDFF}' | '\u{FE70}'..='\u{FEFE}'
        | '\u{10800}'..='\u{10FFF}' | '\u{1E800}'..='\u{1EFFF}')
}

/// Spell common symbols with 7-bit characters and replace everything else by `?`.
fn to_ascii(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            _ if c.is_ascii() => out.push(c),
            '×' => out.push('x'),
            '·' | '•' | '‐'..='―' | '─' | '━' => out.push('-'),
            '│' | '┃' => out.push('|'),
            '‘' | '’' => out.push('\''),
            '“' | '”' => out.push('"'),
            '…' => out.push_str("..."),
            '→' => out.push_str("->"),
            'µ' | 'μ' => out.push('u'),
            _ if c.width() == Some(0) => {}
            _ => out.push('?'),
        }
    }
    out
}

/// One line of a report.
#[derive(Debug, Clone, Default)]
pub(super) struct Row {
    spans: Vec<(Ink, String)>,
}

impl Row {
    fn new(ink: Ink, text: impl Into<String>) -> Self {
        Self { spans: vec![(ink, text.into())] }
    }

    fn with(mut self, ink: Ink, text: impl Into<String>) -> Self {
        self.push(ink, text);
        self
    }

    fn push(&mut self, ink: Ink, text: impl Into<String>) {
        self.spans.push((ink, text.into()));
    }

    fn append(&mut self, other: Row) {
        self.spans.extend(other.spans);
    }

    fn width(&self) -> usize {
        self.spans.iter().map(|(_, text)| text.width()).sum()
    }

    /// Fill up with spaces to `column`.
    fn pad_to(&mut self, column: usize) {
        let missing = column.saturating_sub(self.width());
        self.push(Ink::Plain, " ".repeat(missing));
    }

    /// Append `text` so that it ends at `column`.
    fn push_right(&mut self, ink: Ink, text: &str, column: usize) {
        self.pad_to(column.saturating_sub(text.width()));
        self.push(ink, text);
    }

    pub(super) fn render(&self, style: Style) -> String {
        let mut spans: Vec<(Ink, String)> = Vec::new();
        let mut room = style.width;
        for (ink, text) in &self.spans {
            let text = prefix_of_width(text, room);
            room -= text.width().min(room);
            match spans.last_mut() {
                Some((last, joined)) if last == ink => joined.push_str(&text),
                _ => spans.push((*ink, text)),
            }
        }
        while let Some((_, text)) = spans.last_mut() {
            text.truncate(text.trim_end().len());
            if !text.is_empty() {
                break;
            }
            spans.pop();
        }
        spans
            .into_iter()
            .map(|(ink, text)| match ink.code() {
                Some(code) if style.color && !text.trim().is_empty() => {
                    format!("{code}{text}\x1b[0m")
                }
                _ => text,
            })
            .collect()
    }
}

struct Page {
    style: Style,
    out: String,
}

impl Page {
    fn new(style: Style) -> Self {
        Self { style, out: String::new() }
    }

    fn rows(&mut self, rows: Vec<Row>) {
        for row in rows {
            self.out.push_str(&row.render(self.style));
            self.out.push('\n');
        }
    }

    /// Rows with an empty line in front, or nothing at all.
    fn section(&mut self, rows: Vec<Row>) {
        if !rows.is_empty() {
            self.out.push('\n');
            self.rows(rows);
        }
    }

    fn finish(self) -> String {
        self.out
    }
}

// Header and footer

fn header(trace: &Trace, style: Style) -> Vec<Row> {
    let status = status(trace);
    let command = command_text(&trace.command_line(), usize::MAX, style);
    let status_at = style.width.saturating_sub(status.width());
    if command.width() + 2 <= status_at {
        let mut row = Row::new(Ink::Bold, command);
        row.pad_to(status_at);
        row.append(status);
        return vec![row];
    }
    vec![Row::new(Ink::Bold, style.cut(&command, style.width)), status]
}

fn command_text(command: &str, max: usize, style: Style) -> String {
    let text = style.data(command, max);
    if text.is_empty() {
        return style.cut("(empty command)", max);
    }
    text
}

fn status(trace: &Trace) -> Row {
    let wall = duration(trace.wall_ms);
    if trace.interrupted {
        Row::new(Ink::Alert, "interrupted").with(Ink::Plain, format!(" after {wall}"))
    } else if trace.exit_code != 0 {
        Row::new(Ink::Alert, format!("failed with {}", exit_text(trace.exit_code)))
            .with(Ink::Plain, format!(" after {wall}"))
    } else {
        Row::new(Ink::Green, "exit 0")
            .with(Ink::Plain, " in ")
            .with(Ink::Bold, duration(trace.wall_ms))
    }
}

pub(super) fn exit_text(code: i32) -> String {
    format!("exit {}", exit_code(code))
}

/// A command can take an interrupt well and exit with 0.
pub(super) fn outcome_text(code: i32, interrupted: bool) -> String {
    let code = exit_text(code);
    if interrupted {
        format!("interrupted, {code}")
    } else {
        code
    }
}

/// Windows reports crashes as NTSTATUS values, which are only known in hex.
pub(super) fn exit_code(code: i32) -> String {
    if code < -0xFFFF {
        format!("0x{:08X}", code as u32)
    } else {
        code.to_string()
    }
}

/// The facts of the totals line. Also used by the Markdown report.
pub(super) fn totals(trace: &Trace) -> Vec<Row> {
    let fact = |label: &str, value: String| {
        Row::new(Ink::Dim, format!("{label} ")).with(Ink::Plain, value)
    };
    let mut cpu = fact("CPU", duration(trace.total_cpu_ms));
    if let Some(busy) = average_cores(trace).filter(|_| trace.total_cpu_ms > 0.0) {
        cpu.push(Ink::Dim, format!(" (avg {busy} of {})", count(trace.cpus as usize, "core")));
    }
    let mut facts = vec![Row::new(Ink::Plain, count(trace.processes.len(), "process")), cpu];
    if trace.peak_rss_bytes > 0 {
        facts.push(
            fact("peak RSS", bytes(trace.peak_rss_bytes)).with(Ink::Dim, " (largest process)"),
        );
    }
    facts.push(fact(trace.capture_method.io_label(), io_text(trace)));
    facts
}

/// How many cores the command kept busy, `None` if it was too short to tell.
pub(super) fn average_cores(trace: &Trace) -> Option<String> {
    (trace.wall_ms >= MIN_FOR_CORES_MS).then(|| cores(trace.total_cpu_ms / trace.wall_ms))
}

pub(super) fn io_text(trace: &Trace) -> String {
    match trace.total_io_bytes {
        0 if trace.processes.iter().any(|p| !p.measured) => "unknown".into(),
        n => bytes(n),
    }
}

fn cores(n: f64) -> String {
    if !n.is_finite() {
        "?".into()
    } else if n < 0.095 {
        format!("{:.2}", n.max(0.0))
    } else {
        format!("{n:.1}")
    }
}

/// `1 process`, `20 processes`, `1 line`, `3 lines`.
pub(super) fn count(n: usize, noun: &str) -> String {
    let ending = match (n, noun.ends_with('s')) {
        (1, _) => "",
        (_, true) => "es",
        (_, false) => "s",
    };
    format!("{n} {noun}{ending}")
}

/// Statistics of repeated runs, empty for a single run.
pub(super) fn runs_text(trace: &Trace) -> Option<String> {
    let m = trace.multi_run.as_ref()?;
    let warmup = match m.warmup {
        0 => String::new(),
        n => format!(" after {}", count(n, "warmup run")),
    };
    Some(format!(
        "{}{warmup}: median {}, {} to {}. Shown is the run closest to the median.",
        count(m.runs, "run"),
        duration(m.median_ms),
        duration(m.min_ms),
        duration(m.max_ms),
    ))
}

fn runs(trace: &Trace, style: Style) -> Vec<Row> {
    runs_text(trace).map_or(Vec::new(), |text| style.wrap(Ink::Plain, &text))
}

fn footer(trace: &Trace, style: Style) -> Vec<Row> {
    let mut rows = Vec::new();
    for warning in &trace.warnings {
        let text = style.data(&format!("warning: {warning}"), usize::MAX);
        rows.extend(style.wrap(Ink::Amber, &text));
    }
    for note in capture_notes(trace) {
        rows.extend(style.wrap(Ink::Dim, &note));
    }
    rows.extend(style.flow(vec![
        Row::new(Ink::Dim, format!("captured by {}", trace.capture_method.label())),
        Row::new(Ink::Dim, format!("run {}", style.data(&trace.id, 40))),
    ]));
    rows
}

/// What the numbers do not include.
pub(super) fn capture_notes(trace: &Trace) -> Vec<String> {
    let mut notes = Vec::new();
    if trace.dropped_lines > 0 {
        notes.push(format!(
            "{} of output not recorded, the limit was reached",
            count(trace.dropped_lines as usize, "line")
        ));
    }
    if !trace.capture_method.is_exact() {
        notes.push(
            "processes are found by polling, very short-lived ones can be missed".to_string(),
        );
    }
    notes
}

// Waterfall

/// A single process that fills the whole chart tells nothing the header does not.
pub(super) fn worth_drawing(waterfall: &Waterfall) -> bool {
    waterfall.hidden_lanes > 0
        || waterfall.lanes.len() > 1
        || waterfall.lanes.iter().any(|l| l.count > 1)
}

/// Text of the numeric columns of one lane, in the order wall, CPU, peak RSS, I/O.
type Cells = [String; 4];
const CELL_TITLES: [&str; 4] = ["wall", "CPU", "peak RSS", "I/O"];
/// Card width from which on a numeric column is shown.
const CELL_MIN_WIDTH: [usize; 4] = [0, 80, 96, 120];

const CHART_TITLE: &str = "waterfall";
/// Card width from which on the name column always has room for the legend.
const LEGEND_MIN_WIDTH: usize = 80;

/// What the shades of the bars mean, to follow the title.
fn legend(style: Style) -> String {
    format!(" {} CPU", shades(style).iter().collect::<String>())
}

/// Widest allowed name column.
fn name_limit(style: Style) -> usize {
    (style.width * 3 / 10).clamp(9, 40)
}

struct Columns {
    name: usize,
    /// Width of each numeric column, 0 if it is hidden.
    cells: [usize; 4],
    chart: usize,
}

impl Columns {
    fn new(names: &[usize], rows: &[Cells], style: Style) -> Self {
        let legend = if style.width < LEGEND_MIN_WIDTH { 0 } else { legend(style).width() };
        let least = CHART_TITLE.len() + legend;
        let name = names.iter().copied().max().unwrap_or(0).clamp(least, name_limit(style));
        let cells = std::array::from_fn(|i| {
            if style.width < CELL_MIN_WIDTH[i] {
                return 0;
            }
            rows.iter().map(|r| r[i].width()).chain([CELL_TITLES[i].len()]).max().unwrap_or(0)
        });
        let used = name + cells.iter().filter(|w| **w > 0).map(|w| w + 2).sum::<usize>() + 2;
        let chart = Some(style.width.saturating_sub(used)).filter(|w| *w >= MIN_CHART_WIDTH);
        Self { name, cells, chart: chart.unwrap_or(0) }
    }

    fn push_cells(&self, row: &mut Row, cells: &Cells, ink: Ink) {
        let mut column = self.name;
        row.pad_to(column);
        for (text, width) in cells.iter().zip(self.cells).filter(|(_, w)| *w > 0) {
            column += 2 + width;
            row.push_right(ink, text, column);
        }
        row.pad_to(column + 2);
    }
}

/// The waterfall with a time axis, and a last row that marks the longest waits.
pub(super) fn chart(
    wall_ms: f64,
    cpus: u32,
    waterfall: &Waterfall,
    stalls: &[&StallEvent],
    style: Style,
) -> Vec<Row> {
    let lanes = &waterfall.lanes;
    let any_running = lanes.iter().any(|l| l.still_running);
    let any_unknown = lanes.iter().any(|l| !l.measured);
    let cells: Vec<Cells> = lanes.iter().map(|l| lane_cells(l, any_running, style)).collect();
    let prefixes = tree_prefixes(lanes, style);
    let detailed = style.width >= 60;
    let label = |i: usize, room: usize| {
        let lane = &lanes[i];
        let detail = lane.detail.as_deref().filter(|_| detailed);
        let room = room.saturating_sub(prefixes[i].width());
        let (name, rest) = label_parts(&lane.name, detail, lane.count, room, style);
        Row::new(Ink::Dim, prefixes[i].clone()).with(Ink::Plain, name).with(Ink::Dim, rest)
    };
    let names: Vec<usize> = (0..lanes.len()).map(|i| label(i, usize::MAX).width()).collect();
    let columns = Columns::new(&names, &cells, style);
    let drawable = columns.chart > 0 && wall_ms.is_finite() && wall_ms > 0.0;

    let mut head = Row::new(Ink::Bold, CHART_TITLE);
    let legend = legend(style);
    if drawable && CHART_TITLE.len() + legend.width() <= columns.name {
        head.push(Ink::Dim, legend);
    }
    columns.push_cells(&mut head, &CELL_TITLES.map(String::from), Ink::Dim);
    if drawable {
        head.push(Ink::Dim, axis(wall_ms, columns.chart));
    }
    let mut rows = vec![head];
    for (i, lane) in lanes.iter().enumerate() {
        let mut row = label(i, columns.name);
        columns.push_cells(&mut row, &cells[i], Ink::Plain);
        if drawable {
            let bar = lane_bar(lane, wall_ms, cpus, columns.chart, style);
            row.push(lane_ink(lanes, i, wall_ms), bar);
        }
        rows.push(row);
    }
    if drawable && !stalls.is_empty() {
        let mut row = Row::new(Ink::Dim, "waits");
        columns.push_cells(&mut row, &Cells::default(), Ink::Dim);
        row.append(wait_marks(stalls, wall_ms, columns.chart, style));
        rows.push(row);
    }
    if any_running {
        rows.extend(style.wrap(Ink::Dim, "+ still running when the command ended"));
    }
    if any_unknown {
        let text = "unknown CPU time, memory and I/O: process of another user";
        rows.extend(style.wrap(Ink::Dim, &format!("{} {text}", unknown(style))));
    }
    rows
}

/// Instead of a number that could not be measured.
fn unknown(style: Style) -> &'static str {
    style.pick("–", "-")
}

fn lane_cells(lane: &Lane, any_running: bool, style: Style) -> Cells {
    let mark = match (lane.still_running, any_running) {
        (true, _) => "+",
        (false, true) => " ",
        (false, false) => "",
    };
    let measured = |text: String| if lane.measured { text } else { unknown(style).into() };
    [
        format!("{}{mark}", duration(lane.busy_ms)),
        measured(duration(lane.cpu_ms)),
        // Every process uses memory, so zero means that it could not be measured.
        match lane.peak_rss_bytes {
            0 => unknown(style).into(),
            n => measured(bytes(n)),
        },
        measured(bytes(lane.io_bytes)),
    ]
}

/// How many lanes the limit cut off, if any.
pub(super) fn hidden_text(waterfall: &Waterfall) -> Option<String> {
    (waterfall.hidden_lanes > 0).then(|| {
        format!(
            "{} ({}) not shown",
            count(waterfall.hidden_lanes, "more lane"),
            count(waterfall.hidden_processes, "process"),
        )
    })
}

/// Tree lines in front of every lane. Lanes are in depth-first order, so a lane has a
/// later sibling if its depth shows up again before a smaller one.
fn tree_prefixes(lanes: &[Lane], style: Style) -> Vec<String> {
    let (tee, elbow, pipe) = style.pick(("├ ", "└ ", "│ "), ("|-", "`-", "| "));
    // Half of the column is left for names, deeper trees lose their outer levels.
    let most = name_limit(style) / 4;
    // continues[d]: a lane of depth d follows below within the same parent.
    let mut continues: Vec<bool> = Vec::new();
    let mut prefixes: Vec<String> = lanes
        .iter()
        .rev()
        .map(|lane| {
            continues.truncate(lane.depth + 1);
            continues.resize(lane.depth + 1, false);
            let mut levels: Vec<&str> =
                (1..lane.depth).map(|d| if continues[d] { pipe } else { "  " }).collect();
            if lane.depth > 0 {
                levels.push(if continues[lane.depth] { tee } else { elbow });
            }
            continues[lane.depth] = true;
            if levels.len() > most {
                levels.drain(..levels.len() - most);
                levels[0] = style.pick("… ", "..");
            }
            levels.concat()
        })
        .collect();
    prefixes.reverse();
    prefixes
}

/// `rustc` and ` ×17 · app, …`, together at most `room` columns. The count survives
/// longest because it changes the meaning of the row.
fn label_parts(
    name: &str,
    detail: Option<&str>,
    count: usize,
    room: usize,
    style: Style,
) -> (String, String) {
    let times =
        if count > 1 { format!(" {}{count}", style.pick('×', 'x')) } else { String::new() };
    let name = style.data(name, room.saturating_sub(times.width()));
    let mut rest = times;
    let room = room.saturating_sub(name.width() + rest.width());
    if let Some(detail) = detail {
        let separator = style.pick(" · ", " - ");
        // Folded lanes name their longest member only.
        let others = if count > 1 { style.pick(", …", ", ...") } else { "" };
        let detail = style.data(detail, usize::MAX);
        let full = separator.width() + detail.width() + others.width();
        if !detail.is_empty() && full <= room {
            rest.push_str(&format!("{separator}{detail}{others}"));
        } else if !detail.is_empty() && room >= separator.width() + 4 {
            rest.push_str(separator);
            rest.push_str(&style.cut(&detail, room - separator.width()));
        }
    }
    (name, rest)
}

/// The CPU time of a lane as a share of the time its processes ran. More than 1 if they
/// kept several cores busy.
fn cpu_share(lane: &Lane) -> f64 {
    let lifetime: f64 = lane.intervals.iter().map(|(start, end)| end - start).sum();
    if lifetime > 0.0 {
        lane.cpu_ms / lifetime
    } else {
        0.0
    }
}

/// Long-running lanes stand out, unless they spent their time waiting. That is what idle
/// processes did, and also the root and wrappers such as shells, which live as long as a
/// child does, as long as they did little work themselves.
fn lane_ink(lanes: &[Lane], index: usize, wall_ms: f64) -> Ink {
    let lane = &lanes[index];
    let is_wrapper = lanes[index + 1..]
        .iter()
        .take_while(|l| l.depth > lane.depth)
        .any(|l| l.depth == lane.depth + 1 && l.busy_ms >= lane.busy_ms * 0.9);
    let work = cpu_share(lane);
    match lane.busy_ms / wall_ms {
        _ if work < 0.1 || (work < 0.5 && (lane.depth == 0 || is_wrapper)) => Ink::Plain,
        share if share >= 0.5 => Ink::Red,
        share if share >= 0.2 => Ink::Amber,
        _ => Ink::Cyan,
    }
}

/// From next to no CPU use to at least three quarters of what was possible.
fn shades(style: Style) -> [char; 4] {
    style.pick(['░', '▒', '▓', '█'], ['.', ':', '+', '#'])
}

fn shade(load: f32, style: Style) -> char {
    let [idle, low, high, full] = shades(style);
    match load {
        l if l >= 0.75 => full,
        l if l >= 0.4 => high,
        l if l >= 0.1 => low,
        _ => idle,
    }
}

/// A bar over the time in which processes of the lane ran, shaded by their CPU use.
fn lane_bar(lane: &Lane, wall_ms: f64, cpus: u32, width: usize, style: Style) -> String {
    /// Slices per cell. Bars end at the nearest cell, and the slices at their ends, which
    /// are covered only partly, must not change the shade.
    const SLICES: usize = 32;
    let load = analyze::load(lane, wall_ms, cpus, width * SLICES);
    let mut cells = vec![' '; width];
    let mut end = 0;
    for run in load.chunk_by(|a, b| a.is_some() == b.is_some()) {
        let start = end;
        end += run.len();
        if run[0].is_none() {
            continue;
        }
        let first = (start + SLICES / 2) / SLICES;
        let last = (end + SLICES / 2) / SLICES;
        // Whatever ran is visible, no matter how short it was.
        let covered = if first < last { first..last } else { start / SLICES..start / SLICES + 1 };
        for cell in covered {
            if !lane.measured {
                cells[cell] = style.pick('─', '-');
                continue;
            }
            let busy: Vec<f32> =
                load[cell * SLICES..][..SLICES].iter().flatten().copied().collect();
            cells[cell] = shade(busy.iter().sum::<f32>() / busy.len() as f32, style);
        }
    }
    cells.into_iter().collect()
}

/// A bar from the left edge that ends within an eighth of a cell.
fn solid_bar(length: f64, width: usize, style: Style) -> String {
    const PARTS: [char; 9] = [' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉', '█'];
    // `max` and `min` also turn NaN into a number, `clamp` does not.
    let length = length.max(0.0).min(width as f64);
    let mut bar: String = (0..width)
        .map(|i| {
            let fill = (length - i as f64).clamp(0.0, 1.0);
            style.pick(PARTS[(fill * 8.0).round() as usize], if fill >= 0.5 { '#' } else { ' ' })
        })
        .collect();
    if bar.trim().is_empty() && width > 0 {
        bar.replace_range(..1, style.pick("▏", "#"));
    }
    bar
}

/// Labels at round times. Each one starts at the column of its time.
fn axis(wall_ms: f64, width: usize) -> String {
    let step = tick_step(wall_ms, width);
    let mut line = String::new();
    for i in 0..=(wall_ms / step * (1.0 + 1e-9)) as usize {
        let ms = i as f64 * step;
        let label = tick_label(ms);
        let mut column = (ms / wall_ms * width as f64) as usize;
        if column + label.len() > width {
            // Only the end of the axis itself may be labelled from the left.
            if column < width {
                break;
            }
            column = width - label.len();
        }
        if !line.is_empty() && column < line.len() + 2 {
            break;
        }
        line.push_str(&" ".repeat(column - line.len()));
        line.push_str(&label);
    }
    line
}

/// The smallest round step that leaves room between the labels.
fn tick_step(wall_ms: f64, width: usize) -> f64 {
    /// 1 ms to 24 h.
    const STEPS: [u32; 28] = [
        1, 2, 5, 10, 20, 50, 100, 200, 500, 1_000, 2_000, 3_000, 5_000, 10_000, 15_000, 30_000,
        60_000, 120_000, 300_000, 600_000, 900_000, 1_800_000, 3_600_000, 7_200_000, 10_800_000,
        21_600_000, 43_200_000, 86_400_000,
    ];
    let least = wall_ms * 9.0 / width as f64;
    let day = f64::from(STEPS[STEPS.len() - 1]);
    let round = STEPS.into_iter().map(f64::from).find(|s| *s >= least);
    round.unwrap_or_else(|| (least / day).ceil() * day)
}

/// `0s`, `200ms`, `1.5s`, `2m`, `1m30s`, `1h30m`.
fn tick_label(ms: f64) -> String {
    let ms = ms.round() as u64;
    if ms > 0 && ms < 1000 {
        return format!("{ms}ms");
    }
    if ms < 60_000 {
        return format!("{}s", ms as f64 / 1000.0);
    }
    let secs = ms / 1000;
    let parts = [(secs / 3600, 'h'), (secs / 60 % 60, 'm'), (secs % 60, 's')];
    parts.iter().filter(|(n, _)| *n > 0).map(|(n, unit)| format!("{n}{unit}")).collect()
}

/// Where the waits are on the time axis. The digit is the position in the list below.
fn wait_marks(stalls: &[&StallEvent], wall_ms: f64, width: usize, style: Style) -> Row {
    let line = style.pick('━', '=');
    let mut cells = vec![(Ink::Plain, ' '); width];
    let column = |ms: f64| (ms / wall_ms * width as f64).round().clamp(0.0, width as f64) as usize;
    // Longest last, so that it stays complete where rounding makes waits overlap.
    for (rank, stall) in stalls.iter().enumerate().rev() {
        let from = column(stall.start_ms).min(width - 1);
        let to = column(stall.end_ms).clamp(from + 1, width);
        cells[from..to].fill((Ink::for_wait(stall.duration_ms), line));
        if let Some(digit) = char::from_digit(rank as u32 + 1, 10) {
            cells[from].1 = digit;
        }
    }
    let mut row = Row::default();
    for (ink, c) in cells {
        row.push(ink, c);
    }
    row
}

// Waits for output

pub(super) fn longest_stalls(trace: &Trace, max: usize) -> Vec<&StallEvent> {
    let mut stalls: Vec<&StallEvent> = trace.stalls.iter().collect();
    stalls.sort_by(|a, b| b.duration_ms.total_cmp(&a.duration_ms));
    stalls.truncate(max);
    stalls
}

fn stall_list(trace: &Trace, stalls: &[&StallEvent], style: Style) -> Vec<Row> {
    if stalls.is_empty() {
        // Nothing to say if the user asked for no stalls.
        let none = trace.stalls.is_empty();
        return if none { style.wrap(Ink::Dim, no_stalls_text(trace)) } else { Vec::new() };
    }
    let times: Vec<String> = stalls.iter().map(|s| duration(s.duration_ms)).collect();
    let time_end = 3 + times.iter().map(|t| t.width()).max().unwrap_or(0);
    let indent = time_end + 2;
    let room = style.width.saturating_sub(indent);
    // On a narrow card the names matter more than the hint.
    let culprit_room = (room * 45 / 100).max(24).min(room);
    let culprits: Vec<String> = stalls.iter().map(|s| culprits(s, culprit_room, style)).collect();
    let hint_at = indent + 2 + culprits.iter().map(|c| c.width()).max().unwrap_or(0);

    let mut rows = vec![Row::new(Ink::Bold, "longest waits for output")];
    for (i, stall) in stalls.iter().enumerate() {
        let mut row = Row::new(Ink::Dim, format!("{:<2}", i + 1));
        row.push_right(Ink::for_wait(stall.duration_ms), &times[i], time_end);
        row.pad_to(indent);
        row.push(Ink::Plain, culprits[i].as_str());
        row.pad_to(hint_at);
        let fits = |hint: &String| hint_at + hint.width() <= style.width;
        row.push(Ink::Dim, hint_forms(stall).into_iter().find(fits).unwrap_or_default());
        rows.push(row);

        let mut row = Row::default();
        row.pad_to(indent);
        row.push(Ink::Dim, between(stall, room, style));
        rows.push(row);
    }
    rows
}

pub(super) fn no_stalls_text(trace: &Trace) -> &'static str {
    if trace.lines.is_empty() && trace.dropped_lines == 0 {
        "the command printed no lines"
    } else {
        "no waits for output above the threshold"
    }
}

/// `rustc · app, ld ×3, +2 more`
pub(super) fn culprits(stall: &StallEvent, room: usize, style: Style) -> String {
    /// Less of the first name says nothing.
    const LEAST_NAME: usize = 8;
    let active = &stall.active_processes;
    let groups = active.len() + stall.more_groups as usize;
    let more = |shown: usize| match groups - shown {
        0 => String::new(),
        n => format!(", +{n} more"),
    };
    let mut out = String::new();
    let mut shown = 0;
    for p in active {
        let separator = if shown == 0 { "" } else { ", " };
        // Leave room to say that some were left out.
        let taken = out.width() + separator.len() + more(shown + 1).len();
        let free = room.saturating_sub(taken);
        let most = if shown == 0 { free.max(LEAST_NAME.min(room)) } else { usize::MAX };
        // In a list, the longest member of a group would read like another entry.
        let detail = p.detail.as_deref().filter(|_| p.count == 1 || groups == 1);
        let (name, suffix) = label_parts(&p.name, detail, p.count, most, style);
        if shown > 0 && name.width() + suffix.width() > free {
            break;
        }
        out.push_str(&format!("{separator}{name}{suffix}"));
        shown += 1;
    }
    if out.is_empty() {
        return style.cut("no process captured", room);
    }
    let more = more(shown);
    if out.width() + more.len() <= room {
        out.push_str(&more);
    }
    out
}

/// What was going on during a wait, from the most to the least detailed form.
pub(super) fn hint_forms(stall: &StallEvent) -> Vec<String> {
    // Without a process there is no CPU time to judge by, and a short wait has too little.
    let measured = !stall.active_processes.is_empty() && stall.duration_ms >= MIN_FOR_CORES_MS;
    let busy = format!("{} cores busy", cores(stall.cpu_ms / stall.duration_ms));
    let text = |forms: &[&str]| forms.iter().map(|f| f.to_string()).collect();
    let mut forms = match analyze::stall_hint(stall) {
        _ if !measured => Vec::new(),
        StallHint::CpuBound => vec![format!("CPU-bound, {busy}"), "CPU-bound".into()],
        StallHint::Waiting => text(&[
            "almost no CPU used: network, disk, a lock or a sleep",
            "almost no CPU used",
            "waiting",
        ]),
        StallHint::Mixed => vec![busy],
        StallHint::Unknown => {
            text(&["CPU time unknown: process of another user", "CPU time unknown"])
        }
    };
    // A single one is no sign of a progress bar.
    if stall.redraws > 1 {
        let redraws = format!("{} in-place redraws", stall.redraws);
        let mut longer: Vec<String> = forms.iter().map(|f| format!("{f}, {redraws}")).collect();
        longer.append(&mut forms);
        longer.push(redraws);
        forms = longer;
    }
    forms
}

/// The lines around a wait.
fn between(stall: &StallEvent, room: usize, style: Style) -> String {
    const FRAME: usize = "between  and ".len();
    let previous = line_name(stall.previous_line.as_deref(), "the start", style);
    let next = line_name(stall.next_line.as_deref(), "the exit", style);
    let room = room.saturating_sub(FRAME);
    // A short text leaves its unused half to the other one.
    let half = room / 2;
    let previous_room = if next.width() < half { room - next.width() } else { half };
    let previous = cut_quoted(&previous, previous_room.max(half), style);
    let next = cut_quoted(&next, room.saturating_sub(previous.width()), style);
    format!("between {previous} and {next}")
}

/// A quoted line of output, or `end` for one of the two ends of the run.
fn line_name(line: Option<&str>, end: &str, style: Style) -> String {
    line.map_or(end.into(), |line| format!("\"{}\"", style.data(line, usize::MAX)))
}

/// Shorten the text between the quotes, so that the closing quote stays.
fn cut_quoted(text: &str, room: usize, style: Style) -> String {
    if text.width() <= room {
        return text.to_string();
    }
    match text.strip_prefix('"').and_then(|t| t.strip_suffix('"')) {
        Some(inner) if room > 2 => format!("\"{}\"", style.cut(inner, room - 2)),
        _ => style.cut(text, room),
    }
}

// Comparison

fn diff_header(diff: &TraceDiff, style: Style) -> Vec<Row> {
    let mut rows = Vec::new();
    if diff.same_command {
        rows.push(Row::new(Ink::Bold, command_text(&diff.after.command, style.width, style)));
    }
    for (title, side) in [("before", &diff.before), ("after ", &diff.after)] {
        let mut facts = vec![Row::new(Ink::Dim, format!("{title} {}", style.data(&side.id, 40)))];
        facts.push(exit_fact(side));
        if side.runs > 1 {
            facts.push(Row::new(Ink::Plain, format!("median of {}", count(side.runs, "run"))));
        }
        rows.extend(style.flow(facts));
        if !diff.same_command {
            let command = command_text(&side.command, style.width.saturating_sub(7), style);
            rows.push(Row::new(Ink::Plain, " ".repeat(7)).with(Ink::Bold, command));
        }
    }
    rows
}

fn exit_fact(side: &Side) -> Row {
    let ink = if side.exit_code == 0 && !side.interrupted { Ink::Plain } else { Ink::Alert };
    Row::new(ink, outcome_text(side.exit_code, side.interrupted))
}

fn diff_wall(diff: &TraceDiff, style: Style) -> Vec<Row> {
    let wall = Row::new(Ink::Dim, "wall time ").with(Ink::Plain, before_after(diff, style));
    let verdict =
        Row::new(change_ink(diff.wall_ms.change(), diff.confidence), wall_verdict(&diff.wall_ms));
    let mut rows = style.flow(vec![wall, verdict]);
    for warning in diff_warnings(diff) {
        let warning = style.data(&warning, usize::MAX);
        rows.extend(style.wrap(Ink::Amber, &format!("warning: {warning}")));
    }
    rows.extend(style.wrap(Ink::Dim, &style.data(&diff.confidence_note(), usize::MAX)));
    rows
}

fn before_after(diff: &TraceDiff, style: Style) -> String {
    let arrow = style.pick("→", "->");
    format!("{} {arrow} {}", duration(diff.wall_ms.before), duration(diff.wall_ms.after))
}

/// Reasons why the comparison may not mean what it seems to mean.
pub(super) fn diff_warnings(diff: &TraceDiff) -> Vec<String> {
    let mut warnings = Vec::new();
    if !diff.same_command {
        warnings.push("the two runs used different commands".to_string());
    }
    let (before, after) = (diff.before.exit_code, diff.after.exit_code);
    let interrupted = match (diff.before.interrupted, diff.after.interrupted) {
        (true, true) => Some("both runs were"),
        (true, false) => Some("the run before the change was"),
        (false, true) => Some("the run after the change was"),
        (false, false) => None,
    };
    // An interrupt usually changes the exit code as well.
    if let Some(runs) = interrupted {
        warnings.push(format!("{runs} interrupted and may not have done all of the work"));
    } else if before != after {
        warnings.push(format!(
            "the exit code changed from {} to {}, the runs may not have done the same work",
            exit_code(before),
            exit_code(after)
        ));
    } else if after != 0 {
        warnings.push(format!("both runs failed with {}", exit_text(after)));
    }
    warnings.extend(diff.unlike_conditions());
    warnings
}

/// `4.40s faster (-36.7%)`, or `no change` if the difference cannot be displayed.
pub(super) fn wall_verdict(wall: &Delta) -> String {
    let change = wall.change();
    let size = duration(change.abs());
    if size == "0ms" {
        return "no change".into();
    }
    let word = if change < 0.0 { "faster" } else { "slower" };
    match wall.percent() {
        // `+0.0%` says nothing.
        Some(p) if p.abs() >= 0.05 => format!("{size} {word} ({})", percent_change(p)),
        _ => format!("{size} {word}"),
    }
}

/// Why the difference between repeated runs proves nothing, if that is so. Single runs
/// prove even less, but there the whole report only shows a direction, and its note says
/// what to do.
pub(super) fn doubt(confidence: Confidence) -> Option<&'static str> {
    match confidence {
        Confidence::WithinNoise => Some("within noise"),
        Confidence::FewRuns => Some("may be chance"),
        Confidence::SingleRun | Confidence::Clear => None,
    }
}

/// Green and red claim a result, so changes that may be noise stay neutral.
fn change_ink(change_ms: f64, confidence: Confidence) -> Ink {
    match change_ms {
        _ if doubt(confidence).is_some() => Ink::Plain,
        c if c <= -0.5 => Ink::Green,
        c if c >= 0.5 => Ink::Red,
        _ => Ink::Plain,
    }
}

/// Title, before, after and change of the whole-tree numbers.
pub(super) fn total_rows(diff: &TraceDiff) -> Vec<[String; 4]> {
    let percent = |d: &Delta| d.percent().map_or(String::new(), percent_change);
    let size = |d: &Delta| [bytes(d.before.max(0.0) as u64), bytes(d.after.max(0.0) as u64)];
    let [rss_before, rss_after] = size(&diff.peak_rss_bytes);
    let [io_before, io_after] = size(&diff.io_bytes);
    let BeforeAfter { before, after } = diff.processes;
    vec![
        [
            "CPU time".into(),
            duration(diff.cpu_ms.before),
            duration(diff.cpu_ms.after),
            percent(&diff.cpu_ms),
        ],
        ["peak RSS".into(), rss_before, rss_after, percent(&diff.peak_rss_bytes)],
        ["I/O".into(), io_before, io_after, percent(&diff.io_bytes)],
        [
            "processes".into(),
            before.to_string(),
            after.to_string(),
            format!("{:+}", after as i64 - before as i64),
        ],
    ]
}

fn diff_totals(diff: &TraceDiff) -> Vec<Row> {
    let cells = total_rows(diff);
    let head = ["totals", "before", "after", "change"];
    let mut ends = [0; 4];
    let mut end = 0;
    for (i, slot) in ends.iter_mut().enumerate() {
        end += cells.iter().map(|c| c[i].width()).max().unwrap_or(0).max(head[i].len());
        *slot = end;
        end += 2;
    }
    let line = |cells: [&str; 4], first: Ink, others: Ink| {
        let mut row = Row::new(first, cells[0]);
        for (cell, end) in cells.iter().zip(ends).skip(1) {
            row.push_right(others, cell, end);
        }
        row
    };
    let mut rows = vec![line(head, Ink::Bold, Ink::Dim)];
    rows.extend(cells.iter().map(|c| line([&c[0], &c[1], &c[2], &c[3]], Ink::Dim, Ink::Plain)));
    rows
}

/// Changes worth showing are at least 1% of the run and more than a few milliseconds.
fn least_change_ms(diff: &TraceDiff) -> f64 {
    (diff.wall_ms.before.max(diff.wall_ms.after) / 100.0).max(MIN_CHANGE_MS)
}

/// Groups worth showing. `max == 0` means no limit. Wrappers that only waited for the
/// others would repeat what those say, so they are shown only if nothing else changed.
pub(super) fn changed_groups(diff: &TraceDiff, max: usize) -> Vec<&GroupDiff> {
    let max = if max == 0 { usize::MAX } else { max };
    let least = least_change_ms(diff);
    let changed = |waited: bool| {
        let groups = diff.groups.iter().filter(move |g| g.only_waited == waited);
        groups.filter(|g| g.busy_ms.change().abs() >= least).take(max).collect::<Vec<_>>()
    };
    let workers = changed(false);
    if workers.is_empty() {
        changed(true)
    } else {
        workers
    }
}

pub(super) fn changed_stalls(diff: &TraceDiff, max: usize) -> Vec<&StallDiff> {
    let least = least_change_ms(diff);
    diff.stalls.iter().filter(|s| s.change_ms().abs() >= least).take(max).collect()
}

pub(super) fn group_word(group: &GroupDiff) -> &'static str {
    match (group.count.before, group.count.after) {
        (0, _) => "new",
        (_, 0) => "gone",
        _ if group.busy_ms.change() < 0.0 => "faster",
        _ => "slower",
    }
}

pub(super) fn stall_word(stall: &StallDiff) -> &'static str {
    match (stall.duration_ms.before, stall.duration_ms.after) {
        _ if stall.incomplete => "unknown",
        (None, _) => "new",
        (_, None) => "gone",
        (Some(before), Some(after)) if after < before => "shorter",
        _ => "longer",
    }
}

/// `×17`, or `×17→16` if the number of processes changed.
pub(super) fn group_count(group: &GroupDiff, times: char, arrow: &str) -> String {
    match (group.count.before, group.count.after) {
        (before, after) if before == 0 || after == 0 || before == after => {
            match before.max(after) {
                1 => String::new(),
                n => format!(" {times}{n}"),
            }
        }
        (before, after) => format!(" {times}{before}{arrow}{after}"),
    }
}

/// One line of a comparison table.
struct Change {
    name: String,
    suffix: String,
    before: Option<f64>,
    after: Option<f64>,
    /// `None` if nobody knows, because a value was not recorded.
    change_ms: Option<f64>,
    word: &'static str,
}

fn diff_groups(diff: &TraceDiff, max: usize, style: Style) -> Vec<Row> {
    let groups = changed_groups(diff, max);
    if groups.is_empty() && !diff.groups.is_empty() {
        let least = duration(least_change_ms(diff));
        let text = format!("no process changed its running time by {least} or more");
        return style.wrap(Ink::Dim, &text);
    }
    let changes: Vec<Change> = groups
        .into_iter()
        .map(|g| Change {
            name: style.data(&g.name, usize::MAX),
            suffix: group_count(g, style.pick('×', 'x'), style.pick("→", "->")),
            before: (g.count.before > 0).then_some(g.busy_ms.before),
            after: (g.count.after > 0).then_some(g.busy_ms.after),
            change_ms: Some(g.busy_ms.change()),
            word: group_word(g),
        })
        .collect();
    change_table("running time", &changes, diff.confidence, style)
}

fn diff_stalls(diff: &TraceDiff, max: usize, style: Style) -> Vec<Row> {
    let changes: Vec<Change> = changed_stalls(diff, max)
        .into_iter()
        .map(|s| Change {
            name: line_name(s.waiting_for.as_deref(), "the exit", style),
            suffix: s.culprit.as_ref().map_or(String::new(), |c| {
                format!("{}{}", style.pick(" · ", " - "), style.data(c, 24))
            }),
            before: s.duration_ms.before,
            after: s.duration_ms.after,
            change_ms: (!s.incomplete).then(|| s.change_ms()),
            word: stall_word(s),
        })
        .collect();
    change_table("waits for output", &changes, diff.confidence, style)
}

/// Before and after values with bars on a common scale.
fn change_table(title: &str, changes: &[Change], confidence: Confidence, style: Style) -> Vec<Row> {
    if changes.is_empty() {
        return Vec::new();
    }
    const VALUE: usize = 7;
    const WORD: usize = 7;
    let bar = match style.width {
        0..=79 => 0,
        80..=99 => 8,
        _ => 12,
    };
    let numbers = 2 * (2 + bar + VALUE) + 2 + VALUE + 1 + WORD;
    let most = style.width.saturating_sub(numbers).clamp(title.len(), 48);
    let widest = changes.iter().map(|c| c.name.width() + c.suffix.width()).max().unwrap_or(0);
    let name_width = widest.clamp(title.len(), most);
    let scale = changes.iter().flat_map(|c| [c.before, c.after]).flatten().fold(0.0, f64::max);

    let side = |row: &mut Row, start: usize, ms: Option<f64>, ink: Ink| {
        row.pad_to(start + 2);
        if let Some(ms) = ms.filter(|_| bar > 0 && scale > 0.0) {
            row.push(ink, solid_bar(ms / scale * bar as f64, bar, style));
        }
        let text = ms.map_or_else(|| unknown(style).to_string(), duration);
        row.push_right(
            if ms.is_some() { Ink::Plain } else { Ink::Dim },
            &text,
            start + 2 + bar + VALUE,
        );
    };
    let after_at = name_width + 2 + bar + VALUE;
    let change_at = after_at + 2 + bar + VALUE;

    let mut head = Row::new(Ink::Bold, title);
    head.push_right(Ink::Dim, "before", after_at);
    head.push_right(Ink::Dim, "after", change_at);
    head.push_right(Ink::Dim, "change", change_at + 2 + VALUE);
    let mut rows = vec![head];
    for change in changes {
        let ink = change_ink(change.change_ms.unwrap_or(0.0), confidence);
        let name_room = name_width.saturating_sub(change.suffix.width());
        let mut row = Row::new(Ink::Plain, cut_quoted(&change.name, name_room, style));
        row.push(Ink::Dim, change.suffix.as_str());
        side(&mut row, name_width, change.before, Ink::Dim);
        side(&mut row, after_at, change.after, ink);
        let text = change.change_ms.map_or(String::new(), duration_change);
        row.push_right(ink, &text, change_at + 2 + VALUE);
        row.push(ink, format!(" {}", change.word));
        rows.push(row);
    }
    rows
}

/// Input for the tests of all text reports. Lanes are written out instead of computed, so
/// that these tests do not depend on how traces are analysed.
#[cfg(test)]
pub(super) mod fixtures {
    use super::*;
    use crate::diff::DIFF_SCHEMA_VERSION;
    use crate::model::{CaptureMethod, IoMode};
    use crate::testdata::build_trace;

    pub fn lane(name: &str, depth: usize, intervals: &[(f64, f64)]) -> Lane {
        let start_ms = intervals.iter().map(|i| i.0).fold(f64::INFINITY, f64::min);
        let end_ms = intervals.iter().map(|i| i.1).fold(0.0, f64::max);
        Lane {
            name: name.into(),
            detail: None,
            count: intervals.len(),
            depth,
            start_ms,
            end_ms,
            busy_ms: end_ms - start_ms,
            cpu_ms: (end_ms - start_ms) * 0.8,
            peak_rss_bytes: 42 << 20,
            io_bytes: 3 << 20,
            intervals: intervals.to_vec(),
            most_at_once: intervals.len(),
            cpu_pieces: crate::testdata::even_cpu(intervals, 0.8),
            measured: true,
            still_running: false,
        }
    }

    /// The lanes of [`build_trace`].
    pub fn build_waterfall() -> Waterfall {
        let crates: Vec<(f64, f64)> =
            (0..17).map(|i| f64::from(i) * 500.0).map(|at| (2_700.0 + at, 3_900.0 + at)).collect();
        let mut rustc = lane("rustc", 1, &crates);
        rustc.detail = Some("app".into());
        Waterfall {
            lanes: vec![
                lane("cargo", 0, &[(0.0, 12_000.0)]),
                lane("git fetch", 1, &[(120.0, 2_600.0)]),
                rustc,
                lane("ld", 2, &[(10_900.0, 11_850.0)]),
            ],
            hidden_lanes: 0,
            hidden_processes: 0,
        }
    }

    /// Text that tries to break a layout, a terminal or Markdown.
    pub const HOSTILE: [&str; 10] = [
        "",
        "日本語のファイル名がとても長い場合でも幅は守られる必要があります",
        "שלום עולם קובץ ארוך מאוד עם שם עברי",
        "👩\u{200d}🔧 ❤\u{fe0f} 🇮🇱 1\u{fe0f}\u{20e3} e\u{301}",
        "\x1b[2J\x1b[31mred\x1b]0;title\x07 \u{9b}31m\u{7f}\u{8}",
        "two\nlines\r\n\tand\u{2028}more\u{85}",
        "gpj.\u{202e}exe\u{2066}x\u{2069}\u{200f}",
        "a`b``c```d|e\\|f<script>@everyone</sub>**x**[l](u)",
        "```\n# title\n| a | b |",
        "averyveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryveryverylongword",
    ];

    /// A trace and its lanes with `text` wherever the command has control over it.
    pub fn hostile(text: &str) -> (Trace, Waterfall) {
        let mut trace = build_trace();
        trace.id = text.into();
        trace.command = vec![text.into(), "--flag".into(), text.into()];
        trace.warnings = vec![text.into()];
        for p in &mut trace.processes {
            p.name = text.into();
            p.command_line = Some(text.into());
        }
        for stall in &mut trace.stalls {
            stall.previous_line = Some(text.into());
            stall.next_line = Some(text.into());
            for p in &mut stall.active_processes {
                p.name = text.into();
                p.detail = Some(text.into());
            }
        }
        let mut waterfall = build_waterfall();
        for lane in &mut waterfall.lanes {
            lane.name = text.into();
            lane.detail = Some(text.into());
        }
        (trace, waterfall)
    }

    pub fn diff_of(name: &str) -> TraceDiff {
        let side = |id: &str| Side {
            id: id.into(),
            started_at_utc: "2027-01-01T12:00:00Z".into(),
            command: name.into(),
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
            cpu_ms: Delta::default(),
            peak_rss_bytes: Delta::default(),
            io_bytes: Delta::default(),
            only_waited: false,
        };
        TraceDiff {
            schema_version: DIFF_SCHEMA_VERSION,
            before: side("20270101-120000-aaaa"),
            after: side("20270101-121500-bbbb"),
            same_command: true,
            wall_ms: Delta::new(12_000.0, 7_600.0),
            confidence: Confidence::SingleRun,
            cpu_ms: Delta::new(30_000.0, 33_000.0),
            peak_rss_bytes: Delta::new(1e9, 1e9),
            io_bytes: Delta::new(0.0, 1e6),
            processes: BeforeAfter::new(20, 19),
            groups: vec![
                group(name, (1, 1), 12_000.0, 7_600.0),
                group("git fetch", (1, 0), 2_480.0, 0.0),
                group("rustc", (17, 16), 7_000.0, 9_000.0),
                group("tiny", (1, 1), 100.0, 190.0),
            ],
            stalls: vec![
                StallDiff {
                    waiting_for: Some(name.into()),
                    duration_ms: BeforeAfter::new(Some(3_590.0), Some(1_690.0)),
                    incomplete: false,
                    culprit: Some(name.into()),
                },
                StallDiff {
                    waiting_for: None,
                    duration_ms: BeforeAfter::new(None, Some(900.0)),
                    incomplete: false,
                    culprit: None,
                },
            ],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;
    use crate::analyze::CpuPiece;
    use crate::model::{CaptureMethod, MultiRunStats, StallContributor};
    use crate::testdata::{build_trace, line, span};

    fn options(width: usize) -> ReportOptions {
        ReportOptions { width, ..ReportOptions::default() }
    }

    fn style(width: usize) -> Style {
        Style::new(&options(width))
    }

    fn ascii(width: usize) -> Style {
        Style::new(&ReportOptions { ascii: true, ..options(width) })
    }

    fn strip_colors(text: &str) -> String {
        let inks = [Ink::Bold, Ink::Dim, Ink::Alert, Ink::Red, Ink::Amber, Ink::Green, Ink::Cyan];
        let codes = inks.into_iter().filter_map(Ink::code).chain(["\x1b[0m"]);
        codes.fold(text.to_string(), |t, code| t.replace(code, ""))
    }

    /// What must hold for every card, whatever the data and settings are.
    fn check(step: usize, render: &dyn Fn(&ReportOptions) -> String) {
        for width in (1..=130).step_by(step).chain([139, 140, 141, 200, 1000]) {
            let opts = options(width);
            let text = render(&opts);
            assert!(text.ends_with('\n'), "{text}");
            assert!(width < 20 || !text.contains("\n\n\n"), "{text}");
            for line in text.lines() {
                assert!(line.width() <= width.min(MAX_WIDTH), "{width}: {line:?}");
                assert_eq!(line, line.trim_end(), "trailing space");
                let forbidden = |c: char| {
                    c.is_control() || matches!(c, '\u{2028}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
                };
                assert!(!line.contains(forbidden), "{line:?}");
            }
            let colored = render(&ReportOptions { color: true, ..opts.clone() });
            assert_eq!(strip_colors(&colored), text, "colour must not change the layout");
            let ascii = render(&ReportOptions { ascii: true, ..opts });
            assert!(ascii.is_ascii(), "{ascii}");
            assert!(ascii.lines().all(|l| l.len() <= width), "{ascii}");
        }
    }

    #[test]
    fn cards_fit_every_width_with_any_text() {
        let build = build_trace();
        check(1, &|opts| card(&build, &build_waterfall(), opts));
        check(1, &|opts| report(&build, opts));
        check(1, &|opts| diff_report(&diff_of("cargo build"), opts));
        for text in HOSTILE {
            let (trace, waterfall) = hostile(text);
            check(3, &|opts| card(&trace, &waterfall, opts));
            check(20, &|opts| report(&trace, opts));
            let mut diff = diff_of(text);
            check(3, &|opts| diff_report(&diff, opts));
            diff.same_command = false;
            check(20, &|opts| diff_report(&diff, opts));
        }
    }

    #[test]
    fn card_states_the_facts() {
        let text = card(&build_trace(), &build_waterfall(), &options(100));
        for fact in [
            "cargo build",
            "exit 0 in 12.0s",
            "20 processes",
            " of 16 cores)",
            "peak RSS 812 MB (largest process)",
            "logical I/O",
            "├ git fetch",
            "└ rustc ×17 · app, …",
            "  └ ld",
            "3.59s  rustc · app  CPU-bound, 1.0 cores busy\n",
            "2.54s  git fetch    almost no CPU used: network",
            "between \"Compiling app v0.1.0\" and \"Finished `dev` profile in 11.98s\"",
            "captured by win32-job-iocp (exact)",
            "run 20270101-120000-aaaa",
        ] {
            assert!(text.contains(fact), "{fact:?} is missing in\n{text}");
        }
        assert!(!text.contains("polling") && !text.contains("not shown"));
    }

    #[test]
    fn unusual_outcomes_are_explicit() {
        let mut trace = build_trace();
        trace.exit_code = 101;
        trace.capture_method = CaptureMethod::LinuxProcfsPoll;
        trace.dropped_lines = 7;
        trace.warnings = vec!["something odd".into()];
        trace.multi_run = Some(MultiRunStats {
            runs: 5,
            warmup: 1,
            wall_ms_samples: vec![12_000.0; 5],
            median_ms: 12_100.0,
            min_ms: 11_800.0,
            max_ms: 13_100.0,
        });
        let waterfall = Waterfall { hidden_lanes: 1, hidden_processes: 7, ..build_waterfall() };
        let text = card(&trace, &waterfall, &ReportOptions { color: true, ..options(120) });
        assert!(text.contains("\x1b[1;31mfailed with exit 101\x1b[0m after 12.0s"), "{text}");
        let text = strip_colors(&text);
        for fact in [
            "5 runs after 1 warmup run: median 12.1s, 11.8s to 13.1s.",
            "1 more lane (7 processes) not shown, --top 0 shows all",
            "warning: something odd",
            "7 lines of output not recorded",
            "very short-lived ones can be missed",
        ] {
            assert!(text.contains(fact), "{fact:?} is missing in\n{text}");
        }
        trace.interrupted = true;
        assert!(card(&trace, &waterfall, &options(100)).contains("interrupted after 12.0s"));
    }

    #[test]
    fn exit_codes() {
        for (code, want) in [
            (0, "exit 0"),
            (101, "exit 101"),
            (-1, "exit -1"),
            (-1073741819, "exit 0xC0000005"),
            (i32::MIN, "exit 0x80000000"),
        ] {
            assert_eq!(exit_text(code), want);
        }
    }

    #[test]
    fn small_runs_get_small_cards() {
        let mut trace = build_trace();
        trace.processes = vec![span(1, None, "true", 0.0, 12.0)];
        trace.lines = vec![line(5.0, 5.0, "ok")];
        trace.stalls.clear();
        trace.wall_ms = 12.0;
        trace.total_cpu_ms = 9.0;
        let one =
            Waterfall { lanes: vec![lane("true", 0, &[(0.0, 12.0)])], ..Waterfall::default() };
        let text = card(&trace, &one, &options(100));
        assert_eq!(text.lines().count(), 6, "{text}");
        assert!(text.contains("no waits for output above the threshold"), "{text}");
        assert!(!text.contains("waterfall") && !text.contains("longest"), "{text}");
        assert!(text.contains("CPU 9ms  ·  "), "{text}");

        trace.processes.clear();
        trace.lines.clear();
        trace.wall_ms = 0.0;
        trace.total_cpu_ms = 0.0;
        trace.peak_rss_bytes = 0;
        let text = card(&trace, &Waterfall::default(), &options(100));
        assert_eq!(text.lines().count(), 6, "{text}");
        assert!(text.contains("0 processes  ·  CPU 0ms  ·  logical I/O"), "{text}");
        assert!(text.contains("the command printed no lines"), "{text}");
    }

    #[test]
    fn stalls_are_cut_to_the_longest() {
        let mut trace = build_trace();
        trace.stalls.reverse();
        let one = ReportOptions { max_stalls: 1, ..options(100) };
        let text = card(&trace, &build_waterfall(), &one);
        assert!(text.contains("1  3.59s") && !text.contains("2.54s"), "{text}");
        let none = ReportOptions { max_stalls: 0, ..options(100) };
        let text = card(&trace, &build_waterfall(), &none);
        assert!(!text.contains("waits"), "{text}");
    }

    #[test]
    fn columns_depend_on_the_width() {
        let head = |width| {
            let rows = chart(12_000.0, 16, &build_waterfall(), &[], style(width));
            rows[0].render(style(width))
        };
        assert!(head(140).contains("I/O") && head(140).contains("peak RSS"));
        assert!(!head(100).contains("I/O") && head(100).contains("peak RSS"));
        assert!(!head(80).contains("peak RSS") && head(80).contains("CPU"));
        // The other one is in the legend.
        assert_eq!([79, 80].map(|w| head(w).matches("CPU").count()), [1, 2]);
        assert!(head(79).contains("12s"));
        assert!(!head(20).contains("0s") && head(20).contains("wall"));
    }

    #[test]
    fn short_bars_have_fine_ends() {
        for (length, want) in [
            (4.0, "████"),
            (2.5, "██▌ "),
            (1.05, "█   "),
            (0.0, "▏   "),
            (99.0, "████"),
            (-5.0, "▏   "),
            (f64::NAN, "▏   "),
        ] {
            assert_eq!(solid_bar(length, 4, style(80)), want, "{length}");
        }
        assert_eq!(solid_bar(2.6, 4, ascii(80)), "### ");
        assert_eq!(solid_bar(0.0, 4, ascii(80)), "#   ");
        assert_eq!(solid_bar(1.0, 0, style(80)), "");
    }

    /// A bar of ten cells for a run of a second, so that a cell is 100 ms.
    fn bar_of(lane: &Lane, style: Style) -> String {
        lane_bar(lane, 1000.0, 4, 10, style)
    }

    #[test]
    fn bars_are_shaded_by_cpu_use() {
        let piece = |start_ms, end_ms, share: f64| CpuPiece {
            start_ms,
            end_ms,
            cpu_ms: (end_ms - start_ms) * share,
        };
        let mut one = lane("x", 0, &[(100.0, 900.0)]);
        one.cpu_pieces = vec![
            piece(100.0, 300.0, 0.8),
            piece(300.0, 500.0, 0.5),
            piece(500.0, 700.0, 0.2),
            piece(700.0, 900.0, 0.05),
        ];
        assert_eq!(bar_of(&one, style(80)), " ██▓▓▒▒░░ ");
        assert_eq!(bar_of(&one, ascii(80)), " ##++::.. ");
        let limits = [0.75, 0.74, 0.4, 0.39, 0.1, 0.09, 0.0].map(|load| shade(load, style(80)));
        assert_eq!(limits, ['█', '▓', '▓', '▒', '▒', '░', '░']);
        // Of several processes at once, one that works is not much.
        let mut many = lane("x", 0, &[(0.0, 1000.0); 4]);
        many.cpu_pieces = vec![piece(0.0, 500.0, 4.0), piece(500.0, 1000.0, 1.0)];
        assert_eq!(bar_of(&many, style(80)), "█████▒▒▒▒▒");
    }

    #[test]
    fn bars_end_at_the_nearest_cell() {
        let bar = |intervals: &[(f64, f64)]| bar_of(&lane("x", 0, intervals), style(80));
        assert_eq!(bar(&[(140.0, 340.0)]), " ██       ");
        // One ends where the next one starts, and their bars do as well.
        assert_eq!(bar(&[(0.0, 260.0)]), "███       ");
        assert_eq!(bar(&[(260.0, 1000.0)]), "   ███████");
        assert_eq!(bar(&[(160.0, 1000.0)]), "  ████████");
    }

    #[test]
    fn short_processes_get_a_cell() {
        let marked = |intervals: &[(f64, f64)]| -> Vec<usize> {
            let bar = bar_of(&lane("x", 0, intervals), style(80));
            bar.chars().enumerate().filter(|(_, c)| *c != ' ').map(|(i, _)| i).collect()
        };
        assert_eq!(marked(&[(0.0, 0.0)]), [0]);
        assert_eq!(marked(&[(399.0, 401.0)]), [3]);
        assert_eq!(marked(&[(1000.0, 1000.0)]), [9]);
        assert_eq!(marked(&[(50.0, 51.0), (480.0, 483.0), (990.0, 995.0)]), [0, 4, 9]);
    }

    #[test]
    fn the_legend_needs_no_room_of_its_own() {
        let head = |name: &str, style: Style| {
            let waterfall =
                Waterfall { lanes: vec![lane(name, 0, &[(0.0, 9.0)])], ..Waterfall::default() };
            chart(9.0, 4, &waterfall, &[], style)[0].render(style)
        };
        assert!(head("x", style(80)).starts_with("waterfall ░▒▓█ CPU  "));
        assert!(head("x", ascii(80)).starts_with("waterfall .:+# CPU  "));
        // On a narrow card it is only there if the names take that much room anyway.
        assert!(head("x", style(60)).starts_with("waterfall  wall"));
        assert!(head("a-rather-long-name", style(60)).starts_with("waterfall ░▒▓█ CPU  "));
        assert!(!head("a-rather-long-name", style(50)).contains("CPU"));
    }

    #[test]
    fn axis_labels_are_round_and_apart() {
        assert_eq!(axis(12_000.0, 40), "0s        3s        6s        9s     12s");
        assert_eq!(axis(1_000.0, 30), "0s             500ms        1s");
        assert_eq!(axis(1_500.0, 30), "0s        500ms     1s    1.5s");
        assert_eq!(axis(5_400_000.0, 30), "0s        30m       1h   1h30m");
        for width in MIN_CHART_WIDTH..120 {
            for wall in [0.3, 7.0, 999.0, 1_234.5, 59_999.0, 3.7e6, 9e7, 1e12] {
                let line = axis(wall, width);
                assert!(line.starts_with("0s") && line.len() <= width, "{wall} {width}: {line:?}");
                let labels = line.split_whitespace().count();
                assert!(labels <= width / 5, "{wall} {width}: {line:?}");
                assert!(labels > 1 || width < 30 || wall < 1.0, "{wall} {width}: {line:?}");
            }
        }
    }

    #[test]
    fn tree_lines_connect_siblings() {
        let lanes: Vec<Lane> = [0, 1, 2, 2, 1, 2, 0].map(|d| lane("x", d, &[(0.0, 1.0)])).into();
        let want = ["", "├ ", "│ ├ ", "│ └ ", "└ ", "  └ ", ""];
        assert_eq!(tree_prefixes(&lanes, style(140)), want);
        let deep: Vec<Lane> = (0..30).map(|d| lane("x", d, &[(0.0, 1.0)])).collect();
        let deepest = tree_prefixes(&deep, style(80)).pop().unwrap();
        assert_eq!(deepest, "…         └ ");
    }

    #[test]
    fn labels_keep_the_count_longest() {
        let label = |count, room| {
            let (name, rest) = label_parts("rustc", Some("serde_json"), count, room, style(80));
            name + &rest
        };
        assert_eq!(label(1, 40), "rustc · serde_json");
        assert_eq!(label(17, 40), "rustc ×17 · serde_json, …");
        assert_eq!(label(17, 20), "rustc ×17 · serde_j…");
        assert_eq!(label(17, 12), "rustc ×17");
        assert_eq!(label(17, 7), "ru… ×17");
    }

    /// A lane that used `share` of a core.
    fn working(name: &str, depth: usize, (start, end): (f64, f64), share: f64) -> Lane {
        Lane { cpu_ms: (end - start) * share, ..lane(name, depth, &[(start, end)]) }
    }

    #[test]
    fn only_lanes_that_do_work_stand_out() {
        let lanes = [
            working("npm", 0, (0.0, 1000.0), 0.3),
            working("cmd", 1, (0.0, 1000.0), 0.0),
            working("sh", 1, (0.0, 1000.0), 0.3),
            working("node", 2, (10.0, 990.0), 0.9),
            working("git", 3, (0.0, 250.0), 0.4),
            working("curl", 3, (0.0, 900.0), 0.09),
            working("sh", 3, (0.0, 10.0), 0.9),
        ];
        let inks: Vec<Ink> = (0..lanes.len()).map(|i| lane_ink(&lanes, i, 1000.0)).collect();
        let want =
            [Ink::Plain, Ink::Plain, Ink::Plain, Ink::Red, Ink::Amber, Ink::Plain, Ink::Cyan];
        assert_eq!(inks, want);
        // A parent that is busy itself is no mere wrapper.
        let busy = [working("python", 0, (0.0, 1000.0), 0.9), working("x", 1, (0.0, 999.0), 0.05)];
        assert_eq!([0, 1].map(|i| lane_ink(&busy, i, 1000.0)), [Ink::Red, Ink::Plain]);
    }

    #[test]
    fn hints_say_what_was_measured() {
        let hint = |duration_ms: f64, cpu_ms: f64, redraws: u32| {
            let stall = build_trace().stalls.remove(0);
            hint_forms(&StallEvent { duration_ms, cpu_ms, redraws, ..stall })
        };
        assert_eq!(hint(1000.0, 940.0, 0), ["CPU-bound, 0.9 cores busy", "CPU-bound"]);
        assert_eq!(hint(1000.0, 400.0, 0), ["0.4 cores busy"]);
        let waiting = hint(1000.0, 20.0, 0);
        assert_eq!(waiting[0], "almost no CPU used: network, disk, a lock or a sleep");
        let redrawn =
            ["0.4 cores busy, 2 in-place redraws", "0.4 cores busy", "2 in-place redraws"];
        assert_eq!(hint(1000.0, 400.0, 2), redrawn);
        // A tick or two of CPU time more or less would turn the verdict around.
        assert_eq!(hint(100.0, 80.0, 0), [""; 0]);
        assert_eq!(hint(100.0, 80.0, 1), [""; 0]);
        assert_eq!(hint(100.0, 80.0, 2), ["2 in-place redraws"]);

        // Another program kept a part of a core busy, or all of one.
        let partly_unknown = |cpu_ms: f64| {
            let mut stall = build_trace().stalls.remove(0);
            stall.active_processes[0].measured = false;
            hint_forms(&StallEvent { duration_ms: 1000.0, cpu_ms, ..stall })
        };
        for cpu_ms in [0.0, 400.0] {
            let want = ["CPU time unknown: process of another user", "CPU time unknown"];
            assert_eq!(partly_unknown(cpu_ms), want);
        }
        assert_eq!(partly_unknown(940.0)[0], "CPU-bound, 0.9 cores busy");

        // A narrow card shows a shorter form instead of a part of the longest one.
        let mut trace = build_trace();
        let text = card(&trace, &build_waterfall(), &options(60));
        assert!(text.contains("git fetch    almost no CPU used\n"), "{text}");

        // Nothing was captured, so nothing is known.
        trace.stalls[1].active_processes.clear();
        trace.stalls[1].cpu_ms = 0.0;
        let text = card(&trace, &build_waterfall(), &options(100));
        assert!(text.contains("no process captured\n"), "{text}");
    }

    #[test]
    fn culprits_are_cut_with_a_count() {
        let mut stall = build_trace().stalls.remove(0);
        stall.active_processes = [("rustc", 16), ("link", 1), ("git", 1)]
            .map(|(name, count)| StallContributor {
                name: name.into(),
                detail: Some("x".into()),
                count,
                overlap_ms: 1.0,
                cpu_ms: 1.0,
                measured: true,
            })
            .into();
        assert_eq!(culprits(&stall, 60, style(80)), "rustc ×16, link · x, git · x");
        assert_eq!(culprits(&stall, 27, style(80)), "rustc ×16, +2 more");
        // Those that the trace only counts are left out as well.
        stall.more_groups = 12;
        assert_eq!(culprits(&stall, 60, style(80)), "rustc ×16, link · x, git · x, +12 more");
        assert_eq!(culprits(&stall, 38, style(80)), "rustc ×16, link · x, git · x, +12 more");
        assert_eq!(culprits(&stall, 37, style(80)), "rustc ×16, link · x, +13 more");
        // A long first name leaves room for the count, unless hardly anything is left of it.
        stall.active_processes[0].name = "a_rather_long_name.py".into();
        assert_eq!(culprits(&stall, 24, style(80)), "a_rather_… ×16, +14 more");
        assert_eq!(culprits(&stall, 10, style(80)), "a_r… ×16");
        stall.active_processes.truncate(1);
        assert_eq!(culprits(&stall, 60, style(80)), "a_rather_long_name.py ×16, +12 more");
        stall.more_groups = 0;
        assert_eq!(culprits(&stall, 60, style(80)), "a_rather_long_name.py ×16 · x, …");
        stall.active_processes.clear();
        assert_eq!(culprits(&stall, 60, style(80)), "no process captured");
    }

    #[test]
    fn unknown_counters_are_not_shown_as_zero() {
        let mut trace = build_trace();
        for p in &mut trace.processes[1..] {
            (p.measured, p.peak_rss_bytes, p.io_bytes) = (false, 0, 0);
            (p.cpu_user_ms, p.cpu_kernel_ms) = (0.0, 0.0);
        }
        trace.total_io_bytes = 0;
        for (opts, unknown, bar) in [
            (options(140), "–", "───"),
            (ReportOptions { ascii: true, ..options(140) }, "-", "---"),
        ] {
            let text = report(&trace, &opts);
            let row = text.lines().find(|l| l.contains("git fetch")).unwrap();
            let cells: Vec<&str> = row.split_whitespace().skip_while(|c| *c != "2.48s").collect();
            assert_eq!(cells[1..4], [unknown; 3], "{text}");
            assert!(cells[4].starts_with(bar), "{text}");
            let note = format!("\n{unknown} unknown CPU time, memory and I/O: process of another");
            assert!(text.contains(&note) && text.contains("logical I/O unknown"), "{text}");
        }
        assert!(!report(&build_trace(), &options(140)).contains("unknown"));
    }

    #[test]
    fn interrupted_runs_are_marked() {
        let mut diff = diff_of("cargo build");
        let warnings = |diff: &TraceDiff| {
            let text = diff_report(diff, &options(200));
            text.lines().filter(|l| l.starts_with("warning")).collect::<Vec<_>>().join("\n")
        };
        diff.after.interrupted = true;
        let text = diff_report(&diff, &options(200));
        assert!(text.contains("interrupted, exit 0"), "{text}");
        let after =
            "warning: the run after the change was interrupted and may not have done all of \
                     the work";
        assert_eq!(warnings(&diff), after);
        // That the exit code changed is no news then.
        diff.after.exit_code = 130;
        assert_eq!(warnings(&diff), after);
        diff.before = Side { id: diff.before.id.clone(), ..diff.after.clone() };
        assert!(warnings(&diff).starts_with("warning: both runs were interrupted"));
        assert_eq!(warnings(&diff).lines().count(), 1);
        (diff.after.interrupted, diff.after.exit_code) = (false, 0);
        assert!(warnings(&diff).starts_with("warning: the run before the change was interrupted"));
    }

    #[test]
    fn lines_around_a_wait_share_the_room() {
        let mut stall = build_trace().stalls[0].clone();
        stall.next_line = Some("ok".into());
        stall.previous_line = Some("a rather long line of output".into());
        assert_eq!(between(&stall, 40, style(80)), "between \"a rather long line o…\" and \"ok\"");
        stall.previous_line = None;
        assert_eq!(between(&stall, 40, style(80)), "between the start and \"ok\"");
        stall.next_line = None;
        assert_eq!(between(&stall, 40, style(80)), "between the start and the exit");
        // A program may print such words, too.
        stall.next_line = Some("(exit)".into());
        assert_eq!(between(&stall, 40, style(80)), "between the start and \"(exit)\"");
    }

    #[test]
    fn right_to_left_names_do_not_reorder_the_numbers() {
        let (trace, waterfall) = hostile("שלום");
        let text = card(&trace, &waterfall, &options(100));
        assert!(text.contains("└ שלום\u{200E}"), "{text}");
    }

    #[test]
    fn diff_names_the_direction() {
        let mut diff = diff_of("cargo build");
        let text = diff_report(&diff, &options(100));
        for fact in [
            "before 20270101-120000-aaaa",
            "after  20270101-121500-bbbb",
            "12.0s → 7.60s",
            "4.40s faster (-36.7%)",
            "-2.48s gone",
            "rustc ×17→16",
            "+2.00s slower",
            "-1.90s shorter",
            "+900ms new",
        ] {
            assert!(text.contains(fact), "{fact:?} is missing in\n{text}");
        }
        assert_eq!(text.matches("cargo build").count(), 4, "{text}");
        assert!(!text.contains("tiny") && !text.contains("warning"), "{text}");

        diff.wall_ms = Delta::new(7_600.0, 12_000.0);
        diff.after.exit_code = -1073741819;
        diff.after.command = "cargo test".into();
        diff.same_command = false;
        let text = diff_report(&diff, &options(200));
        assert!(text.contains("4.40s slower (+57.9%)"), "{text}");
        assert!(text.contains("warning: the two runs used different commands"), "{text}");
        assert!(text.contains("warning: the exit code changed from 0 to 0xC0000005"), "{text}");
        assert!(text.contains("       cargo test"), "{text}");
    }

    #[test]
    fn unlike_runs_and_incomplete_records_are_marked() {
        let mut diff = diff_of("cargo build");
        diff.after.io_mode = crate::model::IoMode::Pipe;
        diff.after.os = "\x1b[2Jos".into();
        diff.stalls[1].incomplete = true;
        let text = diff_report(&diff, &options(200));
        assert!(text.contains("warning: one run used a terminal"), "{text}");
        assert!(text.contains("warning: the runs are from different systems"), "{text}");
        // A number would pretend to know the change.
        assert!(text.contains(" unknown") && !text.contains("+900ms"), "{text}");
        check(20, &|opts| diff_report(&diff, opts));
    }

    #[test]
    fn changes_within_the_noise_have_no_colour() {
        let mut diff = diff_of("cargo build");
        let color = ReportOptions { color: true, ..options(100) };
        assert!(diff_report(&diff, &color).contains("\x1b[32m4.40s faster"));
        for confidence in [Confidence::WithinNoise, Confidence::FewRuns] {
            diff.confidence = confidence;
            let text = diff_report(&diff, &color);
            assert!(!text.contains("\x1b[32m") && !text.contains("\x1b[31m"), "{text}");
        }
    }

    #[test]
    fn limits_and_noise_of_change_lists() {
        let mut diff = diff_of("x");
        assert_eq!(changed_groups(&diff, 0).len(), 3);
        assert_eq!(changed_groups(&diff, 2).len(), 2);
        diff.groups[0].only_waited = true;
        assert_eq!(changed_groups(&diff, 0).len(), 2);
        diff.groups.iter_mut().for_each(|g| g.only_waited = true);
        assert_eq!(changed_groups(&diff, 0).len(), 3);
        diff.groups.iter_mut().for_each(|g| g.only_waited = false);
        assert_eq!(changed_stalls(&diff, 5).len(), 2);
        assert_eq!(changed_stalls(&diff, 0).len(), 0);
        diff.groups.retain(|g| g.name == "tiny");
        diff.stalls.clear();
        let text = diff_report(&diff, &options(100));
        assert!(text.contains("no process changed its running time by 120ms or more"), "{text}");
        assert!(!text.contains("waits for output"), "{text}");
    }
}

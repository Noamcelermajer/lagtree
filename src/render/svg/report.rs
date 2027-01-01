//! The waterfall card.

use std::fmt::Write;

use super::canvas::{color, mono, num, sans, span, Anchor, Canvas, Span, LEFT, PAD, RIGHT, WIDTH};
use super::parts::{self, finite, Note, Tile};
use super::paths::hide_paths;
use crate::analyze::{self, Lane, StallHint, Waterfall};
use crate::model::{StallContributor, StallEvent, Trace};
use crate::render::{format, ReportOptions};

/// Below this average share of one core, a process mostly waited.
const IDLE_CPU_SHARE: f64 = 0.10;

const LABEL: f64 = 13.0;
const INDENT: f64 = 14.0;
const BAR: f64 = 10.0;
/// Folded processes get a thin track each up to this many at once. Beyond that, the
/// tracks would be too thin to see and the lane shows a profile of its parallelism.
const MAX_TRACKS: usize = 10;
const FOLDED_BAR: f64 = 28.0;
const MIN_MARK: f64 = 1.5;

pub(super) fn render(trace: &Trace, fall: &Waterfall, opts: &ReportOptions) -> String {
    let stalls = &trace.stalls[..trace.stalls.len().min(opts.max_stalls)];
    let mut c = Canvas::new(&trace.id);
    let y = header(&mut c, trace);
    let y = tiles(&mut c, trace, y);
    let y = chart(&mut c, trace, fall, stalls, y);
    let y = if opts.max_stalls > 0 { waits(&mut c, trace, stalls, y) } else { y };
    let y = footer(&mut c, trace, y);
    c.finish(y, &title(trace), &description(trace, stalls))
}

fn title(trace: &Trace) -> String {
    format!("lagtree: {}", parts::brief(&trace.command_line()))
}

fn description(trace: &Trace, stalls: &[StallEvent]) -> String {
    let mut text = format!(
        "{} wall time, {}, {} processes, {} CPU time.",
        format::duration(finite(trace.typical_wall_ms())),
        parts::exit_text(trace.exit_code, trace.interrupted),
        trace.processes.len(),
        format::duration(finite(trace.total_cpu_ms)),
    );
    if let Some(s) = stalls.first() {
        let _ =
            write!(text, " Longest wait for output: {}", format::duration(finite(s.duration_ms)));
        match s.active_processes.first() {
            Some(p) => {
                let _ = write!(text, " while {} was active.", hide_paths(&p.name, &trace.cwd));
            }
            None => text.push('.'),
        }
    }
    text
}

fn header(c: &mut Canvas, trace: &Trace) -> f64 {
    let wall = format::duration(finite(trace.typical_wall_ms()));
    let hero = sans(40.0).bold();
    let wall = hero.fit(&wall, 300.0);
    c.text((RIGHT, 66.0), hero, Anchor::End, &wall, color::TEXT);
    let runs = trace.multi_run.as_ref();
    let caption = runs.map_or("wall time".into(), |m| format!("median of {} runs", m.runs));
    c.text((RIGHT, 89.0), sans(13.0), Anchor::End, &caption, color::MUTED);

    let reserved = hero.width(&wall).max(150.0) + PAD;
    let y = parts::command(c, &trace.command_line(), 50.0, reserved);

    let status = parts::exit_text(trace.exit_code, trace.interrupted);
    let tone = match (trace.interrupted, trace.exit_code) {
        (true, _) => color::WAIT,
        (false, 0) => color::GOOD,
        (false, _) => color::BAD,
    };
    let x = parts::pill(c, (LEFT, y + 31.0), &status, tone) + 12.0;

    let mut facts = Vec::new();
    if let Some(m) = runs {
        facts.push(format!(
            "fastest {}, slowest {}",
            format::duration(finite(m.min_ms)),
            format::duration(finite(m.max_ms))
        ));
    }
    facts.push(format!("{} {}, {} logical CPUs", trace.os, trace.arch, trace.cpus));
    let (font, room) = (sans(13.0), RIGHT - reserved - x);
    let facts = font.fit(&facts.join("  ·  "), room);
    c.spans((x, y + 31.0), room, font, Anchor::Start, &[span(facts, color::MUTED)]);
    (y + 31.0).max(89.0) + 22.0
}

fn tiles(c: &mut Canvas, trace: &Trace, y: f64) -> f64 {
    let cpu = finite(trace.total_cpu_ms);
    let cores = if trace.wall_ms > 0.0 { finite(cpu / trace.wall_ms) } else { 0.0 };
    let parallel = match (trace.processes.len(), most_at_once(trace)) {
        (0, _) => "none captured".to_string(),
        (1, _) => "no subprocesses".to_string(),
        (_, n) => format!("up to {n} at once"),
    };
    // `logical I/O` as a heading.
    let io = trace.capture_method.io_label();
    let io = &format!("{}{}", io[..1].to_uppercase(), &io[1..]);
    let tile = |label: &str, value: String, note: String| Tile {
        label: label.to_string(),
        value,
        note: Note { text: note, change: None },
    };
    parts::tiles(
        c,
        y,
        &[
            tile("CPU time", format::duration(cpu), format!("{cores:.1} cores on average")),
            tile("Peak memory", format::bytes(trace.peak_rss_bytes), "largest process".into()),
            tile(io, format::bytes(trace.total_io_bytes), "read and written".into()),
            tile("Processes", trace.processes.len().to_string(), parallel),
        ],
    )
}

fn most_at_once(trace: &Trace) -> usize {
    let mut events: Vec<(f64, i32)> = trace
        .processes
        .iter()
        .flat_map(|p| [(finite(p.start_ms), 1), (finite(p.end_ms.max(p.start_ms)), -1)])
        .collect();
    // At the same instant, count ends first: a successor does not overlap.
    events.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    let (mut now, mut most) = (0i32, 0);
    for (_, change) in events {
        now += change;
        most = most.max(now);
    }
    // Zero if no process had a measurable duration.
    most.max(1) as usize
}

/// Maps time to the horizontal axis.
struct Scale {
    left: f64,
    width: f64,
    wall_ms: f64,
}

impl Scale {
    fn x(&self, ms: f64) -> f64 {
        self.left + (finite(ms) / self.wall_ms).clamp(0.0, 1.0) * self.width
    }

    /// Left edge and width of a mark. Very short ones stay visible.
    fn mark(&self, (start, end): (f64, f64)) -> (f64, f64) {
        let (a, b) = (self.x(start), self.x(end));
        let width = (b - a).max(MIN_MARK);
        (a.min(self.left + self.width - width), width)
    }
}

fn chart(c: &mut Canvas, trace: &Trace, fall: &Waterfall, stalls: &[StallEvent], y: f64) -> f64 {
    let lanes = &fall.lanes;
    let y = y + 38.0;
    c.text((LEFT, y), sans(15.0).bold(), Anchor::Start, "Process tree", color::TEXT);
    let depth_indent = indent(lanes);
    let labels: Vec<(f64, Vec<Span>, f64)> = lanes
        .iter()
        .map(|l| {
            let inset = l.depth as f64 * depth_indent;
            let (spans, width) = lane_label(l, &trace.cwd, 290.0 - inset);
            (inset, spans, width)
        })
        .collect();
    let label_width = labels.iter().map(|(i, _, w)| i + w).fold(130.0, f64::max);
    let time_right = LEFT + label_width + 16.0 + 64.0;
    let scale = Scale {
        left: time_right + 16.0,
        width: RIGHT - time_right - 16.0,
        wall_ms: finite(trace.wall_ms).max(1e-3),
    };

    legend(c, (scale.left, y), lanes, !stalls.is_empty());

    let row_min = if lanes.len() > 20 { 20.0 } else { 26.0 };
    let heights: Vec<f64> = lanes.iter().map(|l| lane_height(l, &scale).max(row_min)).collect();
    let axis_y = y + 28.0;
    let top = axis_y + 10.0;
    let bottom =
        top + heights.iter().sum::<f64>().max(if lanes.is_empty() { 40.0 } else { 0.0 }) + 4.0;

    wait_bands(c, stalls, &scale, top, bottom);
    axis(c, &scale, axis_y, top, bottom);

    if lanes.is_empty() {
        let text = "No processes were captured.";
        c.text((LEFT, top + 27.0), sans(13.0), Anchor::Start, text, color::MUTED);
    }
    let centres: Vec<f64> = heights
        .iter()
        .scan(top + 2.0, |at, h| {
            *at += h;
            Some(*at - h / 2.0)
        })
        .collect();
    connectors(c, lanes, &centres, depth_indent);
    for ((lane, (inset, spans, _)), &middle) in lanes.iter().zip(&labels).zip(&centres) {
        let at = (LEFT + inset, middle + 4.5);
        c.spans(at, label_width - inset, mono(LABEL), Anchor::Start, spans);
        let time = lane_time(lane);
        c.text((time_right, middle + 4.5), mono(LABEL), Anchor::End, &time, color::MUTED);
        bars(c, lane, &scale, middle);
    }

    let y = badges(c, stalls, &scale, bottom);
    notes(c, fall, y)
}

fn lane_time(lane: &Lane) -> String {
    let time = format::duration(finite(lane.busy_ms));
    // It was still running when the measurement ended, so this is a lower bound.
    let time = if lane.still_running { format!(">{time}") } else { time };
    mono(LABEL).fit(&time, 76.0)
}

/// Indentation per level. Deep trees get less, so that the names keep their room.
fn indent(lanes: &[Lane]) -> f64 {
    let deepest = lanes.iter().map(|l| l.depth).max().unwrap_or(0).max(1);
    (130.0 / deepest as f64).min(INDENT)
}

/// Name, count and detail of a lane, and their total width.
fn lane_label(lane: &Lane, cwd: &str, max: f64) -> (Vec<Span>, f64) {
    let font = mono(LABEL);
    let gap = 8.0;
    let count = if lane.count > 1 { format!("×{}", lane.count) } else { String::new() };
    let reserved = if count.is_empty() { 0.0 } else { font.width(&count) + gap };
    let name = font.fit(&hide_paths(&lane.name, cwd), max - reserved);
    let mut used = font.width(&name) + reserved;
    let mut spans = vec![span(name, color::TEXT)];
    if !count.is_empty() {
        spans.push(span(count, color::MUTED).gap(gap));
    }
    if let Some(detail) = lane.detail.as_deref().filter(|d| !d.trim().is_empty()) {
        let detail = hide_paths(detail, cwd);
        let detail = if lane.count > 1 { format!("longest {detail}") } else { detail };
        let room = max - used - gap;
        // A detail cut to a few letters helps nobody.
        if room >= font.width(&detail).min(font.width("longest abc…")) {
            let detail = font.fit(&detail, room);
            used += font.width(&detail) + gap;
            spans.push(span(detail, color::MUTED).gap(gap));
        }
    }
    (spans, used)
}

/// Thin lines from every parent down to its children.
fn connectors(c: &mut Canvas, lanes: &[Lane], centres: &[f64], indent: f64) {
    if indent < 6.0 {
        return;
    }
    let mut data = String::new();
    for (i, lane) in lanes.iter().enumerate().filter(|(_, l)| l.depth > 0) {
        // Up to the previous sibling or the parent, whichever is nearer.
        let above = lanes[..i].iter().rposition(|l| l.depth <= lane.depth);
        let Some(above) = above else { continue };
        let x = LEFT + (lane.depth - 1) as f64 * indent + 3.5;
        let from = centres[above] + if lanes[above].depth < lane.depth { 9.0 } else { 0.0 };
        let _ =
            write!(data, "M{} {}V{}H{}", num(x), num(from), num(centres[i]), num(x + indent - 6.0));
    }
    c.path(&data, &format!("stroke=\"{}\"", color::CONNECTOR));
}

fn lane_color(lane: &Lane) -> &'static str {
    let lifetime: f64 = lane.intervals.iter().map(|(a, b)| finite(b - a)).sum();
    let waited = finite(lane.cpu_ms) < IDLE_CPU_SHARE * lifetime;
    if waited {
        color::IDLE
    } else {
        color::BUSY
    }
}

/// How the processes of a folded lane are drawn.
enum Folded {
    /// Marks as `(x, width)`, one list per track. Processes that overlap in time are in
    /// different tracks.
    Tracks(Vec<Vec<(f64, f64)>>),
    /// Too many at once for tracks.
    Profile,
}

fn fold(lane: &Lane, scale: &Scale) -> Folded {
    let mut intervals = lane.intervals.clone();
    intervals.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut ends: Vec<f64> = Vec::new();
    let mut tracks: Vec<Vec<(f64, f64)>> = Vec::new();
    for (start, end) in intervals {
        let (x, width) = scale.mark((start, end));
        let track = match ends.iter().position(|e| *e <= start) {
            Some(t) => t,
            None if tracks.len() == MAX_TRACKS => return Folded::Profile,
            None => {
                ends.push(0.0);
                tracks.push(Vec::new());
                tracks.len() - 1
            }
        };
        ends[track] = end;
        // Leave a gap between neighbours, and join marks that are too close for one.
        let width = (width - 1.0).max(MIN_MARK);
        match tracks[track].last_mut() {
            Some(last) if x < last.0 + last.1 + 0.5 => last.1 = (x + width - last.0).max(last.1),
            _ => tracks[track].push((x, width)),
        }
    }
    Folded::Tracks(tracks)
}

fn track_pitch(tracks: usize) -> f64 {
    (FOLDED_BAR / tracks.max(1) as f64).min(if tracks > 1 { 5.0 } else { BAR })
}

fn lane_height(lane: &Lane, scale: &Scale) -> f64 {
    let bar = match fold(lane, scale) {
        Folded::Tracks(t) => t.len() as f64 * track_pitch(t.len()),
        Folded::Profile => FOLDED_BAR,
    };
    bar + 12.0
}

fn bars(c: &mut Canvas, lane: &Lane, scale: &Scale, middle: f64) {
    let fill = format!("fill=\"{}\"", lane_color(lane));
    if let [interval] = lane.intervals[..] {
        let (x, width) = scale.mark(interval);
        c.rect((x, middle - BAR / 2.0), (width, BAR), (width / 2.0).min(3.0), &fill);
        return;
    }
    match fold(lane, scale) {
        Folded::Tracks(tracks) => {
            let pitch = track_pitch(tracks.len());
            let height = if tracks.len() > 1 { pitch - 1.0 } else { pitch };
            let top = middle - pitch * tracks.len() as f64 / 2.0;
            let mut data = String::new();
            for (i, track) in tracks.iter().enumerate() {
                let y = top + i as f64 * pitch;
                for (x, width) in track {
                    let (x, y, w, h) = (num(*x), num(y), num(*width), num(height));
                    let _ = write!(data, "M{x} {y}h{w}v{h}h-{w}z");
                }
            }
            c.path(&data, &fill);
        }
        Folded::Profile => c.path(&profile(lane, scale, middle), &fill),
    }
}

/// A step chart of how many processes of the lane ran at a time.
fn profile(lane: &Lane, scale: &Scale, middle: f64) -> String {
    let buckets = (scale.width / 2.0) as usize;
    let step = scale.width / buckets as f64;
    let base = middle + FOLDED_BAR / 2.0;
    let mut data = String::new();
    let mut previous = 0.0;
    for (i, level) in analyze::density(lane, scale.wall_ms, buckets).into_iter().enumerate() {
        let level = finite(f64::from(level)).min(1.0);
        // Show a lone process among hundreds too.
        let height = if level > 0.0 { (level * FOLDED_BAR).max(MIN_MARK) } else { 0.0 };
        if (height - previous).abs() < 0.05 {
            continue;
        }
        let x = num(scale.left + i as f64 * step);
        if previous == 0.0 {
            let _ = write!(data, "M{x} {}", num(base));
        }
        let _ = write!(data, "H{x}V{}", num(base - height));
        if height == 0.0 {
            data.push('z');
        }
        previous = height;
    }
    if previous > 0.0 {
        let _ = write!(data, "H{}V{}z", num(scale.left + scale.width), num(base));
    }
    data
}

fn legend(c: &mut Canvas, at: (f64, f64), lanes: &[Lane], waits: bool) {
    let has = |color| lanes.iter().any(|l| lane_color(l) == color);
    let mut items = Vec::new();
    if has(color::BUSY) {
        items.push((color::BUSY, "used CPU".to_string()));
    }
    if has(color::IDLE) {
        items.push((color::IDLE, "mostly idle (under 10% CPU)".to_string()));
    }
    let mut x = parts::legend(c, at, &items);
    if waits {
        band(c, (x, at.1 - 9.0), (10.0, 10.0));
        x += 16.0;
        c.text((x, at.1), sans(12.5), Anchor::Start, "long wait for output", color::MUTED);
    }
}

fn axis(c: &mut Canvas, scale: &Scale, label_y: f64, top: f64, bottom: f64) {
    let max_ticks = (scale.width / 76.0).floor();
    let step = parts::tick_step(scale.wall_ms, max_ticks);
    let mut grid = String::new();
    let ticks = (scale.wall_ms / step * (1.0 + 1e-9)).floor() as u32;
    for i in 0..=ticks {
        let tick = f64::from(i) * step;
        let x = scale.x(tick);
        let _ = write!(grid, "M{} {}V{}", num(x), num(top), num(bottom));
        let label = parts::tick_label(tick);
        let font = mono(12.0);
        // Keep the last label inside the margin.
        let (x, anchor) = if x + font.width(&label) / 2.0 > RIGHT {
            (RIGHT, Anchor::End)
        } else {
            (x, Anchor::Middle)
        };
        c.text((x, label_y), font, anchor, &label, color::MUTED);
    }
    // Translucent, so that the grid stays visible on top of the bands.
    c.path(&grid, &format!("stroke=\"{}\" stroke-opacity=\"0.1\"", color::TEXT));
}

/// A faint area that stands on a solid line. Some runs consist of little else than
/// waits, and the bars must remain the loudest part of the chart.
fn band(c: &mut Canvas, (x, y): (f64, f64), (width, height): (f64, f64)) {
    let fill = format!("fill=\"{}\"", color::WAIT);
    c.rect((x, y), (width, height - 2.0), 0.0, &format!("{fill} fill-opacity=\"0.09\""));
    c.rect((x, y + height - 2.0), (width, 2.0), 0.0, &fill);
}

fn wait_bands(c: &mut Canvas, stalls: &[StallEvent], scale: &Scale, top: f64, bottom: f64) {
    for s in stalls {
        let (x, width) = scale.mark((s.start_ms, s.end_ms));
        // Waits often follow each other directly; keep them apart.
        let width = (width - 2.0).max(MIN_MARK);
        band(c, (x, top), (width, bottom - top));
    }
}

/// The rank of every wait below its band.
fn badges(c: &mut Canvas, stalls: &[StallEvent], scale: &Scale, y: f64) -> f64 {
    if stalls.is_empty() {
        return y;
    }
    const PITCH: f64 = 20.0;
    const HALF: f64 = 9.0;
    let fits = (scale.width / PITCH) as usize;
    let mut marks: Vec<(f64, usize)> = stalls
        .iter()
        .take(fits)
        .enumerate()
        .map(|(i, s)| ((scale.x(s.start_ms) + scale.x(s.end_ms)) / 2.0, i + 1))
        .collect();
    marks.sort_by(|a, b| a.0.total_cmp(&b.0));
    // Push overlapping badges apart, then back in from the right edge.
    let mut limit = scale.left + HALF;
    for m in &mut marks {
        m.0 = m.0.max(limit);
        limit = m.0 + PITCH;
    }
    let mut limit = scale.left + scale.width - HALF;
    for m in marks.iter_mut().rev() {
        m.0 = m.0.min(limit);
        limit = m.0 - PITCH;
    }
    for (x, rank) in marks {
        parts::badge(c, (x, y + 14.0), rank);
    }
    y + 24.0
}

fn notes(c: &mut Canvas, fall: &Waterfall, y: f64) -> f64 {
    let mut notes = Vec::new();
    if fall.hidden_lanes > 0 {
        let (lanes, processes) = (fall.hidden_lanes, fall.hidden_processes);
        notes.push(format!(
            "{lanes} more {} with {processes} {} not shown.",
            plural(lanes, "row", "rows"),
            plural(processes, "process", "processes")
        ));
    }
    if fall.lanes.iter().any(|l| l.still_running) {
        notes.push("> still running when the measurement ended.".to_string());
    }
    if notes.is_empty() {
        return y;
    }
    c.text((LEFT, y + 18.0), sans(12.5), Anchor::Start, &notes.join(" "), color::MUTED);
    y + 24.0
}

fn plural<'a>(n: usize, one: &'a str, many: &'a str) -> &'a str {
    if n == 1 {
        one
    } else {
        many
    }
}

fn waits(c: &mut Canvas, trace: &Trace, stalls: &[StallEvent], y: f64) -> f64 {
    let y = y + 40.0;
    let heading = "Longest waits for output";
    c.text((LEFT, y), sans(15.0).bold(), Anchor::Start, heading, color::TEXT);
    if stalls.is_empty() {
        let text = "No long wait between output lines.";
        c.text((LEFT, y + 26.0), sans(13.0), Anchor::Start, text, color::MUTED);
        return y + 34.0;
    }
    let mut y = y + 14.0;
    for (i, stall) in stalls.iter().enumerate() {
        if i > 0 {
            c.horizontal_rule(y);
        }
        wait(c, i + 1, stall, &trace.cwd, y);
        y += 54.0;
    }
    y - 6.0
}

fn wait(c: &mut Canvas, rank: usize, stall: &StallEvent, cwd: &str, y: f64) {
    const CULPRIT: f64 = LEFT + 116.0;
    const LINES: f64 = 480.0;
    let (first, second) = (y + 23.0, y + 42.0);
    parts::badge(c, (LEFT + 9.0, first - 4.5), rank);
    let font = mono(14.0).bold();
    let time = font.fit(&format::duration(finite(stall.duration_ms)), CULPRIT - LEFT - 32.0);
    c.text((LEFT + 28.0, first), font, Anchor::Start, &time, color::TEXT);

    let room = LINES - CULPRIT - 24.0;
    c.spans((CULPRIT, first), room, mono(LABEL), Anchor::Start, &culprits(stall, cwd, room));
    // Without a process there is no CPU time to judge by.
    if !stall.active_processes.is_empty() {
        c.circle((CULPRIT + 4.0, second - 4.5), 4.0, &hint_dot(stall));
        let font = sans(12.5);
        let hint = font.fit(&hint(stall), room - 14.0);
        c.text((CULPRIT + 14.0, second), font, Anchor::Start, &hint, color::MUTED);
    }

    let font = mono(12.5);
    for (at, word, line) in
        [(first, "after", &stall.after_line), (second, "until", &stall.before_line)]
    {
        c.text((LINES, at), sans(12.5), Anchor::Start, word, color::MUTED);
        let x = LINES + 42.0;
        let line = font.fit(&hide_paths(line, cwd), RIGHT - x);
        c.spans((x, at), RIGHT - x, font, Anchor::Start, &[span(line, color::TEXT)]);
    }
}

fn culprits(stall: &StallEvent, cwd: &str, max: f64) -> Vec<Span> {
    let Some((main, others)) = stall.active_processes.split_first() else {
        return vec![span("no process identified", color::MUTED)];
    };
    let font = mono(LABEL);
    let name = |p: &StallContributor| {
        let name = hide_paths(&p.name, cwd);
        if p.count > 1 {
            format!("{name} ×{}", p.count)
        } else {
            name
        }
    };
    let gap = 8.0;
    let first = font.fit(&name(main), max);
    let mut room = max - font.width(&first) - gap;
    let mut spans = vec![span(first, color::TEXT)];
    let detail = main.detail.as_deref().filter(|d| !d.trim().is_empty());
    let more = (!others.is_empty())
        .then(|| format!("+ {}", others.iter().map(name).collect::<Vec<_>>().join(", ")));
    for text in detail.map(|d| hide_paths(d, cwd)).into_iter().chain(more) {
        if room < font.width("abcd…") {
            break;
        }
        let text = font.fit(&text, room);
        room -= font.width(&text) + gap;
        spans.push(span(text, color::MUTED).gap(gap));
    }
    spans
}

fn hint(stall: &StallEvent) -> String {
    let kind = match analyze::stall_hint(stall) {
        StallHint::CpuBound => "CPU-bound",
        StallHint::Waiting => "mostly waiting",
        StallHint::Mixed => "partly waiting",
    };
    let cpu = format::duration(finite(stall.cpu_ms));
    // The command kept redrawing a line, e.g. a progress bar or a spinner.
    let redraws = if stall.redraws > 0 { ", progress shown" } else { "" };
    format!("{kind}, ~{cpu} CPU{redraws}")
}

fn hint_dot(stall: &StallEvent) -> String {
    match analyze::stall_hint(stall) {
        StallHint::CpuBound => format!("fill=\"{}\"", color::BUSY),
        StallHint::Waiting => format!("fill=\"{}\"", color::IDLE),
        StallHint::Mixed => format!("fill=\"{}\" fill-opacity=\"0.6\"", color::BUSY),
    }
}

fn footer(c: &mut Canvas, trace: &Trace, y: f64) -> f64 {
    let y = y + 22.0;
    c.horizontal_rule(y);
    let text = format!(
        "captured by {}  ·  run {}  ·  {}",
        trace.capture_method.label(),
        trace.id,
        parts::date(&trace.started_at_utc)
    );
    parts::signature(c, y + 26.0);
    let (font, room) = (sans(12.0), WIDTH - 2.0 * PAD - 90.0);
    let text = font.fit(&text, room);
    c.spans((LEFT, y + 26.0), room, font, Anchor::Start, &[span(text, color::MUTED)]);
    y + 48.0
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCALE: Scale = Scale { left: 100.0, width: 500.0, wall_ms: 1_000.0 };

    fn folded(intervals: &[(f64, f64)]) -> Lane {
        Lane {
            name: "cc".into(),
            detail: None,
            count: intervals.len(),
            depth: 0,
            start_ms: 0.0,
            end_ms: 1_000.0,
            busy_ms: 1_000.0,
            cpu_ms: 1_000.0,
            peak_rss_bytes: 0,
            io_bytes: 0,
            intervals: intervals.to_vec(),
            still_running: false,
        }
    }

    fn tracks(intervals: &[(f64, f64)]) -> Option<Vec<usize>> {
        match fold(&folded(intervals), &SCALE) {
            Folded::Tracks(t) => Some(t.iter().map(Vec::len).collect()),
            Folded::Profile => None,
        }
    }

    #[test]
    fn overlapping_processes_get_their_own_track() {
        assert_eq!(tracks(&[(0.0, 400.0), (400.0, 900.0)]), Some(vec![2]));
        assert_eq!(tracks(&[(500.0, 900.0), (0.0, 600.0)]), Some(vec![1, 1]));
        assert_eq!(tracks(&[(0.0, 400.0), (100.0, 200.0), (300.0, 900.0)]), Some(vec![1, 2]));
        // Too close to tell apart: one mark.
        assert_eq!(tracks(&[(0.0, 1.0), (1.0, 2.0), (2.0, 3.0)]), Some(vec![1]));
        assert_eq!(tracks(&[(0.0, 900.0); MAX_TRACKS]).map(|t| t.len()), Some(MAX_TRACKS));
        assert_eq!(tracks(&[(0.0, 900.0); MAX_TRACKS + 1]), None);
    }

    #[test]
    fn short_marks_stay_visible_and_inside() {
        assert_eq!(SCALE.mark((0.0, 500.0)), (100.0, 250.0));
        assert_eq!(SCALE.mark((1_000.0, 1_000.0)), (600.0 - MIN_MARK, MIN_MARK));
        assert_eq!(SCALE.mark((f64::NAN, -3.0)), (100.0, MIN_MARK));
    }

    #[test]
    fn deep_trees_leave_room_for_names() {
        let mut lanes = vec![folded(&[(0.0, 1.0)]); 2];
        assert_eq!(indent(&lanes), INDENT);
        lanes[1].depth = 65;
        assert_eq!(indent(&lanes), 2.0);
    }
}

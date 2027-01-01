//! Elements that both cards use.

use super::canvas::{color, mono, sans, span, Anchor, Canvas, LEFT, PAD, RIGHT, WIDTH};
use crate::render::paths::hide_paths;
use crate::render::terminal;

/// Durations come from files that may be damaged: never negative, `NaN` or too long to
/// print (the limit is about 30 years).
pub(super) fn finite(ms: f64) -> f64 {
    if ms.is_finite() {
        ms.clamp(0.0, 1e12)
    } else {
        0.0
    }
}

/// The command for titles that only screen readers see.
pub(super) fn brief(command: &str) -> String {
    mono(1.0).fit(command, 100.0)
}

/// Polish the sign of a formatted change: a real minus instead of a hyphen, which looks
/// lost in a large font, and none at all for zero.
pub(super) fn signed_number(number: &str) -> String {
    if number.contains(|c: char| matches!(c, '1'..='9')) {
        number.replacen('-', "−", 1)
    } else {
        number.trim_start_matches(['+', '-']).to_string()
    }
}

pub(super) fn exit_text(code: i32, interrupted: bool) -> String {
    let code = terminal::exit_text(code);
    if interrupted {
        format!("interrupted, {code}")
    } else {
        code
    }
}

/// A line of output and its colour. `end` stands for one of the two ends of the run, which
/// must not look like something that the command printed.
pub(super) fn line_name(line: Option<&str>, end: &str, cwd: &str) -> (String, &'static str) {
    line.map_or((end.into(), color::MUTED), |line| (hide_paths(line, cwd), color::TEXT))
}

/// `2027-01-01T14:25:30Z` as `2027-01-01 14:25 UTC`, anything else unchanged.
pub(super) fn date(rfc3339: &str) -> String {
    let matches = rfc3339.len() == 20
        && rfc3339.bytes().zip(b"0000-00-00T00:00:00Z").all(|(c, p)| match p {
            b'0' => c.is_ascii_digit(),
            _ => c == *p,
        });
    if matches {
        format!("{} {} UTC", &rfc3339[..10], &rfc3339[11..16])
    } else {
        rfc3339.to_string()
    }
}

/// The command as a title on up to two lines, leaving `reserved` units free on the
/// right. Returns the last baseline.
pub(super) fn command(c: &mut Canvas, command: &str, y: f64, reserved: f64) -> f64 {
    const LINE: f64 = 25.0;
    let font = mono(17.0).bold();
    let x = LEFT + 22.0;
    let room = RIGHT - reserved - x;
    c.text((LEFT, y), font, Anchor::Start, "$", color::MUTED);
    let lines = font.wrap(command, room, 2);
    for (i, line) in lines.iter().enumerate() {
        let at = (x, y + i as f64 * LINE);
        c.spans(at, room, font, Anchor::Start, &[span(line.as_str(), color::TEXT)]);
    }
    y + (lines.len() - 1) as f64 * LINE
}

/// A status label with its baseline at `y`. Returns its right edge.
pub(super) fn pill(c: &mut Canvas, (x, y): (f64, f64), text: &str, tone: &str) -> f64 {
    let font = sans(12.5).bold();
    let width = font.width(text) + 16.0;
    let attrs =
        format!("fill=\"{tone}\" fill-opacity=\"0.12\" stroke=\"{tone}\" stroke-opacity=\"0.4\"");
    c.rect((x + 0.5, y - 15.5), (width, 22.0), 11.0, &attrs);
    c.text((x + 0.5 + width / 2.0, y), font, Anchor::Middle, text, tone);
    x + width
}

/// The rank that links a wait in the list to its band in the chart.
pub(super) fn badge(c: &mut Canvas, (x, y): (f64, f64), rank: usize) {
    c.circle((x, y), 8.5, &format!("fill=\"{}\"", color::WAIT));
    let size = if rank < 100 { 11.0 } else { 8.0 };
    let font = sans(size).bold();
    c.text((x, y + size * 0.36), font, Anchor::Middle, &rank.to_string(), color::CARD);
}

/// Colour keys from left to right with their baseline at `y`. Returns where to go on.
pub(super) fn legend(c: &mut Canvas, (mut x, y): (f64, f64), items: &[(&str, String)]) -> f64 {
    let font = sans(12.5);
    for (fill, word) in items {
        c.rect((x, y - 9.0), (10.0, 10.0), 2.0, &format!("fill=\"{fill}\""));
        c.text((x + 16.0, y), font, Anchor::Start, word, color::MUTED);
        x += 16.0 + font.width(word) + 12.0;
    }
    x
}

pub(super) struct Tile {
    pub label: String,
    pub value: String,
    pub note: Note,
}

/// The small print of a tile.
pub(super) struct Note {
    pub text: String,
    /// A change and its colour.
    pub change: Option<(String, &'static str)>,
}

/// A strip of key figures. Returns its bottom edge.
pub(super) fn tiles(c: &mut Canvas, y: f64, tiles: &[Tile]) -> f64 {
    const HEIGHT: f64 = 84.0;
    let width = (WIDTH - 2.0 * PAD) / tiles.len().max(1) as f64;
    c.rect((LEFT, y), (WIDTH - 2.0 * PAD, HEIGHT), 8.0, &format!("fill=\"{}\"", color::PANEL));
    for (i, tile) in tiles.iter().enumerate() {
        let x = LEFT + i as f64 * width;
        if i > 0 {
            let line = format!("fill=\"{}\"", color::BORDER);
            c.rect((x, y + 16.0), (1.0, HEIGHT - 32.0), 0.0, &line);
        }
        let (x, room) = (x + 18.0, width - 30.0);
        c.text((x, y + 24.0), sans(12.5), Anchor::Start, &tile.label, color::MUTED);
        let font = sans(22.0).bold();
        let value = font.fit(&tile.value, room);
        c.text((x, y + 50.0), font, Anchor::Start, &value, color::TEXT);

        let font = sans(12.5);
        let mut room_left = room;
        let mut change = None;
        if let Some((text, fill)) = &tile.note.change {
            room_left -= font.bold().width(text) + 8.0;
            change = Some(span(text.as_str(), fill).gap(8.0).bold());
        }
        let mut spans = vec![span(font.fit(&tile.note.text, room_left), color::MUTED)];
        spans.extend(change);
        c.spans((x, y + 70.0), room, font, Anchor::Start, &spans);
    }
    y + HEIGHT
}

pub(super) fn signature(c: &mut Canvas, y: f64) {
    c.text((RIGHT, y), sans(12.0).bold(), Anchor::End, "lagtree", color::MUTED);
}

const SECOND: f64 = 1e3;
const MINUTE: f64 = 60.0 * SECOND;
const HOUR: f64 = 60.0 * MINUTE;
const DAY: f64 = 24.0 * HOUR;

/// The smallest round distance that needs at most `max_ticks` steps for `wall_ms`.
pub(super) fn tick_step(wall_ms: f64, max_ticks: f64) -> f64 {
    let round = [1.0, 2.0, 5.0, 10.0, 20.0, 50.0, 100.0, 200.0, 500.0]
        .into_iter()
        .chain([1.0, 2.0, 5.0, 10.0, 15.0, 30.0].map(|s| s * SECOND))
        .chain([1.0, 2.0, 5.0, 10.0, 15.0, 30.0].map(|m| m * MINUTE))
        .chain([1.0, 2.0, 3.0, 6.0, 12.0].map(|h| h * HOUR));
    let wanted = wall_ms / max_ticks.max(1.0);
    for step in round {
        if step >= wanted {
            return step;
        }
    }
    (wanted / DAY).ceil() * DAY
}

/// `0`, `250ms`, `1.5s`, `2m`, `1m 30s`, `1h 30m`, `3d`: no more digits than needed.
pub(super) fn tick_label(ms: f64) -> String {
    let ms = ms.round();
    let pair = |big: f64, small: f64, units: [&str; 2]| {
        let (whole, rest) = ((ms / big).floor(), (ms % big / small).round());
        if rest > 0.0 {
            format!("{whole}{} {rest}{}", units[0], units[1])
        } else {
            format!("{whole}{}", units[0])
        }
    };
    if ms <= 0.0 {
        "0".to_string()
    } else if ms < SECOND {
        format!("{ms}ms")
    } else if ms < MINUTE {
        format!("{}s", ms / SECOND)
    } else if ms < HOUR {
        pair(MINUTE, SECOND, ["m", "s"])
    } else if ms < DAY {
        pair(HOUR, MINUTE, ["h", "m"])
    } else {
        pair(DAY, HOUR, ["d", "h"])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticks_are_round_and_few() {
        for (wall, step) in [
            (0.001, 1.0),
            (7.0, 1.0),
            (900.0, 200.0),
            (12_000.0, 2_000.0),
            (61_000.0, 10_000.0),
            (600_000.0, 120_000.0),
            (7_200_000.0, 1_800_000.0),
        ] {
            assert_eq!(tick_step(wall, 7.0), step, "{wall}");
        }
        for wall in [1e9, 1e12] {
            let step = tick_step(wall, 7.0);
            assert!(wall / step <= 7.0 && step % DAY == 0.0);
        }
    }

    #[test]
    fn tick_labels_are_short() {
        for (ms, want) in [
            (0.0, "0"),
            (50.0, "50ms"),
            (500.0, "500ms"),
            (1_500.0, "1.5s"),
            (10_000.0, "10s"),
            (60_000.0, "1m"),
            (90_000.0, "1m 30s"),
            (5_400_000.0, "1h 30m"),
            (86_400_000.0 * 3.0, "3d"),
        ] {
            assert_eq!(tick_label(ms), want);
        }
    }

    #[test]
    fn signs() {
        for (number, want) in
            [("-4.0%", "−4.0%"), ("+12.3%", "+12.3%"), ("+0.0%", "0.0%"), ("-0ms", "0ms")]
        {
            assert_eq!(signed_number(number), want);
        }
    }

    #[test]
    fn dates() {
        assert_eq!(date("2027-01-01T14:25:30Z"), "2027-01-01 14:25 UTC");
        assert_eq!(date("yesterday"), "yesterday");
        assert_eq!(date("ééééé-éé-éé"), "ééééé-éé-éé");
    }

    #[test]
    fn damaged_durations() {
        for (v, want) in [(f64::NAN, 0.0), (f64::INFINITY, 0.0), (-1.0, 0.0), (1e300, 1e12)] {
            assert_eq!(finite(v), want);
        }
    }
}

//! SVG building blocks: escaping, number formatting, text metrics and primitives.
//!
//! Nothing can measure text here, and the viewer's fonts are unknown. Widths are
//! therefore estimated on the high side, text is shortened to fit, and strings with
//! glyphs of unpredictable width are clipped as well.

use std::fmt::Write;

use unicode_width::UnicodeWidthChar;

pub(super) const WIDTH: f64 = 960.0;
pub(super) const PAD: f64 = 32.0;
pub(super) const LEFT: f64 = PAD;
pub(super) const RIGHT: f64 = WIDTH - PAD;

/// Dark card colours. Every text colour has a contrast of at least 4.5:1 on both
/// [`color::CARD`] and [`color::PANEL`].
pub(super) mod color {
    pub const CARD: &str = "#0d1117";
    pub const PANEL: &str = "#151b23";
    pub const BORDER: &str = "#30363d";
    pub const GRID: &str = "#21262d";
    pub const CONNECTOR: &str = "#3d444d";

    pub const TEXT: &str = "#e6edf3";
    pub const MUTED: &str = "#9198a1";

    pub const BUSY: &str = "#388bfd";
    /// Behind [`BUSY`]: a process that ran without using CPU time.
    pub const TRACK: &str = "#59626c";
    pub const IDLE: &str = "#6e7681";
    pub const WAIT: &str = "#d29922";

    pub const GOOD: &str = "#3fb950";
    pub const BAD: &str = "#f85149";
}

const MONO: &str = "ui-monospace, SFMono-Regular, Menlo, Consolas, 'Liberation Mono', monospace";
const SANS: &str =
    "-apple-system, BlinkMacSystemFont, 'Segoe UI', 'Noto Sans', Helvetica, Arial, sans-serif";

/// Fonts on other systems may be this much wider than the widths assumed below.
const FONT_TOLERANCE: f64 = 1.08;

/// Combining marks kept per base character. More than that only serves to smear a
/// character over its neighbours.
const MAX_MARKS: usize = 4;

/// Remove what must not end up in a document: characters that are illegal in XML 1.0,
/// other control characters and noncharacters, and bidi controls that could reorder the
/// surrounding text. Runs of white space become one space, as SVG shows them anyway.
pub(super) fn clean(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut marks = 0;
    for c in text.chars() {
        if c.is_whitespace() {
            if !out.is_empty() && !out.ends_with(' ') {
                out.push(' ');
            }
            marks = 0;
            continue;
        }
        let bidi_control = matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}');
        let noncharacter =
            (c as u32) & 0xFFFE == 0xFFFE || matches!(c, '\u{FDD0}'..='\u{FDEF}' | '\u{FEFF}');
        if c.is_control() || bidi_control || noncharacter {
            continue;
        }
        marks = if c.width() == Some(0) { marks + 1 } else { 0 };
        if marks <= MAX_MARKS {
            out.push(c);
        }
    }
    out.truncate(out.trim_end().len());
    out
}

/// The only way for text to get into the document, be it as content or as an attribute.
pub(super) fn escape(text: &str) -> String {
    let text = clean(text);
    let mut out = String::with_capacity(text.len() + 8);
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// A coordinate with at most one decimal. Never `NaN`, `inf` or `-0`.
pub(super) fn num(v: f64) -> String {
    let v = if v.is_finite() { (v * 10.0).round() / 10.0 } else { 0.0 };
    // Adding zero turns -0 into 0.
    format!("{}", v + 0.0)
}

/// Characters of scripts that are written from right to left.
fn is_rtl(c: char) -> bool {
    matches!(c,
        '\u{0590}'..='\u{08FF}'
        | '\u{FB1D}'..='\u{FDFF}'
        | '\u{FE70}'..='\u{FEFE}'
        | '\u{10800}'..='\u{10FFF}'
        | '\u{1E800}'..='\u{1EFFF}')
}

/// Characters whose width is predictable enough to go without clipping.
fn has_known_width(c: char) -> bool {
    matches!(c,
        ' '..='~'
        | '\u{A0}'..='\u{052F}'
        | '\u{2010}'..='\u{2027}'
        | '\u{2190}'..='\u{2193}' | '\u{2212}'
        | '\u{2500}'..='\u{259F}')
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Family {
    Mono,
    Sans,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Font {
    family: Family,
    size: f64,
    bold: bool,
}

/// For text from the trace.
pub(super) const fn mono(size: f64) -> Font {
    Font { family: Family::Mono, size, bold: false }
}

/// For headings and the report's own words.
pub(super) const fn sans(size: f64) -> Font {
    Font { family: Family::Sans, size, bold: false }
}

impl Font {
    pub const fn bold(self) -> Self {
        Font { bold: true, ..self }
    }

    /// Estimated advance of a character in em, before [`FONT_TOLERANCE`].
    fn em(self, c: char) -> f64 {
        let columns = c.width().unwrap_or(0);
        if columns == 0 {
            return 0.0;
        }
        // Emoji are the widest glyphs in common use (1.37 em on Windows).
        if matches!(c, '\u{1F000}'..='\u{1FAFF}' | '\u{2600}'..='\u{27BF}') {
            return 1.3;
        }
        if !has_known_width(c) {
            return match columns {
                1 if c < '\u{2000}' => 0.7,
                _ => 1.0,
            };
        }
        if self.family == Family::Mono {
            return 0.6;
        }
        // The larger of the widths in Segoe UI, Helvetica and San Francisco, roughly.
        let regular = match c {
            'i' | 'j' | 'l' | 'I' | '.' | ',' | ':' | ';' | '\'' | '|' | '!' | ' ' | '·' => 0.29,
            'f' | 'r' | 't' | '(' | ')' | '[' | ']' | '/' | '-' | '"' => 0.39,
            'w' | 'A'..='L' | 'N'..='V' | 'X'..='Z' | '+' | '−' | '=' | '<' | '>' | '×' => 0.74,
            'm' | 'M' | 'W' | '@' | '%' | '…' | '→' | '—' => 1.0,
            '0'..='9' => 0.6,
            _ => 0.57,
        };
        regular + if self.bold { 0.03 } else { 0.0 }
    }

    pub fn width(self, text: &str) -> f64 {
        text.chars().map(|c| self.em(c)).sum::<f64>() * self.size * FONT_TOLERANCE
    }

    /// Cleaned text, shortened with `…` to at most `max` units.
    pub fn fit(self, text: &str, max: f64) -> String {
        let text = clean(text);
        if self.width(&text) <= max {
            return text;
        }
        let mut room = max - self.width("…");
        if room < 0.0 {
            return String::new();
        }
        let mut out = String::new();
        for c in text.chars() {
            room -= self.width(c.encode_utf8(&mut [0; 4]));
            if room < 0.0 {
                break;
            }
            out.push(c);
        }
        out.truncate(out.trim_end_matches([' ', '\u{200D}']).len());
        out.push('…');
        out
    }

    /// Break into at most `max_lines` lines, at spaces where that does not waste much.
    pub fn wrap(self, text: &str, max: f64, max_lines: usize) -> Vec<String> {
        let text = clean(text);
        let mut rest = text.as_str();
        let mut lines = Vec::new();
        while lines.len() + 1 < max_lines && self.width(rest) > max {
            let mut used = 0.0;
            let mut end = 0;
            for (i, c) in rest.char_indices() {
                used += self.width(c.encode_utf8(&mut [0; 4]));
                if used > max {
                    break;
                }
                end = i + c.len_utf8();
            }
            if end == 0 {
                break;
            }
            let space = rest[..end].rfind(' ').filter(|&s| s * 3 > end);
            let end = space.unwrap_or(end);
            lines.push(rest[..end].trim_end().to_string());
            rest = rest[end..].trim_start();
        }
        lines.push(self.fit(rest, max));
        lines
    }
}

/// A piece of text with its own colour.
#[derive(Debug, Clone)]
pub(super) struct Span {
    text: String,
    fill: &'static str,
    /// Extra space in front.
    gap: f64,
    bold: bool,
}

pub(super) fn span(text: impl Into<String>, fill: &'static str) -> Span {
    Span { text: text.into(), fill, gap: 0.0, bold: false }
}

impl Span {
    pub fn gap(self, gap: f64) -> Self {
        Span { gap, ..self }
    }

    pub fn bold(self) -> Self {
        Span { bold: true, ..self }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Anchor {
    Start,
    Middle,
    End,
}

/// The body of a card. Its height is only known once everything was drawn.
pub(super) struct Canvas {
    body: String,
    /// Prefix of all element ids, so that several cards can be inlined in one page.
    prefix: String,
    clips: usize,
}

impl Canvas {
    /// `id` tells this card from others, e.g. the trace id.
    pub fn new(id: &str) -> Self {
        let id: String =
            id.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').take(48).collect();
        Self { body: String::new(), prefix: format!("lagtree-{id}"), clips: 0 }
    }

    pub fn rect(&mut self, (x, y): (f64, f64), (w, h): (f64, f64), radius: f64, attrs: &str) {
        let _ = write!(
            self.body,
            "<rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\"",
            num(x),
            num(y),
            num(w.max(0.0)),
            num(h.max(0.0)),
        );
        if radius > 0.0 {
            let _ = write!(self.body, " rx=\"{}\"", num(radius));
        }
        let _ = writeln!(self.body, " {attrs}/>");
    }

    pub fn circle(&mut self, (x, y): (f64, f64), radius: f64, attrs: &str) {
        let _ = writeln!(
            self.body,
            "<circle cx=\"{}\" cy=\"{}\" r=\"{}\" {attrs}/>",
            num(x),
            num(y),
            num(radius)
        );
    }

    /// `data` must be built from [`num`]s.
    pub fn path(&mut self, data: &str, attrs: &str) {
        if !data.is_empty() {
            let _ = writeln!(self.body, "<path d=\"{data}\" {attrs}/>");
        }
    }

    pub fn horizontal_rule(&mut self, y: f64) {
        let data = format!("M{} {}H{}", num(LEFT), num(y), num(RIGHT));
        self.path(&data, &format!("stroke=\"{}\"", color::GRID));
    }

    /// Small triangle pointing in the direction of a change, centred on `(x, y)`.
    pub fn arrow(&mut self, (x, y): (f64, f64), up: bool, fill: &str) {
        let (base, tip) = if up { (y + 3.0, y - 3.5) } else { (y - 3.0, y + 3.5) };
        let data =
            format!("M{} {}H{}L{} {}Z", num(x - 4.0), num(base), num(x + 4.0), num(x), num(tip));
        self.path(&data, &format!("fill=\"{fill}\""));
    }

    pub fn text(&mut self, at: (f64, f64), font: Font, anchor: Anchor, text: &str, fill: &str) {
        self.open_text(at, font, anchor, fill);
        self.push_span(text, "");
        self.body.push_str("</text>\n");
    }

    /// Consecutive spans on one line that should take at most `max` units. Shortening is
    /// up to the caller; this only clips glyphs that are wider than expected.
    pub fn spans(
        &mut self,
        (x, y): (f64, f64),
        max: f64,
        font: Font,
        anchor: Anchor,
        spans: &[Span],
    ) {
        let clip = spans.iter().any(|s| !clean(&s.text).chars().all(has_known_width));
        if clip {
            let left = match anchor {
                Anchor::Start => x,
                Anchor::Middle => x - max / 2.0,
                Anchor::End => x - max,
            };
            let id = format!("{}-{}", self.prefix, self.clips);
            self.clips += 1;
            let _ = write!(self.body, "<clipPath id=\"{id}\">");
            self.rect((left, y - font.size * 1.2), (max, font.size * 1.65), 0.0, "");
            let _ = writeln!(self.body, "</clipPath>\n<g clip-path=\"url(#{id})\">");
        }
        self.open_text((x, y), font, anchor, color::TEXT);
        for s in spans.iter().filter(|s| !s.text.is_empty()) {
            let mut attrs = format!(" fill=\"{}\"", s.fill);
            if s.gap > 0.0 {
                let _ = write!(attrs, " dx=\"{}\"", num(s.gap));
            }
            if s.bold {
                attrs.push_str(" font-weight=\"600\"");
            }
            self.push_span(&s.text, &attrs);
        }
        self.body.push_str("</text>\n");
        if clip {
            self.body.push_str("</g>\n");
        }
    }

    fn open_text(&mut self, (x, y): (f64, f64), font: Font, anchor: Anchor, fill: &str) {
        let _ = write!(
            self.body,
            "<text x=\"{}\" y=\"{}\" font-size=\"{}\" fill=\"{fill}\"",
            num(x),
            num(y),
            num(font.size)
        );
        // Monospace is the default of the document.
        if font.family == Family::Sans {
            let _ = write!(self.body, " font-family=\"{SANS}\"");
        }
        if font.bold {
            self.body.push_str(" font-weight=\"600\"");
        }
        self.body.push_str(match anchor {
            Anchor::Start => ">",
            Anchor::Middle => " text-anchor=\"middle\">",
            Anchor::End => " text-anchor=\"end\">",
        });
    }

    fn push_span(&mut self, text: &str, attrs: &str) {
        let content = escape(text);
        // `plaintext` isolates the span and takes its direction from its first letter.
        // Setting `direction` instead would also swap the sides of `text-anchor`.
        let bidi = if text.chars().any(is_rtl) { " unicode-bidi=\"plaintext\"" } else { "" };
        if attrs.is_empty() && bidi.is_empty() {
            self.body.push_str(&content);
        } else {
            let _ = write!(self.body, "<tspan{attrs}{bidi}>{content}</tspan>");
        }
    }

    /// Put the card around the body. `title` and `description` are for screen readers.
    pub fn finish(self, height: f64, title: &str, description: &str) -> String {
        let (w, h, id) = (num(WIDTH), num(height.ceil()), &self.prefix);
        let mut out = format!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{w}\" height=\"{h}\" \
             viewBox=\"0 0 {w} {h}\" role=\"img\" direction=\"ltr\" \
             aria-labelledby=\"{id}-title {id}-desc\" font-family=\"{MONO}\" fill=\"none\">\n\
             <title id=\"{id}-title\">{}</title>\n<desc id=\"{id}-desc\">{}</desc>\n",
            escape(title),
            escape(description)
        );
        let _ = writeln!(
            out,
            "<rect x=\"0.5\" y=\"0.5\" width=\"{}\" height=\"{}\" rx=\"12\" fill=\"{}\" \
             stroke=\"{}\"/>",
            num(WIDTH - 1.0),
            num(height.ceil() - 1.0),
            color::CARD,
            color::BORDER
        );
        out.push_str(&self.body);
        out.push_str("</svg>\n");
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_markup_and_drops_illegal_characters() {
        assert_eq!(escape("a<b>&\"c\"'d'"), "a&lt;b&gt;&amp;&quot;c&quot;&#39;d&#39;");
        assert_eq!(escape("\0a\x08\x1b[0mb\u{80}\u{7f}c\u{fffe}\u{ffff}\u{1ffff}"), "a[0mbc");
        assert_eq!(escape("a\u{202e}b\u{2066}c\u{2069}"), "abc");
        assert_eq!(escape("  a\t\r\n b\u{2028}c "), "a b c");
        assert_eq!(escape("שלום 日本 🦀"), "שלום 日本 🦀");
    }

    #[test]
    fn limits_stacked_marks() {
        let zalgo = format!("a{}b", "\u{301}".repeat(200));
        assert_eq!(clean(&zalgo).chars().count(), 2 + MAX_MARKS);
    }

    #[test]
    fn numbers_are_always_finite() {
        for (v, want) in [
            (1.0, "1"),
            (1.25, "1.3"),
            (-0.01, "0"),
            (f64::NAN, "0"),
            (f64::INFINITY, "0"),
            (f64::NEG_INFINITY, "0"),
        ] {
            assert_eq!(num(v), want);
        }
    }

    #[test]
    fn fitted_text_fits() {
        for font in [mono(13.0), sans(13.0), sans(40.0).bold()] {
            for text in ["", "short", &"W".repeat(300), &"日本語".repeat(60), &"🦀 ".repeat(80)]
            {
                for max in [0.0, 5.0, 40.0, 300.0] {
                    let fitted = font.fit(text, max);
                    assert!(font.width(&fitted) <= max + 1e-6, "{text:?} in {max}: {fitted:?}");
                }
            }
        }
        assert_eq!(mono(10.0).fit("abcdef", 6.48 * 4.0 + 0.1), "abc…");
        assert_eq!(mono(10.0).fit("abcd", 6.48 * 4.0 + 0.1), "abcd");
    }

    #[test]
    fn wraps_at_spaces_when_reasonable() {
        let font = mono(10.0);
        let columns = |n: f64| n * 6.48 + 0.1;
        assert_eq!(font.wrap("one", columns(9.0), 2), ["one"]);
        assert_eq!(font.wrap("npm run build", columns(9.0), 2), ["npm run", "build"]);
        assert_eq!(font.wrap("abcdefghijkl", columns(8.0), 2), ["abcdefgh", "ijkl"]);
        assert_eq!(font.wrap("a bcdefghijklmnopq", columns(8.0), 2), ["a bcdefg", "hijklmn…"]);
        assert_eq!(font.wrap("abc", 0.0, 3), [""]);
    }

    #[test]
    fn clips_only_unpredictable_glyphs() {
        let mut c = Canvas::new("x");
        c.spans((0.0, 20.0), 100.0, mono(13.0), Anchor::Start, &[span("plain → ×2…", "red")]);
        assert!(!c.body.contains("clipPath"));
        c.spans((0.0, 20.0), 100.0, mono(13.0), Anchor::Start, &[span("﷽", "red")]);
        assert!(c.body.contains("<clipPath id=\"lagtree-x-0\">"));
    }

    #[test]
    fn isolates_right_to_left_text() {
        let mut c = Canvas::new("x");
        let spans = [span("שלום (a)", "red"), span("×2", "blue")];
        c.spans((0.0, 20.0), 100.0, mono(13.0), Anchor::Start, &spans);
        assert!(c.body.contains("<tspan fill=\"red\" unicode-bidi=\"plaintext\">שלום (a)</tspan>"));
        assert!(c.body.contains("<tspan fill=\"blue\">×2</tspan>"));
    }
}

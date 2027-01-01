//! Reports for GitHub comments and job summaries.
//!
//! These end up in public places. Text from the traced command therefore only appears in
//! code spans and code blocks, where it can neither format anything nor mention anybody,
//! and the paths that are part of a trace are shortened.

use super::format::{clean_text, duration, duration_change, percent_change};
use super::terminal::{self, Style};
use super::ReportOptions;
use crate::analyze::{self, Waterfall};
use crate::diff::{Delta, StallDiff, TraceDiff};
use crate::model::{StallEvent, Trace};
use crate::stream::truncate_display_width;

const PROJECT_URL: &str = "https://github.com/Noamcelermajer/lagtree";
/// Fits into a GitHub comment without a scroll bar.
const BLOCK_WIDTH: usize = 98;
/// Columns of a command or an output line outside the code block.
const COMMAND_WIDTH: usize = 120;
const LINE_WIDTH: usize = 60;
const NAME_WIDTH: usize = 40;

pub fn report(trace: &Trace, opts: &ReportOptions) -> String {
    let waterfall = analyze::waterfall(trace, opts.collapse, opts.max_lanes);
    comment(trace, waterfall, opts.max_stalls)
}

fn comment(trace: &Trace, waterfall: Waterfall, max_stalls: usize) -> String {
    let paths = Paths::of(trace);
    let mut blocks = vec![headline(trace, &paths), totals_line(trace)];
    blocks.extend(terminal::runs_text(trace));

    let stalls: Vec<StallEvent> = terminal::longest_stalls(trace, max_stalls)
        .into_iter()
        .map(|s| paths.shorten_stall(s))
        .collect();
    blocks.extend(waterfall_block(trace.wall_ms, waterfall, &stalls, &paths));
    if !stalls.is_empty() {
        blocks.push(format!("Longest waits for output:\n\n{}", stall_table(&stalls)));
    } else if trace.stalls.is_empty() {
        blocks.push(sentence(terminal::no_stalls_text(trace)));
    }
    blocks.push(footer(trace));
    join(blocks)
}

pub fn diff_report(diff: &TraceDiff, opts: &ReportOptions) -> String {
    let mut blocks = vec![diff_headline(diff)];
    for warning in terminal::diff_warnings(diff) {
        blocks.push(format!("**Warning:** {}", escape(&warning)));
    }
    blocks.push(diff_totals(diff));
    blocks.extend(diff_groups(diff, opts.max_lanes));
    blocks.extend(diff_stalls(diff, opts.max_stalls));
    let note = escape(&clean_text(&diff.confidence_note()));
    if !note.is_empty() {
        blocks.push(format!("> {note}"));
    }
    blocks.push(format!(
        "<sub>Runs {} and {} · [lagtree]({PROJECT_URL})</sub>",
        code(&diff.before.id, NAME_WIDTH),
        code(&diff.after.id, NAME_WIDTH)
    ));
    join(blocks)
}

fn join(blocks: Vec<String>) -> String {
    let mut out = blocks.join("\n\n");
    out.push('\n');
    out
}

// Single run

fn headline(trace: &Trace, paths: &Paths) -> String {
    let command = code(&paths.shorten(&short_program(&trace.command_line())), COMMAND_WIDTH);
    let wall = duration(trace.wall_ms);
    if trace.interrupted {
        format!("**{command} was interrupted after {wall}**")
    } else if trace.exit_code != 0 {
        format!("**{command} failed with {} after {wall}**", terminal::exit_text(trace.exit_code))
    } else {
        format!("**{command} finished in {wall}** (exit 0)")
    }
}

fn totals_line(trace: &Trace) -> String {
    let style = Style::plain(usize::MAX);
    let facts: Vec<String> =
        terminal::totals(trace).iter().map(|fact| fact.render(style)).collect();
    facts.join(" · ")
}

fn waterfall_block(
    wall_ms: f64,
    mut waterfall: Waterfall,
    stalls: &[StallEvent],
    paths: &Paths,
) -> Option<String> {
    if !terminal::worth_drawing(&waterfall) {
        return None;
    }
    for lane in &mut waterfall.lanes {
        lane.name = paths.shorten(&lane.name);
        lane.detail = lane.detail.as_ref().map(|d| paths.shorten(d));
    }
    let style = Style::plain(BLOCK_WIDTH);
    let stalls: Vec<&StallEvent> = stalls.iter().collect();
    let mut lines: Vec<String> = terminal::chart(wall_ms, &waterfall, &stalls, style)
        .iter()
        .map(|row| row.render(style))
        .collect();
    lines.extend(terminal::hidden_text(&waterfall));
    Some(code_block(&lines.join("\n")))
}

fn stall_table(stalls: &[StallEvent]) -> String {
    let rows = stalls.iter().enumerate().map(|(i, s)| {
        let style = Style::plain(usize::MAX);
        vec![
            (i + 1).to_string(),
            duration(s.duration_ms),
            culprit_cell(s, style),
            terminal::hint_text(s, usize::MAX),
            format!("{} → {}", line_cell(&s.after_line), line_cell(&s.before_line)),
        ]
    });
    table(&["#", "Wait", "Running", "Activity", "Between"], &[0, 1], rows)
}

fn culprit_cell(stall: &StallEvent, style: Style) -> String {
    if stall.active_processes.is_empty() {
        return "no process captured".into();
    }
    cell(&terminal::culprits(&stall.active_processes, NAME_WIDTH, style), NAME_WIDTH)
}

fn line_cell(line: &str) -> String {
    match line {
        "(start)" => "start".into(),
        "(exit)" => "exit".into(),
        _ => cell(line, LINE_WIDTH),
    }
}

fn footer(trace: &Trace) -> String {
    let mut facts: Vec<String> =
        terminal::capture_notes(trace).iter().map(|note| escape(note)).collect();
    if !trace.warnings.is_empty() {
        // Their texts may contain paths.
        facts.push(terminal::count(trace.warnings.len(), "capture warning"));
    }
    facts.push(format!("captured by {}", trace.capture_method.label()));
    let is_version = |c: &char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+');
    let version: String = trace.tool_version.chars().filter(is_version).take(20).collect();
    facts.push(format!("[lagtree]({PROJECT_URL}) {version}"));
    format!("<sub>{}</sub>", sentence_case(&facts.join(" · ")))
}

// Comparison

fn diff_headline(diff: &TraceDiff) -> String {
    let wall = format!("{} → {}", duration(diff.wall_ms.before), duration(diff.wall_ms.after));
    let verdict = terminal::wall_verdict(&diff.wall_ms);
    let command = |command: &str| code(&hide_home(&short_program(command)), COMMAND_WIDTH);
    let after = command(&diff.after.command);
    if diff.same_command {
        format!("**{after}: {verdict}**, {wall}")
    } else {
        format!(
            "**{verdict}**, {wall}\n\nBefore: {}\\\nAfter: {after}",
            command(&diff.before.command)
        )
    }
}

fn diff_totals(diff: &TraceDiff) -> String {
    let change = |d: &Delta| match d.percent() {
        Some(p) => format!("{} ({})", duration_change(d.change()), percent_change(p)),
        None => duration_change(d.change()),
    };
    let title = |side: &str, runs: usize| match runs {
        0 | 1 => side.to_string(),
        n => format!("{side} (median of {n})"),
    };
    let mut rows = vec![vec![
        "**Wall time**".to_string(),
        duration(diff.wall_ms.before),
        duration(diff.wall_ms.after),
        change(&diff.wall_ms),
    ]];
    rows.extend(terminal::total_rows(diff).into_iter().map(|[title, before, after, change]| {
        let single = if title == "peak RSS" { " (largest process)" } else { "" };
        vec![sentence_case(&title) + single, before, after, change]
    }));
    if diff.before.exit_code != diff.after.exit_code {
        rows.push(vec![
            "Exit code".into(),
            diff.before.exit_code.to_string(),
            diff.after.exit_code.to_string(),
            String::new(),
        ]);
    }
    let (before, after) = (title("Before", diff.before.runs), title("After", diff.after.runs));
    table(&["", &before, &after, "Change"], &[1, 2, 3], rows)
}

fn diff_groups(diff: &TraceDiff, max: usize) -> Option<String> {
    let groups = terminal::changed_groups(diff, max);
    let time = |count: usize, ms: f64| if count > 0 { duration(ms) } else { "–".into() };
    let rows = groups.iter().map(|g| {
        vec![
            cell(&hide_home(&g.name), NAME_WIDTH) + &terminal::group_count(g, '×', "→"),
            time(g.count.0, g.busy_ms.before),
            time(g.count.1, g.busy_ms.after),
            format!("{} {}", duration_change(g.busy_ms.change()), terminal::group_word(g)),
        ]
    });
    let table = table(&["Running time", "Before", "After", "Change"], &[1, 2, 3], rows);
    (!groups.is_empty()).then_some(table)
}

fn diff_stalls(diff: &TraceDiff, max: usize) -> Option<String> {
    let stalls = terminal::changed_stalls(diff, max);
    let time = |ms: Option<f64>| ms.map_or("–".into(), duration);
    let change = |s: &StallDiff| s.after_ms.unwrap_or(0.0) - s.before_ms.unwrap_or(0.0);
    let rows = stalls.iter().map(|s| {
        vec![
            line_cell(&hide_home(&s.waiting_for)),
            s.culprit.as_ref().map_or(String::new(), |c| cell(&hide_home(c), NAME_WIDTH)),
            time(s.before_ms),
            time(s.after_ms),
            format!("{} {}", duration_change(change(s)), terminal::stall_word(s)),
        ]
    });
    let heads = ["Wait for output", "Running", "Before", "After", "Change"];
    let table = table(&heads, &[2, 3, 4], rows);
    (!stalls.is_empty()).then_some(table)
}

// Markdown building blocks

/// `right` lists the right-aligned columns.
fn table<R>(heads: &[&str], right: &[usize], rows: R) -> String
where
    R: IntoIterator<Item = Vec<String>>,
{
    let line = |cells: &[String]| format!("| {} |", cells.join(" | "));
    let heads: Vec<String> = heads.iter().map(|h| h.to_string()).collect();
    let align: Vec<String> = (0..heads.len())
        .map(|i| if right.contains(&i) { "---:".into() } else { "---".into() })
        .collect();
    let mut lines = vec![line(&heads), line(&align)];
    lines.extend(rows.into_iter().map(|cells| line(&cells)));
    lines.join("\n")
}

/// Text in a code span that ends where we want it to end: the delimiter is longer than
/// any run of backticks inside.
fn code(text: &str, max: usize) -> String {
    let text = truncate_display_width(&clean_text(text), max);
    if text.is_empty() {
        return "(empty)".into();
    }
    let fence = "`".repeat(longest_backtick_run(&text) + 1);
    let pad = if text.starts_with('`') || text.ends_with('`') { " " } else { "" };
    format!("{fence}{pad}{text}{pad}{fence}")
}

/// A code span inside a table, where a pipe would end the cell even within code.
fn cell(text: &str, max: usize) -> String {
    // The first replacement keeps a backslash in the text from undoing the escape.
    code(text, max).replace("\\|", "\\¦").replace('|', "\\|")
}

fn code_block(text: &str) -> String {
    let fence = "`".repeat((longest_backtick_run(text) + 1).max(3));
    format!("{fence}text\n{text}\n{fence}")
}

fn longest_backtick_run(text: &str) -> usize {
    text.split(|c| c != '`').map(str::len).max().unwrap_or(0)
}

/// Make text show up literally outside of code.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '|' | '&' | '#' | '~' => {
                out.push('\\');
                out.push(c);
            }
            // An escaped @ still mentions people, one in a code span does not.
            '@' => out.push_str("`@`"),
            _ => out.push(c),
        }
    }
    out
}

fn sentence_case(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or(String::new(), |c| c.to_uppercase().chain(chars).collect())
}

fn sentence(text: &str) -> String {
    format!("{}.", sentence_case(text))
}

// Paths

/// The absolute paths a trace contains, and what to show instead.
struct Paths(Vec<(String, String)>);

impl Paths {
    fn of(trace: &Trace) -> Self {
        let mut paths: Vec<(String, String)> = Vec::new();
        let mut add = |path: &str, short: &str| {
            let path = path.trim_end_matches(['/', '\\']);
            // Programs on Windows print both kinds of separators.
            for path in [path.to_string(), path.replace('\\', "/")] {
                if is_absolute(&path) && !paths.iter().any(|(p, _)| *p == path) {
                    paths.push((path, short.to_string()));
                }
            }
        };
        for p in &trace.processes {
            add(&p.exe_path, file_name(&p.exe_path));
        }
        add(&trace.cwd, ".");
        // Longer ones first, they may contain the shorter ones.
        paths.sort_by_key(|(path, _)| std::cmp::Reverse(path.len()));
        Self(paths)
    }

    fn shorten(&self, text: &str) -> String {
        let shorter = self.0.iter().fold(text.to_string(), |t, (p, s)| replace_path(&t, p, s));
        hide_home(&shorter)
    }

    fn shorten_stall(&self, stall: &StallEvent) -> StallEvent {
        let mut stall = stall.clone();
        stall.after_line = self.shorten(&stall.after_line);
        stall.before_line = self.shorten(&stall.before_line);
        for p in &mut stall.active_processes {
            p.name = self.shorten(&p.name);
            p.detail = p.detail.as_ref().map(|d| self.shorten(d));
        }
        stall
    }
}

/// True for paths with at least one component below the root.
fn is_absolute(path: &str) -> bool {
    let mut chars = path.chars();
    match (chars.next(), chars.next(), chars.next(), chars.next()) {
        (Some('/' | '\\'), Some(_), _, _) => true,
        (Some(drive), Some(':'), Some('/' | '\\'), Some(_)) => drive.is_ascii_alphabetic(),
        _ => false,
    }
}

fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// Replace whole occurrences of `path`, but not `/work/app` in `/work/app2`.
fn replace_path(text: &str, path: &str, short: &str) -> String {
    let in_name = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-');
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(path) {
        let (head, tail) = rest.split_at(at);
        let tail = &tail[path.len()..];
        out.push_str(head);
        let inside = out.ends_with(in_name) || tail.starts_with(in_name);
        out.push_str(if inside { path } else { short });
        rest = tail;
    }
    out.push_str(rest);
    out
}

/// Replace home directories by `~`, they contain the name of a person.
fn hide_home(text: &str) -> String {
    const PARENTS: [&str; 4] = ["/home/", "/Users/", "\\Users\\", "\\\\Users\\\\"];
    let mut text = text.to_string();
    for parent in PARENTS {
        let mut from = 0;
        while let Some(at) = text[from..].find(parent).map(|i| i + from) {
            let name = at + parent.len();
            let is_end = |c: char| matches!(c, '/' | '\\' | '"' | '\'' | ':' | ')' | ' ');
            let end = text[name..].find(is_end).map_or(text.len(), |i| i + name);
            if end == name {
                from = name;
                continue;
            }
            let bytes = text.as_bytes();
            let has_drive = at >= 2 && bytes[at - 1] == b':' && bytes[at - 2].is_ascii_alphabetic();
            let start = if has_drive { at - 2 } else { at };
            text.replace_range(start..end, "~");
            from = start + 1;
        }
    }
    text
}

/// The command without the directory of an absolute program path.
fn short_program(command: &str) -> String {
    let (program, rest) = match command.strip_prefix('"').and_then(|c| c.split_once('"')) {
        Some(parts) => parts,
        None => command.split_at(command.find(' ').unwrap_or(command.len())),
    };
    if !is_absolute(program) {
        return command.to_string();
    }
    let name = file_name(program);
    if name.contains(' ') {
        format!("\"{name}\"{rest}")
    } else {
        format!("{name}{rest}")
    }
}

#[cfg(test)]
mod tests {
    use super::super::terminal::fixtures::*;
    use super::*;
    use crate::testdata::build_trace;
    use unicode_width::UnicodeWidthStr;

    fn build_comment() -> String {
        comment(&build_trace(), build_waterfall(), 5)
    }

    /// Everything outside of code blocks and code spans, following the CommonMark rule
    /// that a span ends at the next run of backticks of the same length.
    fn outside_code(markdown: &str) -> String {
        let mut out = String::new();
        let mut block: Option<usize> = None;
        for line in markdown.lines() {
            let ticks = line.len() - line.trim_start_matches('`').len();
            match block {
                Some(n) => {
                    if ticks >= n && line.len() == ticks {
                        block = None;
                    }
                    continue;
                }
                None if ticks >= 3 && !line[ticks..].contains('`') => {
                    block = Some(ticks);
                    continue;
                }
                None => {}
            }
            let mut rest = line;
            while let Some(start) = rest.find('`') {
                out.push_str(&rest[..start]);
                let span = &rest[start..];
                let n = span.len() - span.trim_start_matches('`').len();
                let body = &span[n..];
                let end = runs_of_backticks(body).find(|(_, len)| *len == n);
                let (at, len) = end.unwrap_or_else(|| panic!("open code span in {line}"));
                rest = &body[at + len..];
            }
            out.push_str(rest);
            out.push('\n');
        }
        assert_eq!(block, None, "open code block in\n{markdown}");
        out
    }

    fn runs_of_backticks(text: &str) -> impl Iterator<Item = (usize, usize)> + '_ {
        let starts = text.match_indices('`').map(|(i, _)| i);
        starts
            .filter(|&i| !text[..i].ends_with('`'))
            .map(|i| (i, text[i..].len() - text[i..].trim_start_matches('`').len()))
    }

    /// Cells as GitHub splits them: every pipe without a backslash in front counts.
    fn cells(row: &str) -> usize {
        let pipes = row.match_indices('|').filter(|(i, _)| !row[..*i].ends_with('\\'));
        pipes.count() - 1
    }

    fn check_tables(markdown: &str) {
        let mut columns = None;
        for line in markdown.lines() {
            if !line.starts_with("| ") {
                columns = None;
                continue;
            }
            assert_eq!(*columns.get_or_insert(cells(line)), cells(line), "{line}");
        }
    }

    #[test]
    fn comment_states_the_facts() {
        let text = build_comment();
        assert!(text.starts_with("**`cargo build` finished in 12.0s** (exit 0)\n\n"), "{text}");
        for fact in [
            "20 processes · CPU ",
            "peak RSS 812 MB (largest process)",
            "```text\nwaterfall ",
            "| 1 | 3.59s | `rustc · app` | ",
            "| `Compiling app v0.1.0` → ``Finished `dev` profile in 11.98s`` |",
            "win32-job-iocp (exact)",
            "[lagtree](https://github.com/Noamcelermajer/lagtree) 0.1.0</sub>\n",
        ] {
            assert!(text.contains(fact), "{fact:?} is missing in\n{text}");
        }
        assert!(text.lines().all(|l| !l.contains('█') || l.width() < 100), "{text}");
        check_tables(&text);
    }

    #[test]
    fn outcomes_are_explicit() {
        let mut trace = build_trace();
        trace.exit_code = 3;
        trace.stalls.clear();
        let text = comment(&trace, Waterfall::default(), 5);
        assert!(text.starts_with("**`cargo build` failed with exit 3 after 12.0s**\n"), "{text}");
        assert!(text.contains("\n\nNo waits for output above the threshold.\n\n"), "{text}");
        assert!(!text.contains("```") && !text.contains("| #"), "{text}");
        trace.interrupted = true;
        let text = report(&trace, &ReportOptions::default());
        assert!(text.starts_with("**`cargo build` was interrupted after 12.0s**\n"), "{text}");
    }

    #[test]
    fn hostile_text_stays_inside_code() {
        for text in HOSTILE.into_iter().chain(["|", "\\", "\\|`", "`", "@me"]) {
            let (trace, waterfall) = hostile(text);
            let mut diff = diff_of(text);
            diff.before.id = text.into();
            let mut reports =
                vec![comment(&trace, waterfall, 5), diff_report(&diff, &ReportOptions::default())];
            diff.same_command = false;
            reports.push(diff_report(&diff, &ReportOptions::default()));
            for report in reports {
                check_tables(&report);
                assert!(!report.contains(|c: char| c.is_control() && c != '\n'), "{report:?}");
                let outside = outside_code(&report).replace("<sub>", "").replace("</sub>", "");
                let outside = outside.replace("\\<", "").replace("\\>", "");
                for bad in ["<", "@", "everyone</", "日本", "שלום", "](u)"] {
                    assert!(!outside.contains(bad), "{bad:?} got out of the code in\n{report}");
                }
            }
        }
    }

    #[test]
    fn code_spans_contain_their_text() {
        for (text, want) in [
            ("plain", "`plain`"),
            ("a `b` c", "``a `b` c``"),
            ("`b`", "`` `b` ``"),
            ("``", "``` `` ```"),
            (" \n ", "(empty)"),
        ] {
            assert_eq!(code(text, 80), want);
        }
        assert_eq!(code("abcdef", 4), "`abc…`");
        assert_eq!(cell("a|b", 80), "`a\\|b`");
        assert_eq!(cell("a\\|b||", 80), "`a\\¦b\\|\\|`");
        assert_eq!(code_block("x ```` y"), "`````text\nx ```` y\n`````");
    }

    #[test]
    fn plain_text_is_escaped() {
        assert_eq!(escape("a_b <i> *x* @me |"), "a\\_b \\<i\\> \\*x\\* `@`me \\|");
        assert_eq!(sentence("no waits"), "No waits.");
    }

    #[test]
    fn private_paths_are_not_published() {
        let mut trace = build_trace();
        trace.cwd = r"C:\Users\jane\work\app".into();
        trace.command =
            vec![r"C:\Program Files\nodejs\node.exe".into(), r"C:\Users\jane\x.js".into()];
        trace.processes[1].exe_path = r"D:\tools\git\bin\git.exe".into();
        trace.warnings = vec![r"C:\Users\jane\log could not be read".into()];
        trace.stalls[0].after_line = r"Compiling app (C:\Users\jane\work\app)".into();
        trace.stalls[0].before_line = r"from C:/Users/jane/work/app/src and /home/jane/lib".into();
        trace.stalls[1].after_line = r"running D:\tools\git\bin\git.exe fetch".into();
        let mut waterfall = build_waterfall();
        waterfall.lanes[2].detail = Some("C:/Users/jane/work/app/lib.rs".into());
        let text = comment(&trace, waterfall, 5);
        for private in ["jane", r"work\app", "work/app", "Program Files", "tools", "/usr/bin"] {
            assert!(!text.contains(private), "{private:?} in\n{text}");
        }
        for short in [
            r"**`node.exe ~\x.js` finished",
            "`Compiling app (.)`",
            "`from ./src and ~/lib`",
            "`running git.exe fetch`",
            "· ./lib.rs",
            "1 capture warning ",
        ] {
            assert!(text.contains(short), "{short:?} is missing in\n{text}");
        }
    }

    #[test]
    fn only_whole_paths_are_replaced() {
        assert_eq!(
            replace_path("/work/app /work/app2 /work/app/x", "/work/app", "."),
            ". /work/app2 ./x"
        );
        assert_eq!(replace_path("my/work/app", "/work/app", "."), "my/work/app");
        assert_eq!(hide_home("/home/"), "/home/");
        assert_eq!(hide_home(r"C:\Users\"), r"C:\Users\");
        assert_eq!(hide_home(r#""C:\\Users\\me\\a" /Users/me: no"#), r#""~\\a" ~: no"#);
        assert_eq!(hide_home("שלום/home/me/日本"), "שלום~/日本");
        assert!(!is_absolute("/") && !is_absolute(r"C:\") && !is_absolute("a/b"));
        assert_eq!(short_program("./build.sh /x"), "./build.sh /x");
        assert_eq!(short_program("/usr/bin/make all"), "make all");
        assert_eq!(short_program(r#""C:\my tools\my make.exe" all"#), "\"my make.exe\" all");
    }

    #[test]
    fn diff_comment() {
        let mut diff = diff_of("cargo build");
        let text = diff_report(&diff, &ReportOptions::default());
        assert!(
            text.starts_with("**`cargo build`: 4.40s faster (-36.7%)**, 12.0s → 7.60s\n"),
            "{text}"
        );
        for row in [
            "| **Wall time** | 12.0s | 7.60s | -4.40s (-36.7%) |",
            "| Peak RSS (largest process) | 954 MB | 954 MB | +0.0% |",
            "| Processes | 20 | 19 | -1 |",
            "| `git fetch` | 2.48s | – | -2.48s gone |",
            "| `rustc` ×17→16 | 7.00s | 9.00s | +2.00s slower |",
            "| exit |  | – | 900ms | +900ms new |",
        ] {
            assert!(text.contains(row), "{row:?} is missing in\n{text}");
        }
        assert!(!text.contains("Warning") && !text.contains("Exit code"), "{text}");
        check_tables(&text);

        diff.same_command = false;
        diff.before.command = "/opt/bin/cargo b".into();
        diff.after.exit_code = 1;
        diff.after.runs = 5;
        let text = diff_report(&diff, &ReportOptions::default());
        assert!(text.contains("Before: `cargo b`\\\nAfter: `cargo build`"), "{text}");
        assert!(text.contains("**Warning:** the two runs used different commands"), "{text}");
        assert!(text.contains("| Exit code | 0 | 1 |"), "{text}");
        assert!(text.contains("| After (median of 5) |"), "{text}");
    }
}

//! Reports for GitHub comments and job summaries.
//!
//! These end up in public places. Text from the traced command therefore only appears in
//! code spans and code blocks, where it can neither format anything nor mention anybody,
//! and the paths that are part of a trace are shortened.

use super::format::{clean_text, duration, duration_change, percent_change};
use super::paths::{hide_paths, public_command};
use super::terminal::{self, Style};
use super::ReportOptions;
use crate::analyze::{self, Waterfall};
use crate::diff::{Delta, TraceDiff};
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
    let mut blocks = vec![headline(trace), totals_line(trace)];
    blocks.extend(terminal::runs_text(trace));

    let stalls: Vec<StallEvent> = terminal::longest_stalls(trace, max_stalls)
        .into_iter()
        .map(|s| public_stall(s, &trace.cwd))
        .collect();
    blocks.extend(waterfall_block(trace, waterfall, &stalls));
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

fn headline(trace: &Trace) -> String {
    let command = code(&public_command(&trace.command_line(), &trace.cwd), COMMAND_WIDTH);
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
    trace: &Trace,
    mut waterfall: Waterfall,
    stalls: &[StallEvent],
) -> Option<String> {
    if !terminal::worth_drawing(&waterfall) {
        return None;
    }
    for lane in &mut waterfall.lanes {
        lane.name = hide_paths(&lane.name, &trace.cwd);
        lane.detail = lane.detail.as_ref().map(|d| hide_paths(d, &trace.cwd));
    }
    let style = Style::plain(BLOCK_WIDTH);
    let stalls: Vec<&StallEvent> = stalls.iter().collect();
    let chart = terminal::chart(trace.wall_ms, trace.cpus, &waterfall, &stalls, style);
    let mut lines: Vec<String> = chart.iter().map(|row| row.render(style)).collect();
    lines.extend(terminal::hidden_text(&waterfall));
    Some(code_block(&lines.join("\n")))
}

fn stall_table(stalls: &[StallEvent]) -> String {
    let rows = stalls.iter().enumerate().map(|(i, s)| {
        let previous = line_cell(s.previous_line.as_deref(), "start");
        let next = line_cell(s.next_line.as_deref(), "exit");
        let style = Style::plain(usize::MAX);
        vec![
            (i + 1).to_string(),
            duration(s.duration_ms),
            culprit_cell(s, style),
            terminal::hint_forms(s).into_iter().next().unwrap_or("–".into()),
            format!("{previous} → {next}"),
        ]
    });
    table(&["#", "Wait", "Running", "Activity", "Between"], &[0, 1], rows)
}

fn culprit_cell(stall: &StallEvent, style: Style) -> String {
    if stall.active_processes.is_empty() {
        return "no process captured".into();
    }
    cell(&terminal::culprits(stall, NAME_WIDTH, style), NAME_WIDTH)
}

/// A line of output, or `end` for one of the two ends of the run.
fn line_cell(line: Option<&str>, end: &str) -> String {
    line.map_or(end.into(), |line| cell(line, LINE_WIDTH))
}

fn footer(trace: &Trace) -> String {
    let mut facts: Vec<String> =
        terminal::capture_notes(trace).iter().map(|note| escape(note)).collect();
    if !trace.warnings.is_empty() {
        // Their texts may contain paths.
        facts.push(terminal::count(trace.warnings.len(), "capture warning"));
    }
    facts.push(format!("captured by {}", trace.capture_method.label()));
    facts.push(format!("[lagtree]({PROJECT_URL}) {}", trace.tool_version).trim_end().into());
    format!("<sub>{}</sub>", sentence_case(&facts.join(" · ")))
}

// Comparison

fn diff_headline(diff: &TraceDiff) -> String {
    let wall = format!("{} → {}", duration(diff.wall_ms.before), duration(diff.wall_ms.after));
    let mut verdict = terminal::wall_verdict(&diff.wall_ms);
    if let Some(doubt) = terminal::doubt(diff.confidence) {
        verdict = format!("{verdict}, {doubt}");
    }
    let command = |command: &str| code(&public_command(command, ""), COMMAND_WIDTH);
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
            terminal::exit_code(diff.before.exit_code),
            terminal::exit_code(diff.after.exit_code),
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
            cell(&hide_paths(&g.name, ""), NAME_WIDTH) + &terminal::group_count(g, '×', "→"),
            time(g.count.before, g.busy_ms.before),
            time(g.count.after, g.busy_ms.after),
            format!("{} {}", duration_change(g.busy_ms.change()), terminal::group_word(g)),
        ]
    });
    let table = table(&["Running time", "Before", "After", "Change"], &[1, 2, 3], rows);
    (!groups.is_empty()).then_some(table)
}

fn diff_stalls(diff: &TraceDiff, max: usize) -> Option<String> {
    let stalls = terminal::changed_stalls(diff, max);
    let time = |ms: Option<f64>| ms.map_or("–".into(), duration);
    let rows = stalls.iter().map(|s| {
        vec![
            line_cell(s.waiting_for.as_deref().map(|l| hide_paths(l, "")).as_deref(), "exit"),
            s.culprit.as_ref().map_or(String::new(), |c| cell(&hide_paths(c, ""), NAME_WIDTH)),
            time(s.duration_ms.before),
            time(s.duration_ms.after),
            if s.incomplete {
                terminal::stall_word(s).into()
            } else {
                format!("{} {}", duration_change(s.change_ms()), terminal::stall_word(s))
            },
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

/// The same wait without absolute paths.
fn public_stall(stall: &StallEvent, cwd: &str) -> StallEvent {
    let mut stall = stall.clone();
    let active = stall.active_processes.iter_mut();
    let names = active.flat_map(|p| [Some(&mut p.name), p.detail.as_mut()]);
    let lines = [stall.previous_line.as_mut(), stall.next_line.as_mut()];
    for text in names.chain(lines).flatten() {
        *text = hide_paths(text, cwd);
    }
    stall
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
    fn waits_count_what_they_leave_out() {
        let mut trace = build_trace();
        trace.stalls[0].more_groups = 11;
        trace.stalls[0].active_processes[0].measured = false;
        trace.stalls[0].cpu_ms = 0.0;
        let text = comment(&trace, build_waterfall(), 5);
        trace.tool_version.clear();
        assert!(comment(&trace, build_waterfall(), 5).contains("lagtree)</sub>"));
        let row = "| `rustc · app, +11 more` | CPU time unknown: process of another user |";
        assert!(text.contains(row), "{text}");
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
        trace.stalls[0].previous_line = Some(r"Compiling app (C:\Users\jane\work\app)".into());
        trace.stalls[0].next_line =
            Some(r"from C:/Users/jane/work/app/src and /home/jane/lib".into());
        trace.stalls[1].previous_line = Some(r"running D:\tools\git\bin\git.exe fetch".into());
        let mut waterfall = build_waterfall();
        waterfall.lanes[2].detail = Some("C:/Users/jane/work/app/lib.rs".into());
        let text = comment(&trace, waterfall, 5);
        for private in ["jane", r"work\app", "work/app", "Program Files", "tools", "/usr/bin"] {
            assert!(!text.contains(private), "{private:?} in\n{text}");
        }
        for short in [
            "**`node.exe …/x.js` finished",
            "`Compiling app (…/app)`",
            "`from src and …/lib`",
            "`running …/git.exe fetch`",
            "· lib.rs",
            "1 capture warning ",
        ] {
            assert!(text.contains(short), "{short:?} is missing in\n{text}");
        }
    }

    /// Work that grows with the square of the trace would take minutes here.
    #[test]
    fn crafted_traces_take_no_time() {
        let mut trace = build_trace();
        trace.command.push("/home/a ".repeat(500_000));
        let process = trace.processes[1].clone();
        trace.processes.extend((0..50_000).map(|i| crate::model::ProcessSpan {
            id: 100 + i,
            exe_path: format!("/opt/{i}/git"),
            ..process.clone()
        }));
        trace.stalls[0].next_line = Some("/home/a ".repeat(25));
        let started = std::time::Instant::now();
        let text = report(&trace, &ReportOptions::default());
        assert!(!text.contains("home"), "{text}");
        assert!(started.elapsed().as_secs() < 20, "{:?}", started.elapsed());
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

        diff.confidence = crate::diff::Confidence::FewRuns;
        diff.stalls[1].incomplete = true;
        let text = diff_report(&diff, &ReportOptions::default());
        assert!(
            text.starts_with("**`cargo build`: 4.40s faster (-36.7%), may be chance**"),
            "{text}"
        );
        assert!(text.contains("| exit |  | – | 900ms | unknown |"), "{text}");
        check_tables(&text);

        diff.before.interrupted = true;
        let text = diff_report(&diff, &ReportOptions::default());
        assert!(text.contains("**Warning:** the run before the change was interrupted"), "{text}");
        diff.before.interrupted = false;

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

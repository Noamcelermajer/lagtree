//! The output of `lagtree list`.

use serde::Serialize;
use unicode_width::UnicodeWidthStr;

use crate::cli::shell_words;
use crate::render::format;
use crate::storage::StoredRun;
use crate::stream::truncate_display_width;
use crate::time;

/// The command is never cut shorter than this, even if the line gets too long.
const MIN_COMMAND_WIDTH: usize = 20;

/// What `lagtree list --json` prints. An object, so that it can grow.
#[derive(Debug, Serialize)]
pub struct RunList<'a> {
    schema_version: u32,
    runs: &'a [StoredRun],
}

impl<'a> RunList<'a> {
    pub fn new(runs: &'a [StoredRun]) -> Self {
        Self { schema_version: 1, runs }
    }
}

/// Aligned columns with a header. `width` limits the length of lines, `now` is the
/// current time in Unix seconds.
pub fn table(runs: &[StoredRun], now: u64, width: Option<usize>, ascii: bool) -> String {
    let repeated = runs.iter().any(|r| r.runs > 1);
    let mut columns = vec![
        Column::new("ID", Align::Left, runs.iter().map(|r| r.id.clone())),
        Column::new("AGE", Align::Right, runs.iter().map(|r| age(r, now))),
        Column::new("WALL", Align::Right, runs.iter().map(|r| format::duration(r.wall_ms))),
        Column::new("EXIT", Align::Right, runs.iter().map(|r| r.exit_code.to_string())),
        Column::new("PROCS", Align::Right, runs.iter().map(|r| r.processes.to_string())),
    ];
    if repeated {
        columns.push(Column::new("RUNS", Align::Right, runs.iter().map(|r| r.runs.to_string())));
    }
    let used: usize = columns.iter().map(|c| c.width + 2).sum();
    let room = width.map(|w| w.saturating_sub(used).max(MIN_COMMAND_WIDTH));
    let commands = runs.iter().map(|r| one_line(&shell_words(&r.command), room, ascii));

    let mut out = String::new();
    for (row, command) in std::iter::once("COMMAND".to_string()).chain(commands).enumerate() {
        for column in &columns {
            column.write(row, &mut out);
        }
        out.push_str(&command);
        out.push('\n');
    }
    out
}

fn age(run: &StoredRun, now: u64) -> String {
    time::parse_rfc3339(&run.started_at_utc).map_or("?".to_string(), |t| time::age(now, t))
}

#[derive(Clone, Copy)]
enum Align {
    Left,
    Right,
}

/// Cells including the header. All of them are made of narrow characters.
struct Column {
    cells: Vec<String>,
    align: Align,
    width: usize,
}

impl Column {
    fn new(header: &str, align: Align, cells: impl Iterator<Item = String>) -> Self {
        let cells: Vec<String> = std::iter::once(header.to_string()).chain(cells).collect();
        let width = cells.iter().map(|c| c.width()).max().unwrap_or(0);
        Self { cells, align, width }
    }

    fn write(&self, row: usize, out: &mut String) {
        let (cell, width) = (&self.cells[row], self.width);
        match self.align {
            Align::Left => out.push_str(&format!("{cell:<width$}  ")),
            Align::Right => out.push_str(&format!("{cell:>width$}  ")),
        }
    }
}

/// Fit a command, which may contain line breaks or come from a tampered file, into one
/// line of `room` columns.
fn one_line(command: &str, room: Option<usize>, ascii: bool) -> String {
    let safe: String = command
        .chars()
        .map(|c| match c {
            c if c.is_control() => ' ',
            c if ascii && !c.is_ascii() => '?',
            c => c,
        })
        .collect();
    match room {
        Some(room) if safe.width() > room => {
            if ascii {
                truncate_display_width(&safe, room - 2).replace('…', "...")
            } else {
                truncate_display_width(&safe, room)
            }
        }
        _ => safe,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(id: &str, started: &str, command: &[&str]) -> StoredRun {
        StoredRun {
            id: id.into(),
            started_at_utc: started.into(),
            command: command.iter().map(|s| s.to_string()).collect(),
            cwd: "/work".into(),
            wall_ms: 12_000.0,
            exit_code: 0,
            processes: 20,
            runs: 1,
        }
    }

    fn sample() -> Vec<StoredRun> {
        let mut failed = run("20270101-120000-aaaa", "2027-01-01T12:00:00Z", &["npm", "test"]);
        failed.exit_code = -1_073_741_510;
        let long = ["node", "-e", "console.log('a fairly long argument')\nprocess.exit()"];
        vec![failed, run("20261231-120000-bbbb", "2026-12-31T12:00:00Z", &long)]
    }

    const NOW: u64 = 1_798_805_100; // 2027-01-01T12:05:00Z

    /// Column at which the command starts in every line.
    fn command_columns(table: &str, starts: &[&str]) -> Vec<usize> {
        table.lines().zip(starts).map(|(l, s)| l.find(s).expect(s)).collect()
    }

    #[test]
    fn columns_are_aligned() {
        let text = table(&sample(), NOW, None, false);
        let at = command_columns(&text, &["COMMAND", "npm", "node"]);
        assert!(at.iter().all(|c| *c == at[0]), "{text}");
        assert_eq!(text.lines().count(), 3);
        assert!(text.contains(" 5m ago ") && text.contains(" 1d ago "), "{text}");
        assert!(text.contains(" -1073741510 ") && !text.contains("RUNS"), "{text}");
        assert!(text.ends_with("process.exit()\"\n") || text.ends_with("process.exit()'\n"));
    }

    #[test]
    fn number_of_runs_is_shown_if_any_was_repeated() {
        let mut runs = sample();
        runs[1].runs = 5;
        let text = table(&runs, NOW, None, false);
        let at = command_columns(&text, &["COMMAND", "npm", "node"]);
        assert!(text.contains("RUNS") && at.iter().all(|c| *c == at[0]), "{text}");
    }

    #[test]
    fn commands_are_cut_to_the_width() {
        for ascii in [false, true] {
            let text = table(&sample(), NOW, Some(95), ascii);
            let last = text.lines().last().unwrap();
            assert!(
                last.width() <= 95 && last.ends_with(if ascii { "..." } else { "…" }),
                "{text}"
            );
        }
        let narrow = table(&sample(), NOW, Some(10), false);
        assert!(narrow.contains("npm test"), "{narrow}");
    }

    #[test]
    fn nothing_leaves_the_line() {
        let text = one_line("a\nb\x1b[2J\tdé", None, true);
        assert_eq!(text, "a b [2J d?");
    }

    #[test]
    fn bad_dates_do_not_matter() {
        let text = table(&[run("20270101-120000-aaaa", "soon", &["x"])], NOW, None, false);
        assert!(text.contains(" ? "), "{text}");
    }
}

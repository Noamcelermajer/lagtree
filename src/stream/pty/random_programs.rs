//! Programs made of random lines, progress bars, spinners and so on. For each of them it
//! is known which lines a reader is left with and when they appeared. That is compared with
//! what was recorded and with what the user's terminal shows.

use super::super::test_util::Random;
use super::tests::{task_frame, Rig, INNER};
use super::*;

/// The screen has 8 rows, so this can always be redrawn.
const MAX_ROWS: usize = 3;

struct Program {
    random: Random,
    now_ms: f64,
    /// What is written at which time.
    writes: Vec<(f64, String)>,
    /// The lines in the end. The time is missing for those that were not the newest ones
    /// when they changed last, they keep an earlier one.
    lines: Vec<(String, Option<f64>)>,
}

impl Program {
    fn new(seed: u64) -> Self {
        let mut program =
            Self { random: Random::new(seed), now_ms: 10.0, writes: Vec::new(), lines: Vec::new() };
        for _ in 0..25 {
            program.step();
        }
        program
    }

    fn write(&mut self, text: String) {
        self.writes.push((self.now_ms, text));
    }

    fn wait(&mut self) {
        self.now_ms += [0.0, 10.0, 80.0, 400.0, 1500.0][self.random.below(5)];
    }

    /// Text that is different each time if it is not very short, with blanks at any place but the ends.
    fn text(&mut self, len: usize) -> String {
        let mut text = format!("{}:", self.writes.len());
        while text.len() < len {
            text.push(['a', 'b', ' ', ' '][self.random.below(4)]);
        }
        text.truncate(len - 1);
        text + "."
    }

    /// Often exactly as long as some number of rows.
    fn length(&mut self) -> usize {
        match self.random.below(3) {
            0 => INNER * (self.random.below(MAX_ROWS) + 1),
            _ => self.random.below(INNER * MAX_ROWS - 5) + 6,
        }
    }

    fn step(&mut self) {
        self.wait();
        match self.random.below(8) {
            0 => {
                self.write("\r\n".into());
                self.lines.push((String::new(), Some(self.now_ms)));
            }
            1 => self.bar(),
            2 => match self.random.below(3) {
                0 => self.list(),
                1 => self.changing_list(),
                _ => self.task_list(),
            },
            3 | 4 => self.spinner(),
            5 => self.write("\x1b[?1049h\x1b[Hfull screen\r\n\x1b[?1049l".into()),
            _ => {
                let len = self.length();
                let text = self.text(len);
                self.write(format!("{text}\r\n"));
                self.lines.push((text, Some(self.now_ms)));
            }
        }
    }

    fn bar(&mut self) {
        let id = self.writes.len();
        for percent in [5, 50, 100] {
            self.write(format!("\r{id} {percent}%"));
            self.lines.push((format!("{id} {percent}%"), Some(self.now_ms)));
            if percent < 100 {
                self.lines.pop();
                self.wait();
            }
        }
        self.write("\r\n".into());
    }

    /// Several lines that are drawn again from the first one on.
    fn list(&mut self) {
        let id = self.writes.len();
        let (height, frames) = (self.random.below(3) + 1, self.random.below(4) + 1);
        for frame in 0..frames {
            let up = if frame == 0 { String::new() } else { format!("\x1b[{height}A") };
            let rows: String =
                (0..height).map(|r| format!("\x1b[2K{id}.{r} state {frame}\r\n")).collect();
            self.write(up + &rows);
            if frame + 1 < frames {
                self.wait();
            }
        }
        for r in 0..height {
            let time = (r + 1 == height || frames == 1).then_some(self.now_ms);
            self.lines.push((format!("{id}.{r} state {}", frames - 1), time));
        }
    }

    /// A list that becomes longer and shorter, with empty rows in it and lines printed above
    /// it. It can be erased in the end, and something else is printed in its place.
    fn changing_list(&mut self) {
        let id = self.writes.len();
        let how = self.random.below(4);
        let frames = self.random.below(4) + 1;
        let mut drawn = 0;
        for frame in 0..frames {
            let is_last = frame + 1 == frames;
            let height = self.random.below(4) + usize::from(!is_last || frame == 0);
            let mut rows = Vec::new();
            if frame > 0 && (height == 0 || self.random.below(3) == 0) {
                rows.push(format!("{id} above {frame}"));
                self.lines.push((format!("{id} above {frame}"), None));
            }
            for r in 0..height {
                let is_empty = r + 1 < height && self.random.below(4) == 0;
                rows.push(if is_empty { String::new() } else { format!("{id}.{r} state {frame}") });
            }
            self.write(redraw(drawn, &rows, how));
            drawn = height;
            if is_last {
                let rows = rows.into_iter().rev().take(height).rev();
                self.lines.extend(rows.map(|row| (row, None)));
            } else {
                self.wait();
            }
        }
        // What comes at once could be the rest of the list.
        self.now_ms += 60.0;
    }

    /// Entries that finish one after the other, with the output of the running one below it
    /// and often a header that always changes.
    fn task_list(&mut self) {
        let id = self.writes.len();
        let has_header = self.random.below(3) > 0;
        let how = self.random.below(5);
        let frames = self.random.below(6) + 2;
        let mut entries = vec![format!("{id} task 0 runs")];
        let (mut drawn, mut output) = (0, 0);
        for frame in 0..frames {
            let is_last = frame + 1 == frames;
            let running = entries.len() - 1;
            // Output disappears together with a change of the entry above it.
            if is_last || self.random.below(2) == 0 {
                entries[running] = format!("{id} task {running} done");
                if running < 2 && !is_last {
                    entries.push(format!("{id} task {} runs", running + 1));
                }
                output = 0;
            } else if entries[running].ends_with("runs") {
                output = self.random.below(3).max(output);
            }
            let mut rows = Vec::new();
            if has_header {
                rows.push(format!("{id} header {frame}"));
            }
            rows.extend(entries.iter().cloned());
            rows.extend((0..output).map(|row| format!("{id} output {frame}.{row}")));
            if how < 4 {
                self.write(redraw(drawn, &rows, how));
            } else {
                task_frame(drawn, &rows).into_iter().for_each(|text| self.write(text));
            }
            drawn = rows.len();
            if is_last {
                self.lines.extend(rows.into_iter().map(|row| (row, None)));
            } else {
                self.now_ms += [60.0, 100.0, 400.0, 1500.0][self.random.below(4)];
            }
        }
        // What comes at once could be the rest of the list.
        self.now_ms += 60.0;
    }

    /// One line that can take several rows. Each frame has another length.
    fn spinner(&mut self) {
        // Some leave the cursor a few rows below the line.
        let below = self.random.below(3);
        let how = self.random.below(3);
        let mut rows = 0;
        for frame in 0..self.random.below(4) + 2 {
            if frame > 0 {
                self.wait();
            }
            let erase = match rows {
                0 => String::new(),
                _ => erase_rows(rows, below, how),
            };
            let len = self.length();
            let text = self.text(len);
            rows = text.len().div_ceil(INNER);
            self.write(format!("{erase}{text}{}", "\r\n".repeat(below)));
            self.lines.push((text, Some(self.now_ms)));
            if frame > 0 {
                let newest = self.lines.len() - 1;
                self.lines.remove(newest - 1);
            }
        }
        let up = if below > 1 { format!("\x1b[{}A", below - 1) } else { String::new() };
        self.write(if below == 0 { "\r\n".into() } else { up + "\r" });
    }

    /// Write everything, cut at random places.
    fn run(&mut self) -> (Rig, Vec<(String, f64)>) {
        let mut rig = Rig::new(Display::Live);
        for (ms, text) in &self.writes {
            let mut rest = text.as_bytes();
            while !rest.is_empty() {
                let (part, next) = rest.split_at((self.random.below(60) + 1).min(rest.len()));
                rig.feed(*ms, part);
                rest = next;
            }
            if self.random.below(4) == 0 {
                rig.tick(*ms, "busy");
            }
        }
        let lines = rig.finish(self.now_ms + 5_000.0);
        (rig, lines.into_iter().map(|l| (l.text, l.ts_ms)).collect())
    }
}

/// Erase a text and go back to where it began. The cursor is `below` rows under it.
fn erase_rows(rows: usize, below: usize, how: usize) -> String {
    let to_last = if below > 0 { format!("\x1b[{below}A") } else { String::new() };
    let to_first = if rows > 1 { format!("\x1b[{}A", rows - 1) } else { String::new() };
    match how {
        // log-update, used by ora and many others.
        0 => to_last + "\x1b[2K" + &"\x1b[1A\x1b[2K".repeat(rows - 1) + "\x1b[G",
        // clack and readline.
        1 => to_last + &to_first + "\x1b[1G\x1b[J",
        // What ConPTY can turn that into: blanks are printed over it.
        _ => {
            let blanks = vec![" ".repeat(INNER); rows].join("\r\n");
            to_last + &to_first + "\r" + &blanks + "\r" + &to_first
        }
    }
}

/// Draw rows over those `drawn` before, which the cursor is below of.
fn redraw(drawn: usize, rows: &[String], how: usize) -> String {
    let up = if drawn > 0 { format!("\x1b[{drawn}A") } else { String::new() };
    let lines = |before: &str, after: &str| -> String {
        rows.iter().map(|row| format!("{before}{row}{after}\r\n")).collect()
    };
    match how {
        0 => up + &lines("\x1b[2K", "") + "\x1b[J",
        1 => up + &lines("", "\x1b[K") + "\x1b[J",
        2 => up + "\x1b[J" + &lines("", ""),
        _ => "\x1b[2K".to_string() + &"\x1b[1A\x1b[2K".repeat(drawn) + "\x1b[G" + &lines("", ""),
    }
}

/// The lines on the user's terminal: a gutter without a time continues the line above.
fn shown_lines(rig: &Rig) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for row in rig.terminal.rows() {
        let text: String = row.chars().skip(usize::from(GUTTER_WIDTH)).collect();
        match lines.last_mut() {
            Some(line) if row.starts_with("        │") => {
                // The blanks at the end of the row above are not there any more.
                let full = line.chars().count().div_ceil(INNER) * INNER;
                *line = format!("{line:full$}{text}");
            }
            _ => lines.push(text),
        }
    }
    lines
}

/// Blank rows at the very end are not known to be lines.
fn without_blank_end<T>(mut lines: Vec<T>, text: impl Fn(&T) -> &String) -> Vec<T> {
    while lines.last().is_some_and(|line| text(line).is_empty()) {
        lines.pop();
    }
    lines
}

/// The first line that is different, with what was written around it.
fn compare<T: PartialEq + std::fmt::Debug>(seed: u64, program: &Program, got: &[T], want: &[T]) {
    let same = got.iter().zip(want).take_while(|(got, want)| got == want).count();
    if (got.len(), want.len()) != (same, same) {
        let end = |list: &[T]| format!("{:#?}", list.iter().skip(same).take(3).collect::<Vec<_>>());
        panic!("seed {seed}: got {}, want {} in {:#?}", end(got), end(want), program.writes);
    }
}

#[test]
fn random_programs_are_shown_and_recorded_right() {
    for seed in 0..60 {
        let mut program = Program::new(seed);
        let (rig, recorded) = program.run();
        let want = std::mem::take(&mut program.lines);
        let want = without_blank_end(want, |(text, _)| text);
        let want_texts: Vec<String> = want.iter().map(|(text, _)| text.clone()).collect();
        let recorded = without_blank_end(recorded, |(text, _)| text);
        let shown = without_blank_end(shown_lines(&rig), |text| text);
        compare(seed, &program, &shown, &want_texts);
        // Only the times that are known.
        let recorded: Vec<_> = (recorded.into_iter().enumerate())
            .map(|(i, (text, ms))| (text, want.get(i).and_then(|w| w.1).map(|_| ms)))
            .collect();
        compare(seed, &program, &recorded, &want);
    }
}

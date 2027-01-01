//! Reports in other formats than the terminal card, and where they go.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::diff::TraceDiff;
use crate::model::Trace;
use crate::render::{markdown, svg, terminal, ReportOptions};
use crate::storage::{self, Access};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Json,
    Markdown,
    Svg,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Stdout,
    File(PathBuf),
}

impl Target {
    /// `-` is stdout, as in most tools.
    pub fn from_path(path: &Path) -> Self {
        if path.as_os_str() == "-" {
            Self::Stdout
        } else {
            Self::File(path.to_path_buf())
        }
    }
}

/// What a report is about.
#[derive(Clone, Copy)]
pub enum Subject<'a> {
    Trace(&'a Trace),
    Diff(&'a TraceDiff),
}

impl Subject<'_> {
    pub fn terminal(self, opts: &ReportOptions) -> String {
        match self {
            Self::Trace(trace) => terminal::report(trace, opts),
            Self::Diff(diff) => terminal::diff_report(diff, opts),
        }
    }

    fn export(self, format: Format, opts: &ReportOptions) -> io::Result<String> {
        Ok(match (format, self) {
            (Format::Json, Self::Trace(trace)) => json(trace)?,
            (Format::Json, Self::Diff(diff)) => json(diff)?,
            (Format::Markdown, Self::Trace(trace)) => markdown::report(trace, opts),
            (Format::Markdown, Self::Diff(diff)) => markdown::diff_report(diff, opts),
            (Format::Svg, Self::Trace(trace)) => svg::report(trace, opts),
            (Format::Svg, Self::Diff(diff)) => svg::diff_report(diff, opts),
        })
    }
}

/// JSON in plain ASCII. Windows PowerShell 5.1 decodes the output of programs with an old
/// code page before it writes it to a file, which would garble everything else.
pub fn json(value: &impl Serialize) -> io::Result<String> {
    let text = serde_json::to_string_pretty(value)?;
    if text.is_ascii() {
        return Ok(text);
    }
    let mut ascii = String::with_capacity(text.len() + text.len() / 4);
    for c in text.chars() {
        if c.is_ascii() {
            ascii.push(c);
        } else {
            // Other characters only occur within strings.
            for unit in c.encode_utf16(&mut [0; 2]) {
                ascii.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    Ok(ascii)
}

/// The exports requested on the command line. At most one of them goes to stdout.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Exports(Vec<(Format, Target)>);

impl Exports {
    /// Fails if two exports would end up in the same place.
    pub fn new(list: Vec<(Format, Target)>) -> Result<Self, String> {
        for (i, (_, target)) in list.iter().enumerate() {
            let taken = list[..i].iter().any(|(_, other)| same_target(other, target));
            match target {
                Target::Stdout if taken => {
                    return Err("only one of --json, --md and --svg can go to stdout, \
                                give the others a file name"
                        .to_string());
                }
                Target::File(path) if taken => {
                    return Err(format!("two exports would overwrite {}", path.display()));
                }
                _ => {}
            }
        }
        Ok(Self(list))
    }

    pub fn use_stdout(&self) -> bool {
        self.0.iter().any(|(_, t)| *t == Target::Stdout)
    }

    fn files(&self) -> impl Iterator<Item = (Format, &Path)> {
        self.0.iter().filter_map(|(format, target)| match target {
            Target::File(path) => Some((*format, path.as_path())),
            Target::Stdout => None,
        })
    }

    /// Detect files that cannot be written before anything slow happens.
    pub fn check_files(&self) -> Result<(), String> {
        for (_, path) in self.files() {
            storage::check_writable(path).map_err(|e| cannot_write(path, &e))?;
        }
        Ok(())
    }

    /// Write everything that can be written. Returns messages about the rest.
    pub fn write(&self, subject: Subject, opts: &ReportOptions) -> Vec<String> {
        let mut errors = Vec::new();
        for (format, path) in self.files() {
            let result = subject.export(format, opts).and_then(|text| {
                storage::write_file(path, Access::Default, |out| {
                    out.write_all(text.as_bytes())?;
                    // Text files end with a newline.
                    if text.ends_with('\n') {
                        Ok(())
                    } else {
                        out.write_all(b"\n")
                    }
                })
            });
            if let Err(e) = result {
                errors.push(cannot_write(path, &e));
            }
        }
        for (format, _) in self.0.iter().filter(|(_, t)| *t == Target::Stdout) {
            if let Err(e) = subject.export(*format, opts).and_then(|text| print(&text)) {
                errors.push(format!("cannot write to stdout: {e}"));
            }
        }
        errors
    }
}

fn same_target(a: &Target, b: &Target) -> bool {
    match (a, b) {
        (Target::File(a), Target::File(b)) => {
            let full = |p: &Path| std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
            let (a, b) = (full(a), full(b));
            // The usual file systems of these two ignore case.
            let ignores_case = cfg!(any(windows, target_os = "macos"));
            let lower = |p: &Path| p.to_string_lossy().to_lowercase();
            a == b || (ignores_case && lower(&a) == lower(&b))
        }
        _ => a == b,
    }
}

fn cannot_write(path: &Path, error: &io::Error) -> String {
    format!("cannot write {}: {error}", path.display())
}

/// Print a report to stdout.
pub fn print(text: &str) -> io::Result<()> {
    let mut out = io::stdout().lock();
    let newline = if text.is_empty() || text.ends_with('\n') { "" } else { "\n" };
    let result = out
        .write_all(text.as_bytes())
        .and_then(|()| out.write_all(newline.as_bytes()))
        .and_then(|()| out.flush());
    match result {
        // The reader has seen enough: `lagtree last | head`.
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::tests::TestDir;
    use crate::testdata::build_trace;

    fn file(path: impl Into<PathBuf>) -> Target {
        Target::File(path.into())
    }

    #[test]
    fn a_dash_is_stdout() {
        assert_eq!(Target::from_path(Path::new("-")), Target::Stdout);
        assert_eq!(Target::from_path(Path::new("./-")), file("./-"));
    }

    #[test]
    fn stdout_has_room_for_one_export() {
        let one = Exports::new(vec![(Format::Json, Target::Stdout), (Format::Svg, file("a.svg"))]);
        assert!(one.unwrap().use_stdout());
        let two = Exports::new(vec![
            (Format::Json, Target::Stdout),
            (Format::Markdown, file("a.md")),
            (Format::Svg, Target::Stdout),
        ]);
        assert!(two.unwrap_err().starts_with("only one of"));
        assert!(!Exports::default().use_stdout());
    }

    #[test]
    fn files_must_differ() {
        let same = vec![(Format::Json, file("out")), (Format::Markdown, file("./out"))];
        assert!(Exports::new(same).unwrap_err().contains("overwrite"));
        let different = vec![(Format::Json, file("a")), (Format::Markdown, file("b"))];
        assert!(Exports::new(different).is_ok());
        let case = vec![(Format::Json, file("Ä.json")), (Format::Markdown, file("ä.json"))];
        assert_eq!(Exports::new(case).is_err(), cfg!(any(windows, target_os = "macos")));
    }

    #[test]
    fn json_is_plain_ascii_and_keeps_the_text() {
        let text = "héllo \u{9b}31m שלום 👩 \"\\\n";
        let json = json(&[text]).unwrap();
        assert!(json.is_ascii() && json.contains("\\u009b31m"), "{json}");
        assert!(json.contains("\\ud83d\\udc69"), "{json}");
        assert_eq!(serde_json::from_str::<[String; 1]>(&json).unwrap(), [text]);
    }

    #[test]
    fn writes_files_and_reports_failures() {
        let dir = TestDir::new();
        let (good, bad) = (dir.0.join("trace.json"), dir.0.join("missing/report.md"));
        let exports =
            Exports::new(vec![(Format::Markdown, file(&bad)), (Format::Json, file(&good))])
                .unwrap();
        assert!(exports.check_files().unwrap_err().contains("does not exist"));
        let trace = build_trace();
        let errors = exports.write(Subject::Trace(&trace), &ReportOptions::default());
        assert_eq!(errors.len(), 1);
        assert!(errors[0].starts_with("cannot write ") && errors[0].contains("report.md"));
        assert_eq!(storage::load(good.to_str().unwrap()).unwrap(), trace);
    }
}

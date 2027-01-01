//! Platform backends. Each one runs a command, captures its process tree and feeds its
//! output to an [`OutputHandler`](crate::stream::OutputHandler).

use std::io::{self, IsTerminal};

use crate::model::{RawRunOutcome, RunOptions};

mod cpu_history;
mod hints;
mod interrupts;
mod pump;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use unix as imp;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as imp;

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
compile_error!("lagtree supports Windows, Linux and macOS");

/// Run the command once.
///
/// Fails with `ErrorKind::NotFound` if the command does not exist and with
/// `ErrorKind::PermissionDenied` if it exists but cannot be executed. Once the command
/// was started, its failure is reported through the exit code in the outcome.
pub fn run_command(opts: &RunOptions) -> io::Result<RawRunOutcome> {
    imp::run(opts)
}

/// Whether the user sees the command's stdout and stderr in one place. They have to go
/// through one pipe then: two readers would mix up the order of what was written. All lines
/// are recorded as stdout in that case.
fn wants_one_pipe(opts: &RunOptions) -> bool {
    !opts.summary_only && !opts.output_to_stderr && imp::stdout_is_stderr()
}

pub fn is_tty_stdout() -> bool {
    io::stdout().is_terminal()
}

/// Size of the user's terminal as `(cols, rows)`, or a sensible default.
pub fn terminal_size() -> (u16, u16) {
    imp::terminal_size().filter(|&(c, r)| c > 0 && r > 0).unwrap_or((100, 30))
}

/// Make escape sequences work on stdout and stderr where that is not the default.
pub fn prepare_terminal() {
    #[cfg(windows)]
    windows::enable_vt_output();
}

/// The warning about processes that the command left behind. `output_open`: some of them
/// can still write to the command's output, which ends together with lagtree.
fn left_running_warning(count: usize, output_open: bool) -> String {
    let (processes, lost) = if count == 1 {
        ("process was", "its later output is not shown, and it may fail when it writes more")
    } else {
        (
            "processes were",
            "their later output is not shown, and they may fail when they write more",
        )
    };
    let mut text =
        format!("{count} background {processes} still running when the command finished");
    if output_open {
        text.push_str("; ");
        text.push_str(lost);
    }
    text
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::process::Command;

    use super::imp::tests::no_other_run;
    use super::*;
    use crate::model::IoMode;

    #[test]
    fn warning_about_processes_left_behind() {
        assert_eq!(
            left_running_warning(1, false),
            "1 background process was still running when the command finished"
        );
        assert_eq!(
            left_running_warning(1, true),
            "1 background process was still running when the command finished; its later output \
             is not shown, and it may fail when it writes more"
        );
        assert!(left_running_warning(2, true).ends_with("and they may fail when they write more"));
    }

    #[test]
    #[ignore = "only makes sense when started by the test below"]
    fn output_goes_to_one_place() {
        let shown = RunOptions {
            command: Vec::new(),
            mode: IoMode::Pipe,
            gutter: true,
            color: false,
            ascii: false,
            summary_only: false,
            amber_ms: 500.0,
            red_ms: 2000.0,
            term_cols: 80,
            term_rows: 25,
            max_recorded_lines: 1,
            output_to_stderr: false,
            null_stdin: true,
        };
        assert!(wants_one_pipe(&shown));
        assert!(!wants_one_pipe(&RunOptions { summary_only: true, ..shown.clone() }));
        assert!(!wants_one_pipe(&RunOptions { output_to_stderr: true, ..shown }));
    }

    /// Starts this test program again, because stdout and stderr cannot be replaced here.
    #[test]
    fn one_pipe_only_for_one_place() {
        let _quiet = no_other_run();
        let dir = std::env::temp_dir().join(format!("lagtree-one-pipe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = |name: &str| File::create(dir.join(name)).unwrap();
        let passes = |out: File, err: File| {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command.args(["--ignored", "--exact", "platform::tests::output_goes_to_one_place"]);
            command.stdout(out).stderr(err).status().unwrap().success()
        };
        let both = file("both");
        assert!(passes(both.try_clone().unwrap(), both));
        assert!(std::fs::read_to_string(dir.join("both")).unwrap().contains("1 passed"));
        assert!(!passes(file("out"), file("err")));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

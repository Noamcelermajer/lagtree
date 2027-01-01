//! Platform backends. Each one runs a command, captures its process tree and feeds its
//! output to an [`OutputHandler`](crate::stream::OutputHandler).

use std::io::{self, IsTerminal};

use crate::model::{RawRunOutcome, RunOptions};

#[allow(dead_code)]
mod cpu_history;
mod interrupts;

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

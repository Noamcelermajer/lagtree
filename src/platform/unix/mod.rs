//! Unix backend: PTY or pipes for I/O, a 5 ms poll for the process tree.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

use std::io;

use crate::model::{RawRunOutcome, RunOptions};

pub(crate) fn run(_opts: &RunOptions) -> io::Result<RawRunOutcome> {
    Err(io::ErrorKind::Unsupported.into())
}

/// Size of the controlling terminal as `(cols, rows)`.
pub(crate) fn terminal_size() -> Option<(u16, u16)> {
    None
}

//! Live output handling: everything between "the child wrote some bytes" and
//! "the user sees a line with a timing gutter".
//!
//! Two [`OutputHandler`] implementations exist. [`pipe::PipeTracker`] works on the
//! raw stdout/stderr byte streams, [`pty::PtyTracker`] works on a terminal
//! emulation of a PTY/ConPTY stream.

mod ansi;
mod codepage;
mod gutter;
mod pipe;
mod pty;
mod recorder;
mod scanner;
mod sgr;
#[cfg(test)]
mod test_util;

use std::io::{self, IsTerminal, Write};

use self::codepage::{CodePage, Decoder};
use crate::model::{IoMode, RunOptions, StreamKind, TimedLine};

pub use ansi::{strip_ansi, truncate_display_width};
pub use gutter::GUTTER_WIDTH;

/// Everything recorded about the child's output once it has finished.
#[derive(Debug, Default)]
pub struct RecordedOutput {
    pub lines: Vec<TimedLine>,
    /// Lines that were shown but not stored because the line cap was reached.
    pub dropped_lines: u64,
}

/// Consumes child output. Timestamps are milliseconds since the run started.
pub trait OutputHandler: Send {
    /// The child produced `chunk` at `now_ms`.
    fn on_bytes(&mut self, stream: StreamKind, now_ms: f64, chunk: &[u8]);

    /// Called a few times per second, also while the child is silent. `active`
    /// is only invoked when a live status is about to be drawn and returns a short
    /// description of the busiest running processes (may be empty).
    fn on_tick(&mut self, now_ms: f64, active: &dyn Fn() -> String);

    /// The child is gone and all output was delivered. Restores terminal state.
    fn finish(&mut self, now_ms: f64);

    /// Bytes that must be written to the child's terminal input (answers to
    /// terminal queries). Always empty in pipe mode.
    fn take_replies(&mut self) -> Vec<u8> {
        Vec::new()
    }

    /// Nobody reads what lagtree writes for this stream any more, as in
    /// `lagtree -- x | head`. The command should find out, as it would without lagtree.
    #[allow(dead_code)]
    fn reader_gone(&self, _stream: StreamKind) -> bool {
        false
    }

    /// The user's terminal was resized to `cols` x `rows`.
    fn resize(&mut self, _cols: u16, _rows: u16) {}

    /// Hand over the recorded lines. Call once, after [`OutputHandler::finish`].
    fn take_output(&mut self) -> RecordedOutput;
}

/// How much of the child's output reaches the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Display {
    /// Interactive terminal: gutters, in-place redraws and a live stall status.
    Live,
    /// Not a terminal: append-only, every line is written once with its gutter.
    Log,
    /// No gutter: the child's bytes are passed through untouched. A ConPTY on a real
    /// terminal uses `Live` with a gutter of zero width instead.
    Raw,
    /// Nothing is shown, only recorded.
    Hidden,
}

/// Where live output is written.
pub(crate) struct Sink {
    out: Box<dyn Write + Send>,
    pub display: Display,
    pub is_terminal: bool,
    /// The terminal can answer queries: what it sends reaches the child.
    pub answers: bool,
    code_page: CodePage,
    decoder: Decoder,
    /// Nobody reads what is written here any more.
    gone: bool,
}

impl Sink {
    pub fn new(out: Box<dyn Write + Send>, display: Display, is_terminal: bool) -> Self {
        Self {
            out,
            display,
            is_terminal,
            answers: is_terminal,
            code_page: codepage::console_code_page,
            decoder: Decoder::default(),
            gone: false,
        }
    }

    /// Only text can be written, files and pipes get the bytes as they are.
    fn wants_text(&self) -> bool {
        cfg!(windows) && self.is_terminal
    }

    fn write(&mut self, bytes: &[u8]) {
        if bytes.is_empty() || self.gone {
            return;
        }
        let result = if self.wants_text() {
            let text = self.decoder.push(bytes, self.code_page);
            self.out.write_all(text.as_bytes())
        } else {
            self.out.write_all(bytes)
        };
        // A full disk is no reason to stop measuring. But if the reader has left, as in
        // `lagtree -- x | head`, the command has to find out: it may never end otherwise.
        // See `OutputHandler::reader_gone`.
        if let Err(e) = result.and_then(|()| self.out.flush()) {
            self.gone = is_broken_pipe(&e);
        }
    }
}

fn is_broken_pipe(e: &io::Error) -> bool {
    const ERROR_NO_DATA: i32 = 232;
    e.kind() == io::ErrorKind::BrokenPipe
        || (cfg!(windows) && e.raw_os_error() == Some(ERROR_NO_DATA))
}

fn display_for(opts: &RunOptions, is_terminal: bool) -> Display {
    if opts.summary_only {
        Display::Hidden
    } else if !opts.gutter {
        Display::Raw
    } else if is_terminal {
        Display::Live
    } else {
        Display::Log
    }
}

fn sink(opts: &RunOptions, stderr: bool) -> Sink {
    let (out, is_terminal): (Box<dyn Write + Send>, bool) = if stderr || opts.output_to_stderr {
        (Box::new(std::io::stderr()), std::io::stderr().is_terminal())
    } else {
        (Box::new(std::io::stdout()), std::io::stdout().is_terminal())
    };
    Sink::new(out, display_for(opts, is_terminal), is_terminal)
}

/// Create the handler for the I/O mode that is actually in use.
pub fn make_handler(opts: &RunOptions, mode: IoMode) -> Box<dyn OutputHandler> {
    match mode {
        IoMode::Pipe => Box::new(pipe::PipeTracker::new(opts, sink(opts, false), sink(opts, true))),
        IoMode::Pty => Box::new(pty::PtyTracker::new(opts, pty_sink(opts))),
    }
}

fn pty_sink(opts: &RunOptions) -> Sink {
    let mut sink = sink(opts, false);
    sink.answers &= !opts.null_stdin && std::io::stdin().is_terminal();
    if cfg!(windows) && sink.is_terminal && sink.display == Display::Raw {
        // ConPTY starts by clearing the screen and then paints relative to its top left
        // corner. Mirroring it row by row keeps what the terminal already shows.
        sink.display = Display::Live;
    }
    sink
}

/// Columns available to the child inside a PTY.
pub fn inner_cols(opts: &RunOptions, term_cols: u16) -> u16 {
    if opts.gutter && !opts.summary_only {
        term_cols.saturating_sub(GUTTER_WIDTH).max(20)
    } else {
        term_cols.max(20)
    }
}

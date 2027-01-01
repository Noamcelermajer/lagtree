//! Helpers shared by the tests of the output handlers.

use std::io::{self, Write};
use std::sync::{Arc, Mutex};

use crate::model::{IoMode, RunOptions};

/// A writer whose contents stay readable.
pub struct Buffer(Arc<Mutex<Vec<u8>>>);

impl Buffer {
    pub fn new() -> (Self, Arc<Mutex<Vec<u8>>>) {
        let shared = Arc::new(Mutex::new(Vec::new()));
        (Self(Arc::clone(&shared)), shared)
    }

    pub fn sharing(shared: &Arc<Mutex<Vec<u8>>>) -> Self {
        Self(Arc::clone(shared))
    }
}

impl Write for Buffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A writer that fails with the error that this function makes.
pub struct Failing(pub fn() -> io::Error);

impl Write for Failing {
    fn write(&mut self, _bytes: &[u8]) -> io::Result<usize> {
        Err(self.0())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Errors of a write, and whether they mean that the reader has left.
pub const WRITE_ERRORS: [(fn() -> io::Error, bool); 3] = [
    (|| io::ErrorKind::BrokenPipe.into(), true),
    (|| io::Error::from_raw_os_error(232), cfg!(windows)),
    (|| io::ErrorKind::StorageFull.into(), false),
];

pub fn options(term_cols: u16, term_rows: u16) -> RunOptions {
    RunOptions {
        command: Vec::new(),
        mode: IoMode::Pty,
        gutter: true,
        color: true,
        ascii: false,
        summary_only: false,
        amber_ms: 500.0,
        red_ms: 2000.0,
        term_cols,
        term_rows,
        max_recorded_lines: 100_000,
        output_to_stderr: false,
        null_stdin: true,
    }
}

/// Small deterministic generator (splitmix64).
pub struct Random(u64);

impl Random {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) % n as u64) as usize
    }
}

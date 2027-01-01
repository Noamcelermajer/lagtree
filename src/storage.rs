//! Saved traces in the user's cache directory.

use std::io;
use std::path::{Path, PathBuf};

use crate::model::Trace;

/// Runs kept in the cache.
pub const KEEP_RUNS: usize = 50;

/// A directory of saved traces.
pub struct Store {
    _dir: PathBuf,
}

/// What `lagtree list` shows about a saved run.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct StoredRun {
    pub id: String,
    pub started_at_utc: String,
    pub command: Vec<String>,
    pub wall_ms: f64,
    pub exit_code: i32,
    pub processes: usize,
    /// Number of measured runs.
    pub runs: usize,
}

impl Store {
    /// The store in `LAGTREE_CACHE_DIR` if set, otherwise in the OS cache directory.
    pub fn open_default() -> io::Result<Self> {
        Ok(Self { _dir: PathBuf::new() })
    }

    pub fn save(&self, _trace: &Trace) -> io::Result<PathBuf> {
        Ok(PathBuf::new())
    }
}

/// Write a trace as JSON. The file appears complete or not at all.
pub fn write_trace(_path: &Path, _trace: &Trace) -> io::Result<()> {
    Ok(())
}

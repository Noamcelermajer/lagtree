//! Saved traces in the user's cache directory.

mod check;
mod file;

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};

use crate::model::Trace;
use crate::time;

pub use file::{check_writable, write as write_file, Access};

/// Runs kept in the cache.
pub const KEEP_RUNS: usize = 50;
/// Larger files are not read into memory.
const MAX_FILE_MB: u64 = 256;
const STALE_TEMP_FILE: Duration = Duration::from_secs(60 * 60);
/// Ids listed in the message about an ambiguous reference.
const MAX_MATCHES_SHOWN: usize = 5;

/// A directory of saved traces, one `<id>.json` per run.
pub struct Store {
    dir: PathBuf,
}

/// What `lagtree list` shows about a saved run.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StoredRun {
    pub id: String,
    pub started_at_utc: String,
    pub command: Vec<String>,
    pub cwd: String,
    /// The median if there are several runs.
    pub wall_ms: f64,
    pub exit_code: i32,
    pub processes: usize,
    /// Number of measured runs.
    pub runs: usize,
}

/// A file in the store.
struct Entry {
    id: String,
    path: PathBuf,
    modified: SystemTime,
}

impl Entry {
    /// By the time of saving, not by the start in the id: the last run is the one whose
    /// report was shown last, even if shorter runs started and ended in the meantime.
    fn age_key(&self) -> (SystemTime, &str) {
        (self.modified, &self.id)
    }
}

/// How the user refers to a run.
#[derive(Debug, PartialEq)]
enum Reference<'a> {
    File(&'a Path),
    /// `last` is 0, `last~1` the run before it.
    Recent(usize),
    /// An id, or the beginning or end of one.
    Id(String),
}

impl<'a> Reference<'a> {
    fn parse(text: &'a str) -> io::Result<Self> {
        let path = Path::new(text);
        if text.is_empty() {
            return Err(invalid("the name of a run must not be empty"));
        }
        // Before the check for files: what `last` means must not depend on the directory.
        if text == "last" {
            return Ok(Self::Recent(0));
        }
        if let Some(n) = text.strip_prefix("last~") {
            return n.parse().map(Self::Recent).map_err(|_| {
                invalid(format!("'{text}' is not valid, use last~1 for the run before the last"))
            });
        }
        let has_json_suffix = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("json"));
        if text.contains(std::path::is_separator) || has_json_suffix || path.is_file() {
            return Ok(Self::File(path));
        }
        Ok(Self::Id(text.to_ascii_lowercase()))
    }
}

/// Load the run that `reference` names: a file, `last`, `last~N`, an id or part of one.
pub fn load(reference: &str) -> io::Result<Trace> {
    match Reference::parse(reference)? {
        // Works without a cache directory.
        Reference::File(path) => read_trace(path),
        _ => Store::open_default()?.load(reference),
    }
}

impl Store {
    /// The store in `LAGTREE_CACHE_DIR` if set, otherwise in the OS cache directory.
    pub fn open_default() -> io::Result<Self> {
        if let Some(dir) = std::env::var_os("LAGTREE_CACHE_DIR").filter(|d| !d.is_empty()) {
            return Ok(Self { dir: dir.into() });
        }
        directories::ProjectDirs::from("", "", "lagtree")
            .map(|dirs| Self { dir: dirs.cache_dir().join("runs") })
            .ok_or_else(|| {
                let message = "there is no home directory to save runs in, set LAGTREE_CACHE_DIR";
                io::Error::new(io::ErrorKind::NotFound, message)
            })
    }

    /// Save a run and drop the oldest ones beyond [`KEEP_RUNS`].
    pub fn save(&self, trace: &Trace) -> io::Result<PathBuf> {
        if !time::is_run_id(&trace.id) {
            return Err(invalid(format!("'{}' is not a run id", trace.id)));
        }
        create_private_dir(&self.dir).map_err(|e| {
            io::Error::new(e.kind(), format!("cannot create {}: {e}", self.dir.display()))
        })?;
        let path = self.dir.join(format!("{}.json", trace.id));
        write_trace(&path, trace)?;
        self.prune(&trace.id);
        file::remove_stale_temp_files(&self.dir, STALE_TEMP_FILE);
        Ok(path)
    }

    /// Errors are ignored: another lagtree may be doing the same right now.
    fn prune(&self, just_saved: &str) {
        let Ok(entries) = self.entries() else { return };
        // After the clock was set back all others look newer, but nobody expects a new run
        // to vanish immediately.
        for entry in entries.iter().skip(KEEP_RUNS).filter(|e| e.id != just_saved) {
            let _ = fs::remove_file(&entry.path);
        }
    }

    /// All saved runs, newest first. Anything that is not named like a run is ignored.
    fn entries(&self) -> io::Result<Vec<Entry>> {
        let dir = match fs::read_dir(&self.dir) {
            Ok(dir) => dir,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => {
                let message = format!("cannot read {}: {e}", self.dir.display());
                return Err(io::Error::new(e.kind(), message));
            }
        };
        let mut entries: Vec<Entry> = dir
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                let id = name.strip_suffix(".json").filter(|id| time::is_run_id(id))?;
                let meta = e.metadata().ok().filter(fs::Metadata::is_file)?;
                let modified = meta.modified().unwrap_or(UNIX_EPOCH);
                Some(Entry { id: id.to_string(), path: e.path(), modified })
            })
            .collect();
        entries.sort_by(|a, b| b.age_key().cmp(&a.age_key()));
        Ok(entries)
    }

    pub fn load(&self, reference: &str) -> io::Result<Trace> {
        read_trace(&self.find(reference)?)
    }

    fn find(&self, reference: &str) -> io::Result<PathBuf> {
        let wanted = match Reference::parse(reference)? {
            Reference::File(path) => return Ok(path.to_path_buf()),
            other => other,
        };
        let mut entries = self.entries()?;
        if entries.is_empty() {
            return Err(not_found("no saved runs yet, start with lagtree -- <command>"));
        }
        let id = match wanted {
            Reference::Recent(n) if n < entries.len() => return Ok(entries.swap_remove(n).path),
            Reference::Recent(_) => {
                let count = entries.len();
                let runs = if count == 1 { "run is" } else { "runs are" };
                return Err(not_found(format!(
                    "there is no {reference}: only {count} {runs} saved"
                )));
            }
            Reference::Id(id) => id,
            Reference::File(_) => unreachable!("returned above"),
        };
        entries.retain(|e| e.id.starts_with(&id) || e.id.ends_with(&id));
        match entries.as_slice() {
            [only] => Ok(only.path.clone()),
            [] => Err(not_found(format!(
                "no saved run or file is called '{reference}', see lagtree list"
            ))),
            several => Err(invalid(ambiguous(reference, several))),
        }
    }

    /// Summaries of the saved runs, newest first. Files that cannot be read are errors.
    pub fn runs(&self) -> io::Result<impl ExactSizeIterator<Item = io::Result<StoredRun>>> {
        Ok(self.entries()?.into_iter().map(|e| summarize(&e)))
    }
}

fn ambiguous(reference: &str, matches: &[Entry]) -> String {
    let shown: Vec<&str> = matches.iter().take(MAX_MATCHES_SHOWN).map(|e| e.id.as_str()).collect();
    let more = if matches.len() > shown.len() { ", ..." } else { "" };
    format!("'{reference}' matches {} runs: {}{more}", matches.len(), shown.join(", "))
}

fn summarize(entry: &Entry) -> io::Result<StoredRun> {
    /// Skips the bulk of a trace, which makes this much cheaper than loading it.
    #[derive(Deserialize)]
    struct Summary {
        started_at_utc: String,
        command: Vec<String>,
        cwd: String,
        wall_ms: f64,
        exit_code: i32,
        processes: Vec<IgnoredAny>,
        #[serde(default)]
        multi_run: Option<Repeated>,
    }
    #[derive(Deserialize)]
    struct Repeated {
        runs: usize,
        median_ms: f64,
    }
    let mut s: Summary = check::parse_as(&read_limited(&entry.path)?)
        .map_err(|reason| describe(&entry.path, &reason))?;
    for text in s.command.iter_mut().chain([&mut s.cwd, &mut s.started_at_utc]) {
        check::clean(text, usize::MAX);
    }
    Ok(StoredRun {
        id: entry.id.clone(),
        started_at_utc: s.started_at_utc,
        command: s.command,
        cwd: s.cwd,
        wall_ms: s.multi_run.as_ref().map_or(s.wall_ms, |m| m.median_ms),
        exit_code: s.exit_code,
        processes: s.processes.len(),
        runs: s.multi_run.map_or(1, |m| m.runs),
    })
}

/// Write a trace as JSON. The file appears complete or not at all, and only the user can
/// read it.
pub fn write_trace(path: &Path, trace: &Trace) -> io::Result<()> {
    write_file(path, Access::Private, |out| {
        serde_json::to_writer(&mut *out, trace)?;
        out.write_all(b"\n")
    })
}

fn read_trace(path: &Path) -> io::Result<Trace> {
    check::parse(&read_limited(path)?).map_err(|reason| describe(path, &reason))
}

fn read_limited(path: &Path) -> io::Result<Vec<u8>> {
    let explain = |e: io::Error| match e.kind() {
        io::ErrorKind::NotFound => not_found(format!("there is no file {}", path.display())),
        kind => io::Error::new(kind, format!("cannot read {}: {e}", path.display())),
    };
    // Checked first because opening a directory fails with "access denied" on Windows.
    let meta = fs::metadata(path).map_err(explain)?;
    if meta.is_dir() {
        return Err(describe(path, "this is a directory, not a trace"));
    }
    let mut bytes = Vec::new();
    // The size of a pipe is unknown beforehand, so the limit applies to what was read.
    let file = File::open(path).map_err(explain)?;
    let max = MAX_FILE_MB * 1024 * 1024;
    file.take(max + 1).read_to_end(&mut bytes).map_err(explain)?;
    if bytes.len() as u64 > max {
        return Err(describe(path, &format!("the file is larger than {MAX_FILE_MB} MB")));
    }
    Ok(bytes)
}

fn describe(path: &Path, reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("{}: {reason}", path.display()))
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn not_found(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, message.into())
}

fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

#[cfg(test)]
pub mod tests {
    pub use super::file::tests::TestDir;
    use super::*;
    use crate::testdata::build_trace;

    pub fn store_in(dir: &TestDir) -> Store {
        Store { dir: dir.0.clone() }
    }

    /// Save a run as if that had been `minute` minutes after some day long ago.
    pub fn save_at(store: &Store, trace: &Trace, minute: u64) {
        let file = File::options().write(true).open(store.save(trace).unwrap()).unwrap();
        file.set_modified(UNIX_EPOCH + Duration::from_secs(1_000_000 + minute * 60)).unwrap();
    }

    /// The `n`th run of a series, one minute apart.
    fn numbered(n: u64) -> Trace {
        let mut trace = build_trace();
        let unix = 1_798_813_530 + n * 60;
        trace.id = time::run_id(unix, n as u16);
        trace.started_at_utc = time::rfc3339(unix);
        trace
    }

    fn message<T>(result: io::Result<T>) -> String {
        result.err().expect("an error").to_string()
    }

    fn ids(store: &Store) -> Vec<String> {
        store.runs().unwrap().map(|r| r.unwrap().id).collect()
    }

    #[test]
    fn saves_and_loads() {
        let dir = TestDir::new();
        let store = Store { dir: dir.0.join("new/runs") };
        let trace = build_trace();
        let path = store.save(&trace).unwrap();
        assert_eq!(path, store.dir.join("20270101-120000-aaaa.json"));
        assert_eq!(store.load("last").unwrap(), trace);
        // Saving again replaces the file.
        store.save(&trace).unwrap();
        assert_eq!(ids(&store), [trace.id]);
    }

    #[test]
    fn refuses_ids_that_are_not_file_names() {
        let dir = TestDir::new();
        let mut trace = build_trace();
        trace.id = "../escape".into();
        assert!(store_in(&dir).save(&trace).is_err());
        assert!(dir.names().is_empty());
    }

    #[test]
    fn prunes_the_oldest_runs_and_nothing_else() {
        let dir = TestDir::new();
        let store = store_in(&dir);
        let foreign = ["notes.json", "20270101-142530-3f9a.txt", "20270101-142530-3F9A.json"];
        for name in foreign {
            fs::write(dir.0.join(name), "mine").unwrap();
        }
        fs::create_dir(dir.0.join("20000101-000000-0000.json")).unwrap();
        for n in 0..KEEP_RUNS as u64 + 3 {
            save_at(&store, &numbered(n), n);
        }
        let left = ids(&store);
        assert_eq!(left.len(), KEEP_RUNS);
        assert_eq!(left.first(), Some(&numbered(KEEP_RUNS as u64 + 2).id));
        assert_eq!(left.last(), Some(&numbered(3).id));
        assert_eq!(dir.names().len(), KEEP_RUNS + foreign.len() + 1);
    }

    #[test]
    fn a_new_run_survives_a_clock_that_was_set_back() {
        let dir = TestDir::new();
        let store = store_in(&dir);
        const YEARS: u64 = 60 * 24 * 365 * 100;
        for n in 0..KEEP_RUNS as u64 {
            save_at(&store, &numbered(n), YEARS + n);
        }
        let new = build_trace();
        store.save(&new).unwrap();
        assert!(store.load(&new.id).is_ok());
    }

    /// A long build during which another terminal, or the build itself, used lagtree.
    #[test]
    fn the_last_run_is_the_one_that_ended_last() {
        let dir = TestDir::new();
        let store = store_in(&dir);
        let long = build_trace();
        for n in 1..KEEP_RUNS as u64 {
            save_at(&store, &numbered(n), n);
        }
        save_at(&store, &long, 1_000);
        assert_eq!(store.load("last").unwrap().id, long.id);
        save_at(&store, &numbered(900), 1_001);
        save_at(&store, &numbered(901), 1_002);
        assert_eq!(store.load("last~2").unwrap().id, long.id);
    }

    #[test]
    fn lookups() {
        let dir = TestDir::new();
        let store = store_in(&dir);
        assert!(message(store.load("last")).starts_with("no saved runs yet"));
        assert!(message(store.load("3f9a")).starts_with("no saved runs yet"));
        let (a, mut b) = (build_trace(), build_trace());
        b.id = "20270101-121500-bbbb".into();
        save_at(&store, &a, 1);
        save_at(&store, &b, 2);
        for (reference, id) in [
            ("last", &b.id),
            ("last~0", &b.id),
            ("last~1", &a.id),
            (a.id.as_str(), &a.id),
            ("20270101-120", &a.id),
            ("aaaa", &a.id),
            ("BBBB", &b.id),
        ] {
            assert_eq!(&store.load(reference).unwrap().id, id, "{reference}");
        }
        assert_eq!(message(store.load("last~2")), "there is no last~2: only 2 runs are saved");
        assert!(message(store.load("last~x")).contains("use last~1"));
        assert!(message(store.load("last~-1")).contains("use last~1"));
        assert!(message(store.load("cccc")).contains("'cccc', see lagtree list"));
        assert!(message(store.load("")).contains("empty"));
        let ambiguous = message(store.load("20270101"));
        assert!(ambiguous.contains(&a.id) && ambiguous.contains(&b.id), "{ambiguous}");
    }

    #[test]
    fn references_to_files() {
        let dir = TestDir::new();
        let path = dir.0.join("exported.json");
        write_trace(&path, &build_trace()).unwrap();
        assert_eq!(load(path.to_str().unwrap()).unwrap(), build_trace());
        assert_eq!(Reference::parse("a/b").unwrap(), Reference::File(Path::new("a/b")));
        assert_eq!(Reference::parse("x.JSON").unwrap(), Reference::File(Path::new("x.JSON")));
        // Tests run next to Cargo.toml.
        assert_eq!(Reference::parse("Cargo.toml").unwrap(), Reference::File("Cargo.toml".as_ref()));
        assert_eq!(Reference::parse("Cargo.tom").unwrap(), Reference::Id("cargo.tom".into()));
        assert!(message(load(dir.0.to_str().unwrap())).contains("is a directory"));
        assert!(message(load("does/not/exist.json")).starts_with("there is no file"));
    }

    #[test]
    fn damaged_files_are_named() {
        let dir = TestDir::new();
        let store = store_in(&dir);
        let path = store.save(&build_trace()).unwrap();
        let json = fs::read(&path).unwrap();
        fs::write(&path, &json[..json.len() / 2]).unwrap();
        let text = message(store.load("last"));
        assert!(text.contains("20270101-120000-aaaa.json: the file is damaged"), "{text}");
        store.save(&numbered(0)).unwrap();
        assert_eq!(store.runs().unwrap().filter(Result::is_err).count(), 1);
    }

    #[test]
    fn summaries_contain_no_terminal_escapes() {
        let dir = TestDir::new();
        let store = store_in(&dir);
        let mut trace = build_trace();
        let evil = "\x1b]0;owned\x07\u{9b}31m";
        trace.command.push(evil.into());
        trace.cwd = evil.into();
        trace.started_at_utc = evil.into();
        store.save(&trace).unwrap();
        let run = store.runs().unwrap().next().unwrap().unwrap();
        let text = format!("{}{}{}", run.command[2], run.cwd, run.started_at_utc);
        assert!(text.contains("owned") && !text.contains(char::is_control), "{text:?}");
    }

    #[test]
    fn summaries() {
        let dir = TestDir::new();
        let store = store_in(&dir);
        let mut trace = build_trace();
        store.save(&trace).unwrap();
        let run = store.runs().unwrap().next().unwrap().unwrap();
        assert_eq!((run.runs, run.processes, run.wall_ms), (1, 20, 12_000.0));
        assert_eq!((run.command, run.cwd), (trace.command.clone(), trace.cwd.clone()));
        trace.multi_run = Some(crate::model::MultiRunStats {
            runs: 3,
            warmup: 0,
            wall_ms_samples: vec![1.0, 2.0, 3.0],
            median_ms: 2.0,
            min_ms: 1.0,
            max_ms: 3.0,
        });
        store.save(&trace).unwrap();
        let run = store.runs().unwrap().next().unwrap().unwrap();
        assert_eq!((run.runs, run.wall_ms), (3, 2.0));
    }

    #[test]
    fn an_unusable_directory_is_named() {
        let dir = TestDir::new();
        let store = Store { dir: dir.0.join("file") };
        fs::write(&store.dir, "").unwrap();
        assert!(message(store.save(&build_trace())).starts_with("cannot create "));
    }

    #[cfg(unix)]
    #[test]
    fn only_the_user_can_read_the_cache() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TestDir::new();
        let store = Store { dir: dir.0.join("lagtree/runs") };
        let path = store.save(&build_trace()).unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&store.dir), 0o700);
    }
}

//! Writing files so that they appear complete or not at all.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const TEMP_PREFIX: &str = ".lagtree-";
const TEMP_SUFFIX: &str = ".tmp";

/// Who may read a new file (Unix only, Windows inherits from the directory).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// Only the user: cached traces contain command lines and output.
    Private,
    /// Whatever the umask says, like any other program's output.
    Default,
}

/// Write `path` through a temporary file in the same directory.
pub fn write(
    path: &Path,
    access: Access,
    fill: impl FnOnce(&mut dyn Write) -> io::Result<()>,
) -> io::Result<()> {
    if is_device(path) {
        // Replacing /dev/null with a regular file would be a nasty surprise for root.
        let mut out = BufWriter::new(OpenOptions::new().write(true).open(path)?);
        fill(&mut out)?;
        return out.flush();
    }
    // A link keeps pointing to its target, which gets the new content.
    let target = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut temp = TempFile::create(parent_of(&target), access)?;
    if let Some(file) = &mut temp.file {
        let mut out = BufWriter::new(file);
        fill(&mut out)?;
        out.flush()?;
    }
    temp.rename_to(&target)
}

/// Find out early whether [`write`] is going to work.
pub fn check_writable(path: &Path) -> io::Result<()> {
    if is_device(path) {
        return Ok(());
    }
    if let Ok(meta) = fs::metadata(path) {
        if meta.is_dir() {
            return Err(io::Error::new(io::ErrorKind::IsADirectory, "it is a directory"));
        }
        if meta.permissions().readonly() {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "it is read-only"));
        }
    }
    if path.file_name().is_none() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "it is not a file name"));
    }
    let dir = parent_of(path);
    match fs::metadata(dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(io::Error::other(format!("{} is not a directory", dir.display()))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let message = format!("the directory {} does not exist", dir.display());
            return Err(io::Error::new(e.kind(), message));
        }
        Err(e) => return Err(e),
    }
    TempFile::create(dir, Access::Default).map(drop)
}

/// Exists, but is neither a regular file nor a directory: `/dev/null`, a pipe.
fn is_device(path: &Path) -> bool {
    // Windows has no metadata for its null device.
    let is_nul = cfg!(windows) && path.as_os_str().eq_ignore_ascii_case("nul");
    is_nul || fs::metadata(path).is_ok_and(|m| !m.is_file() && !m.is_dir())
}

fn parent_of(path: &Path) -> &Path {
    match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    }
}

/// Delete temporary files that a killed lagtree left in `dir` long ago.
pub fn remove_stale_temp_files(dir: &Path, older_than: Duration) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let ours =
            name.to_str().is_some_and(|n| n.starts_with(TEMP_PREFIX) && n.ends_with(TEMP_SUFFIX));
        let stale = || {
            let modified = entry.metadata().ok().filter(|m| m.is_file())?.modified().ok()?;
            SystemTime::now().duration_since(modified).ok()
        };
        if ours && stale().is_some_and(|age| age > older_than) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// A new file that is deleted again unless it gets renamed.
struct TempFile {
    path: PathBuf,
    file: Option<File>,
}

impl TempFile {
    fn create(dir: &Path, access: Access) -> io::Result<Self> {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        restrict(&mut options, access);
        loop {
            let nanos =
                SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
            let path = dir.join(format!(
                "{TEMP_PREFIX}{}-{}-{nanos:x}{TEMP_SUFFIX}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            match options.open(&path) {
                Ok(file) => return Ok(Self { path, file: Some(file) }),
                // Left behind by an earlier process with the same id.
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
    }

    fn rename_to(mut self, target: &Path) -> io::Result<()> {
        // Closes the file, which Windows wants before a rename.
        self.file = None;
        let result = rename(&self.path, target);
        if result.is_ok() {
            self.path = PathBuf::new();
        }
        result
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        self.file = None;
        if !self.path.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(unix)]
fn restrict(options: &mut OpenOptions, access: Access) {
    use std::os::unix::fs::OpenOptionsExt;
    if access == Access::Private {
        options.mode(0o600);
    }
}

#[cfg(not(unix))]
fn restrict(_options: &mut OpenOptions, _access: Access) {}

fn rename(from: &Path, to: &Path) -> io::Result<()> {
    // Virus scanners and indexers briefly open new files on Windows, which makes the
    // rename fail although nothing is wrong.
    let attempts = if cfg!(windows) { 6 } else { 1 };
    let mut pause = Duration::from_millis(5);
    for _ in 1..attempts {
        match fs::rename(from, to) {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => std::thread::sleep(pause),
            result => return result,
        }
        pause *= 2;
    }
    fs::rename(from, to)
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A directory that is removed at the end of a test.
    pub struct TestDir(pub PathBuf);

    impl TestDir {
        pub fn new() -> Self {
            static COUNTER: AtomicU32 = AtomicU32::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
            let name = format!("lagtree-test-{}-{n}-{nanos}", std::process::id());
            let dir = std::env::temp_dir().join(name);
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }

        pub fn names(&self) -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(&self.0)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_text(path: &Path, text: &str) -> io::Result<()> {
        write(path, Access::Default, |out| out.write_all(text.as_bytes()))
    }

    #[test]
    fn creates_and_replaces() {
        let dir = TestDir::new();
        let path = dir.0.join("out.txt");
        write_text(&path, "a much longer first version").unwrap();
        write_text(&path, "second").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "second");
        assert_eq!(dir.names(), ["out.txt"]);
    }

    #[test]
    fn a_failed_write_changes_nothing() {
        let dir = TestDir::new();
        let path = dir.0.join("out.txt");
        write_text(&path, "old").unwrap();
        let result = write(&path, Access::Private, |out| {
            out.write_all(b"half of the new")?;
            Err(io::Error::other("disk on fire"))
        });
        assert_eq!(result.unwrap_err().to_string(), "disk on fire");
        assert_eq!(fs::read_to_string(&path).unwrap(), "old");
        assert_eq!(dir.names(), ["out.txt"]);
    }

    #[test]
    fn a_failed_rename_cleans_up() {
        let dir = TestDir::new();
        let target = dir.0.join("taken");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("file"), "x").unwrap();
        assert!(write_text(&target, "new").is_err());
        assert_eq!(dir.names(), ["taken"]);
    }

    #[test]
    fn checks_targets_without_leaving_traces() {
        let dir = TestDir::new();
        let file = dir.0.join("file.md");
        fs::write(&file, "x").unwrap();
        check_writable(&file).unwrap();
        check_writable(&dir.0.join("new.md")).unwrap();
        let message = |p: &Path| check_writable(p).unwrap_err().to_string();
        assert_eq!(message(&dir.0), "it is a directory");
        assert!(message(&dir.0.join("no/new.md")).ends_with("no does not exist"));
        assert!(check_writable(&file.join("new.md")).is_err());
        assert_eq!(dir.names(), ["file.md"]);
        assert_eq!(fs::read_to_string(&file).unwrap(), "x");
    }

    #[test]
    fn plain_names_belong_to_the_current_directory() {
        assert_eq!(parent_of(Path::new("out.md")), Path::new("."));
        assert_eq!(parent_of(Path::new("a/out.md")), Path::new("a"));
    }

    #[test]
    fn removes_only_old_temp_files_of_its_own() {
        let dir = TestDir::new();
        for name in [".lagtree-1-0-ab.tmp", ".other.tmp", ".lagtree-notes", "x.json"] {
            fs::write(dir.0.join(name), "").unwrap();
        }
        remove_stale_temp_files(&dir.0, Duration::from_secs(3600));
        assert_eq!(dir.names().len(), 4);
        let old = SystemTime::now() - Duration::from_secs(7200);
        for name in dir.names() {
            let file = OpenOptions::new().write(true).open(dir.0.join(name)).unwrap();
            file.set_modified(old).unwrap();
        }
        remove_stale_temp_files(&dir.0, Duration::from_secs(3600));
        assert_eq!(dir.names(), [".lagtree-notes", ".other.tmp", "x.json"]);
    }

    #[cfg(windows)]
    #[test]
    fn the_null_device_swallows_everything() {
        check_writable(Path::new("NUL")).unwrap();
        write_text(Path::new("nul"), "gone").unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn private_files_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TestDir::new();
        let path = dir.0.join("secret.json");
        write(&path, Access::Private, |out| out.write_all(b"{}")).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn devices_and_links_survive() {
        let dir = TestDir::new();
        let link = dir.0.join("null");
        std::os::unix::fs::symlink("/dev/null", &link).unwrap();
        check_writable(&link).unwrap();
        write_text(&link, "gone").unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());

        let real = dir.0.join("real.md");
        fs::write(&real, "old").unwrap();
        let link = dir.0.join("link.md");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        write_text(&link, "new").unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(fs::read_to_string(&real).unwrap(), "new");
    }
}

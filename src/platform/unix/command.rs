//! Finding and starting the command.

use std::env;
use std::ffi::{c_char, CString, OsStr, OsString};
use std::fs::File;
use std::io::{self, ErrorKind, Read};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::pty::Pty;
use crate::model::StreamKind;
use crate::platform::hints;

const SHELL: &str = "/bin/sh";
/// Used if `PATH` is not set, like the C library does.
const DEFAULT_PATH: &str = "/usr/bin:/bin";

/// A command that was looked up but not started yet.
#[derive(Debug)]
pub(super) struct Target {
    pub program: PathBuf,
    /// Including `argv[0]`.
    pub args: Vec<String>,
}

/// What the command is connected to, apart from a PTY.
#[derive(Clone, Copy)]
pub(super) struct Wiring {
    pub null_stdin: bool,
    /// Without a PTY: send stdout and stderr through the same pipe.
    pub one_pipe: bool,
}

/// A running command.
pub(super) struct Started {
    pub pid: u32,
    /// Where its output arrives.
    pub outputs: Vec<(StreamKind, File)>,
}

fn error(kind: ErrorKind, message: impl Into<String>) -> io::Error {
    io::Error::new(kind, message.into())
}

impl Target {
    pub fn resolve(command: &[String]) -> io::Result<Self> {
        let name = command.first();
        let name = name.ok_or_else(|| error(ErrorKind::InvalidInput, "no command given"))?;
        if command.iter().any(|a| a.contains('\0')) {
            return Err(error(ErrorKind::InvalidInput, "an argument contains NUL"));
        }
        let path = search_path();
        let program = find_program(name, &path)?.ok_or_else(|| not_found(command, &path))?;
        Ok(Self { program, args: command.to_vec() })
    }

    /// Start the command inside `pty`, or connected to pipes.
    pub fn start(&mut self, pty: Option<&mut Pty>, wiring: Wiring) -> io::Result<Started> {
        match self.spawn(pty.as_deref(), wiring) {
            Err(e) if e.raw_os_error() == Some(libc::ENOEXEC) && is_text(&self.program) => {
                self.start_in_shell(pty, wiring)
            }
            result => result,
        }
        .map_err(|e| self.describe_error(&e))
    }

    /// Start a script without a `#!` line. Shells run those themselves.
    fn start_in_shell(&mut self, pty: Option<&mut Pty>, wiring: Wiring) -> io::Result<Started> {
        let script = self.program.to_string_lossy().into_owned();
        self.program = SHELL.into();
        self.args.splice(..1, [SHELL.to_string(), script]);
        match pty {
            Some(pty) => {
                pty.renew()?;
                self.spawn(Some(pty), wiring)
            }
            None => self.spawn(None, wiring),
        }
    }

    fn spawn(&self, pty: Option<&Pty>, wiring: Wiring) -> io::Result<Started> {
        let exec = ExecArgs::new(&self.program, &self.args)?;
        let screen = pty.map(Pty::reader).transpose()?;
        let mut command = Command::new(&self.program);
        if wiring.null_stdin {
            command.stdin(Stdio::null());
        }
        match pty {
            Some(pty) => {
                if !wiring.null_stdin && pty.takes_keys() {
                    command.stdin(pty.child_stdio()?);
                }
                command.stdout(pty.child_stdio()?).stderr(pty.child_stdio()?);
            }
            None => {
                command.stdout(Stdio::piped());
                if !wiring.one_pipe {
                    command.stderr(Stdio::piped());
                }
            }
        }
        let own_terminal = pty.is_some();
        let one_pipe = wiring.one_pipe && !own_terminal;
        // SAFETY: between fork and exec only async-signal-safe calls are allowed. The
        // closure makes system calls on prepared data and does not allocate.
        unsafe {
            command.pre_exec(move || {
                if own_terminal {
                    become_session_leader()?;
                }
                if one_pipe && libc::dup2(libc::STDOUT_FILENO, libc::STDERR_FILENO) == -1 {
                    return Err(io::Error::last_os_error());
                }
                // Done here instead of leaving it to `Command`, whose `execvp` hands
                // anything it does not recognise to the shell, even a program for another
                // CPU. That would bury the error under a syntax error.
                Err(exec.run())
            });
        }
        let mut child = command.spawn()?;
        let outputs = [
            (StreamKind::Pty, screen),
            (StreamKind::Stdout, child.stdout.take().map(|s| OwnedFd::from(s).into())),
            (StreamKind::Stderr, child.stderr.take().map(|s| OwnedFd::from(s).into())),
        ];
        let outputs = outputs.into_iter().filter_map(|(kind, file)| Some((kind, file?))).collect();
        Ok(Started { pid: child.id(), outputs })
    }

    fn describe_error(&self, e: &io::Error) -> io::Error {
        let program = self.program.display();
        match e.raw_os_error() {
            Some(libc::ENOENT | libc::ENOTDIR | libc::ENAMETOOLONG) => {
                match missing_interpreter(&self.program) {
                    Some(interpreter) => error(
                        ErrorKind::NotFound,
                        format!(
                            "cannot start {program}: its interpreter {interpreter} does not exist"
                        ),
                    ),
                    None if self.program.exists() => error(
                        ErrorKind::NotFound,
                        format!("cannot start {program}: the loader it needs is not installed"),
                    ),
                    None => not_found(&self.args, &search_path()),
                }
            }
            Some(libc::EACCES) => not_executable(&self.program),
            Some(libc::ENOEXEC) => wrong_format(&self.program),
            #[cfg(target_os = "macos")]
            Some(libc::EBADARCH) => wrong_format(&self.program),
            Some(libc::E2BIG) => {
                error(ErrorKind::InvalidInput, "the command line and environment are too long")
            }
            _ => error(e.kind(), format!("cannot start {program}: {e}")),
        }
    }
}

fn not_executable(program: &Path) -> io::Error {
    let why = if program.is_dir() { "is a directory" } else { "is not executable" };
    error(ErrorKind::PermissionDenied, format!("{} {why}", program.display()))
}

fn wrong_format(program: &Path) -> io::Error {
    error(
        ErrorKind::PermissionDenied,
        format!(
            "{} is not a program this system can run (damaged, or built for another system)",
            program.display()
        ),
    )
}

fn search_path() -> OsString {
    env::var_os("PATH").unwrap_or_else(|| DEFAULT_PATH.into())
}

/// Look a command up the way `execvp` does. A path is returned without a check.
fn find_program(name: &str, path: &OsStr) -> io::Result<Option<PathBuf>> {
    if name.contains('/') {
        return Ok(Some(name.into()));
    }
    let mut denied = None;
    if !name.is_empty() {
        for dir in env::split_paths(path) {
            // An empty entry means the current directory.
            let dir = if dir.as_os_str().is_empty() { PathBuf::from(".") } else { dir };
            let candidate = dir.join(name);
            if !candidate.is_file() {
                continue;
            }
            if is_executable(&candidate) {
                return Ok(Some(candidate));
            }
            denied.get_or_insert(candidate);
        }
    }
    denied.map_or(Ok(None), |program| Err(not_executable(&program)))
}

/// The error for a command that does not exist, with advice what to type instead.
fn not_found(command: &[String], path: &OsStr) -> io::Error {
    let name = command.first().map_or("", String::as_str);
    let hint = if !name.contains('/') && Path::new(name).is_file() {
        format!(" (it exists in the current directory: use ./{name})")
    } else {
        let exists = |name: &str| matches!(find_program(name, path), Ok(Some(p)) if p.is_file());
        hints::for_missing(command, &exists)
    };
    error(ErrorKind::NotFound, format!("command not found: {name}{hint}"))
}

fn is_executable(path: &Path) -> bool {
    let Ok(path) = CString::new(path.as_os_str().as_bytes()) else { return false };
    // SAFETY: the string is NUL-terminated.
    unsafe { libc::access(path.as_ptr(), libc::X_OK) == 0 }
}

/// The first bytes of a file, up to one line of a script.
fn head(path: &Path) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path).ok()?.take(256).read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

fn is_text(path: &Path) -> bool {
    head(path).is_some_and(|h| !h.contains(&0))
}

/// The interpreter named in the `#!` line, if it does not exist.
fn missing_interpreter(script: &Path) -> Option<String> {
    let head = head(script)?;
    let line = head.strip_prefix(b"#!")?.split(|&b| b == b'\n').next()?;
    let line = String::from_utf8_lossy(line);
    // A script with Windows line endings asks for an interpreter with a CR in its name.
    let interpreter = line.trim_matches([' ', '\t']).split([' ', '\t']).next()?;
    (!Path::new(interpreter).exists()).then(|| interpreter.escape_debug().to_string())
}

/// Give the child a session of its own, controlled by the PTY on its stdout.
fn become_session_leader() -> io::Result<()> {
    // SAFETY: plain system calls.
    unsafe {
        if libc::setsid() == -1 || libc::ioctl(libc::STDOUT_FILENO, libc::TIOCSCTTY as _, 0) == -1 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Arguments in the form `execv` takes them, prepared before the fork.
struct ExecArgs {
    program: CString,
    _args: Vec<CString>,
    /// Points into `_args` and ends with a null pointer.
    argv: Vec<*const c_char>,
}

// SAFETY: the pointers refer to heap buffers owned by the same object, which are never
// modified.
unsafe impl Send for ExecArgs {}
unsafe impl Sync for ExecArgs {}

impl ExecArgs {
    fn new(program: &Path, args: &[String]) -> io::Result<Self> {
        let program = CString::new(OsString::from(program).as_bytes())?;
        let args =
            args.iter().map(|a| CString::new(a.as_bytes())).collect::<Result<Vec<_>, _>>()?;
        let argv = args.iter().map(|a| a.as_ptr()).chain([std::ptr::null()]).collect();
        Ok(Self { program, _args: args, argv })
    }

    /// Replace the current process. Only returns if that failed.
    fn run(&self) -> io::Error {
        // SAFETY: the strings are NUL-terminated and the array ends with a null pointer.
        unsafe { libc::execv(self.program.as_ptr(), self.argv.as_ptr()) };
        io::Error::last_os_error()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup() {
        let path = OsStr::new("/nonexistent::/bin:/usr/bin");
        assert!(find_program("sh", path).unwrap().unwrap().ends_with("bin/sh"));
        assert_eq!(find_program("./x/y", path).unwrap().unwrap(), Path::new("./x/y"));
        for name in ["", "surely-not-a-command"] {
            assert_eq!(find_program(name, path).unwrap(), None);
        }
    }

    #[test]
    fn advice_for_missing_commands() {
        let message = |command: &[&str]| {
            let command: Vec<String> = command.iter().map(|a| a.to_string()).collect();
            let e = not_found(&command, OsStr::new("/bin:/usr/bin"));
            assert_eq!(e.kind(), ErrorKind::NotFound);
            e.to_string()
        };
        assert_eq!(
            message(&["surely-not-a-command", "x"]),
            "command not found: surely-not-a-command"
        );
        assert_eq!(message(&["no such/thing"]), "command not found: no such/thing");
        // Tests run in the directory of the package.
        assert!(message(&["Cargo.toml"]).ends_with("use ./Cargo.toml)"));
        assert!(message(&["cd", ".."]).ends_with(" lagtree -- sh -c 'cd ..'"));
        assert!(message(&["ls -l /"]).ends_with(" lagtree -- ls -l /"));
        assert!(message(&["/bin/ls -l && ls"]).ends_with(" sh -c '/bin/ls -l && ls'"));
    }

    #[test]
    fn invalid_commands() {
        for command in [vec![], vec!["sh".to_string(), "a\0b".to_string()]] {
            assert_eq!(Target::resolve(&command).unwrap_err().kind(), ErrorKind::InvalidInput);
        }
    }
}

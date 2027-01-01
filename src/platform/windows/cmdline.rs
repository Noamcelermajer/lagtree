//! Command lookup and command-line quoting.

use std::env;
use std::ffi::OsStr;
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};

use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;

/// Longer lines are refused by `cmd.exe`.
const MAX_BATCH_LINE: usize = 8191;

/// Regular files and links to them, including the app execution aliases in
/// `WindowsApps`. Those are special reparse points that cannot be opened, so they only
/// count as a file when they are not followed.
fn is_runnable_file(path: &Path) -> bool {
    path.is_file() || path.symlink_metadata().is_ok_and(|m| m.is_file())
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(suffix);
    PathBuf::from(s)
}

/// Find `path` itself or `path` plus one of the `PATHEXT` extensions, the way
/// `cmd.exe` and PowerShell do. An extensionless file (often a Unix script next to
/// its `.cmd` twin) is only used when nothing else matches.
fn probe_extensions(path: &Path, exts: &[String]) -> Option<PathBuf> {
    let known_ext = path
        .extension()
        .and_then(OsStr::to_str)
        .is_some_and(|e| exts.iter().any(|x| x[1..].eq_ignore_ascii_case(e)));
    if known_ext && is_runnable_file(path) {
        return Some(path.to_path_buf());
    }
    exts.iter()
        .map(|ext| with_suffix(path, ext))
        .find(|c| is_runnable_file(c))
        .or_else(|| path.is_file().then(|| path.to_path_buf()))
}

/// Resolve a command name through `PATH` and `PATHEXT`.
pub(super) fn resolve_executable(cmd: &str) -> io::Result<PathBuf> {
    let pathext = env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string());
    let exts: Vec<String> = pathext
        .split(';')
        .filter(|e| e.len() > 1 && e.starts_with('.'))
        .map(|e| e.to_ascii_lowercase())
        .collect();

    if cmd.contains(['\\', '/']) || Path::new(cmd).is_absolute() {
        // `cmd.exe` takes forward slashes for options.
        let path = PathBuf::from(cmd.replace('/', "\\"));
        return probe_extensions(&path, &exts).ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, format!("command not found: {cmd}"))
        });
    }

    let path_var = env::var_os("PATH").unwrap_or_default();
    if let Some(found) = env::split_paths(&path_var)
        .filter(|dir| !dir.as_os_str().is_empty())
        .find_map(|dir| probe_extensions(&dir.join(cmd), &exts))
    {
        return Ok(found);
    }

    let hint = match probe_extensions(Path::new(cmd), &exts) {
        Some(local) => format!(
            " (it exists in the current directory: use .\\{})",
            local.file_name().unwrap_or_default().to_string_lossy()
        ),
        None => String::new(),
    };
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!("command not found: {cmd} is not on PATH{hint}"),
    ))
}

/// The path to run if `exe` is a batch file. Windows ignores dots and blanks at the end of
/// a name and resolves `..`, so it also runs `x.bat.` and `x.bat\y\..` through `cmd.exe`.
pub(super) fn batch_script(exe: &Path) -> io::Result<Option<PathBuf>> {
    let is_batch = |path: &Path| {
        let name = path.as_os_str().to_string_lossy().to_ascii_lowercase();
        name.ends_with(".cmd") || name.ends_with(".bat")
    };
    let full = std::path::absolute(exe)?;
    Ok(is_batch(&full).then(|| {
        // The script sees this path as `%0`, so it stays as it is where possible.
        if is_batch(exe) {
            exe.to_path_buf()
        } else {
            full
        }
    }))
}

/// Quote one argument for programs that use the standard `CommandLineToArgvW` rules.
pub(super) fn quote_win32_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '"', '\n', '\x0b']) {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else {
            if ch == '"' {
                // Backslashes before a quote are doubled, plus one to escape the quote.
                out.extend(std::iter::repeat_n('\\', backslashes + 1));
            }
            backslashes = 0;
        }
        out.push(ch);
    }
    out.extend(std::iter::repeat_n('\\', backslashes));
    out.push('"');
    out
}

pub(super) fn system_directory() -> PathBuf {
    let mut buf = [0u16; 260];
    // SAFETY: the length is the capacity of the buffer.
    let len = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if len == 0 || len >= buf.len() {
        return PathBuf::from(r"C:\Windows\System32");
    }
    PathBuf::from(std::ffi::OsString::from_wide(&buf[..len]))
}

/// Build the `cmd.exe` command line that runs a batch script.
///
/// `cmd.exe` re-parses arguments with its own rules, so naive quoting allows command
/// injection (CVE-2024-24576, "BatBadBut"). This follows the mitigation in Rust's
/// standard library: quote everything that is not known to be harmless, double inner
/// quotes, break up `%VAR%` expansion, and refuse line breaks, which cannot be passed.
pub(super) fn build_batch_command_line(
    script: &Path,
    args: &[String],
) -> io::Result<(PathBuf, String)> {
    let refuse = |what: &str| {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing to run batch file: {what} cannot be passed to cmd.exe safely"),
        ))
    };
    let script = script.to_string_lossy();
    if script.contains(['"', '\r', '\n', '\0']) || script.ends_with('\\') {
        return refuse("its path");
    }

    let mut line = String::from("cmd.exe /e:ON /v:OFF /d /c \"\"");
    line.push_str(&script.replace('%', "%%cd:~,%"));
    line.push('"');
    for arg in args {
        if arg.contains(['\r', '\n', '\0']) {
            return refuse("an argument containing a line break or NUL");
        }
        line.push(' ');
        push_batch_arg(&mut line, arg);
    }
    line.push('"');
    if line.encode_utf16().count() > MAX_BATCH_LINE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("the command line is longer than cmd.exe allows ({MAX_BATCH_LINE} characters)"),
        ));
    }
    Ok((system_directory().join("cmd.exe"), line))
}

fn push_batch_arg(line: &mut String, arg: &str) {
    let harmless = |c: char| {
        if c.is_ascii() {
            c.is_ascii_alphanumeric() || "#$*+-./:?@\\_".contains(c)
        } else {
            !('\u{80}'..='\u{9f}').contains(&c)
        }
    };
    let quote = arg.is_empty() || arg.ends_with('\\') || !arg.chars().all(harmless);
    if quote {
        line.push('"');
    }
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else {
            if ch == '"' {
                line.extend(std::iter::repeat_n('\\', backslashes));
                line.push('"');
            } else if ch == '%' {
                // `%cd:~,%` expands to nothing and keeps the following text literal.
                line.push_str("%%cd:~,");
            }
            backslashes = 0;
        }
        line.push(ch);
    }
    if quote {
        line.extend(std::iter::repeat_n('\\', backslashes));
        line.push('"');
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn batch(args: &[&str]) -> io::Result<String> {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        build_batch_command_line(Path::new(r"C:\my dir\x.cmd"), &args).map(|(_, l)| l)
    }

    #[test]
    fn win32_quoting() {
        assert_eq!(quote_win32_arg("plain"), "plain");
        assert_eq!(quote_win32_arg(""), "\"\"");
        assert_eq!(quote_win32_arg("a b"), "\"a b\"");
        assert_eq!(quote_win32_arg(r#"say "hi""#), r#""say \"hi\"""#);
        assert_eq!(quote_win32_arg(r"C:\dir with space\"), r#""C:\dir with space\\""#);
        assert_eq!(quote_win32_arg(r#"a\"b"#), r#""a\\\"b""#);
        assert_eq!(quote_win32_arg(r"back\slash"), r"back\slash");
    }

    #[test]
    fn batch_quoting_neutralises_metacharacters() {
        let prefix = r#"cmd.exe /e:ON /v:OFF /d /c ""C:\my dir\x.cmd""#;
        assert_eq!(batch(&["ok"]).unwrap(), format!("{prefix} ok\""));
        assert_eq!(batch(&["a&calc"]).unwrap(), format!("{prefix} \"a&calc\"\""));
        // A quote is doubled, so cmd.exe never leaves the quoted state.
        assert_eq!(batch(&["a\"&calc"]).unwrap(), format!("{prefix} \"a\"\"&calc\"\""));
        assert_eq!(batch(&["%PATH%"]).unwrap(), format!("{prefix} \"%%cd:~,%PATH%%cd:~,%\"\""));
        assert_eq!(batch(&[""]).unwrap(), format!("{prefix} \"\"\""));
        assert_eq!(batch(&["dir\\"]).unwrap(), format!("{prefix} \"dir\\\\\"\""));
    }

    #[test]
    fn batch_rejects_line_breaks() {
        for bad in ["a\nb", "a\rb", "a\0b"] {
            assert_eq!(batch(&[bad]).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        }
        assert!(build_batch_command_line(Path::new("bad\"name.cmd"), &[]).is_err());
    }

    #[test]
    fn resolves_through_pathext() {
        let cmd = resolve_executable("cmd").unwrap();
        assert!(cmd.to_string_lossy().to_ascii_lowercase().ends_with("cmd.exe"));
        let missing = resolve_executable("lagtree-no-such-command").unwrap_err();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn batch_line_has_a_limit() {
        assert!(batch(&["x".repeat(8000).as_str()]).is_ok());
        let err = batch(&["x".repeat(8192).as_str()]).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn directories_are_not_commands() {
        let dir = env::temp_dir().join(format!("lagtree-cmdline-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("tool.exe")).unwrap();
        std::fs::write(dir.join("tool.cmd"), "@echo ok").unwrap();
        std::fs::write(dir.join("script"), "#!/bin/sh").unwrap();
        let exts = [".exe".to_string(), ".cmd".to_string()];
        let name =
            |p: Option<PathBuf>| p.map(|p| p.file_name().unwrap().to_string_lossy().into_owned());
        assert_eq!(name(probe_extensions(&dir.join("tool"), &exts)).as_deref(), Some("tool.cmd"));
        assert_eq!(name(probe_extensions(&dir.join("script"), &exts)).as_deref(), Some("script"));
        assert_eq!(name(probe_extensions(&dir.join("other"), &exts)), None);
        // `cmd.exe` would take what follows a forward slash for an option.
        let slashes = dir.join("tool.cmd").to_string_lossy().replace('\\', "/");
        assert_eq!(resolve_executable(&slashes).unwrap(), dir.join("tool.cmd"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn detects_batch_files() {
        let script = |path: &str| batch_script(Path::new(path)).unwrap();
        for plain in ["npm.CMD", r".\a.bat", r"C:\x y\a.bat"] {
            assert_eq!(script(plain).as_deref(), Some(Path::new(plain)));
        }
        for odd in ["a.bat.", "a.bat ", "a.bat. .", "a.bat/b/..", "a.bat/."] {
            let found = script(&format!(r"C:\x\{odd}")).unwrap_or_else(|| panic!("{odd}"));
            assert!(found.to_string_lossy().starts_with(r"C:\x\a.bat"), "{odd}: {found:?}");
        }
        for other in ["a.exe", "a", "bat", "a.bat.exe", r"a.bat\b.exe"] {
            assert_eq!(script(other), None, "{other}");
        }
    }
}

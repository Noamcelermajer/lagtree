//! Parsers for what the kernels report about processes.
//!
//! Nothing in here makes a system call, so the formats of both systems can be tested on
//! either of them.

/// Arguments are cut after this many bytes. It matches the longest command line Windows
/// allows; some linker invocations would otherwise add megabytes to a trace.
pub(super) const MAX_COMMAND_LINE: usize = 32 * 1024;

/// The fields of `/proc/<pid>/stat` that matter here.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Stat {
    pub comm: String,
    pub state: u8,
    pub ppid: u32,
    /// Minor plus major page faults.
    pub faults: u64,
    /// CPU times in clock ticks.
    pub user_ticks: u64,
    pub kernel_ticks: u64,
    pub threads: u32,
    /// Clock ticks since boot.
    pub start_ticks: u64,
    /// Load address of the program: 0 without an address space, 1 if it is hidden from us.
    pub start_code: u64,
    /// Address of the stack, 0 if it is hidden from us.
    pub start_stack: u64,
    /// Wait status of a process that has exited.
    pub exit_status: Option<i32>,
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn parse_stat(data: &[u8]) -> Option<Stat> {
    // The name is the only field that can contain spaces and parentheses, and none of the
    // fields after it contains a ')'.
    let open = data.iter().position(|&b| b == b'(')?;
    let close = data.iter().rposition(|&b| b == b')')?;
    let comm = String::from_utf8_lossy(data.get(open + 1..close)?).into_owned();
    let rest = std::str::from_utf8(&data[close + 1..]).ok()?;
    let fields: Vec<&str> = rest.split_ascii_whitespace().collect();
    // proc(5) numbers the fields from 1, and the state after the name is number 3.
    let field = |number: usize| fields.get(number - 3).copied();
    let num = |number: usize| field(number).and_then(|f| f.parse::<u64>().ok());
    Some(Stat {
        comm,
        state: *field(3)?.as_bytes().first()?,
        ppid: field(4)?.parse().ok()?,
        faults: num(10)?.wrapping_add(num(12)?),
        user_ticks: num(14)?,
        kernel_ticks: num(15)?,
        threads: field(20)?.parse().unwrap_or(1),
        start_ticks: num(22)?,
        start_code: num(26).unwrap_or(0),
        start_stack: num(28).unwrap_or(0),
        exit_status: field(52).and_then(|f| f.parse().ok()),
    })
}

/// `/proc/<pid>/task/<tid>/children`: PIDs separated by spaces.
#[cfg(any(target_os = "linux", test))]
pub(super) fn parse_children(data: &[u8], out: &mut Vec<u32>) {
    let pids = data.split(u8::is_ascii_whitespace).filter_map(|w| std::str::from_utf8(w).ok());
    out.extend(pids.filter_map(|w| w.parse::<u32>().ok()));
}

/// The number after `key` in a file of `key: value` lines.
#[cfg(any(target_os = "linux", test))]
fn keyed_number(data: &[u8], key: &str) -> Option<u64> {
    data.split(|&b| b == b'\n').find_map(|line| {
        let value = line.strip_prefix(key.as_bytes())?.strip_prefix(b":")?;
        std::str::from_utf8(value).ok()?.split_ascii_whitespace().next()?.parse().ok()
    })
}

/// Largest resident size in bytes from `/proc/<pid>/status`.
#[cfg(any(target_os = "linux", test))]
pub(super) fn parse_peak_rss(status: &[u8]) -> Option<u64> {
    keyed_number(status, "VmHWM").map(|kib| kib.saturating_mul(1024))
}

/// Bytes read plus written from `/proc/<pid>/io`.
#[cfg(any(target_os = "linux", test))]
pub(super) fn parse_io(io: &[u8]) -> Option<u64> {
    Some(keyed_number(io, "rchar")?.saturating_add(keyed_number(io, "wchar")?))
}

/// `/proc/<pid>/cmdline`: arguments that end with a NUL each.
#[cfg(any(target_os = "linux", test))]
pub(super) fn split_cmdline(data: &[u8]) -> Vec<String> {
    // Programs that change their title leave any number of NULs behind it.
    let used = data.iter().rposition(|&b| b != 0).map_or(0, |last| last + 1);
    if used == 0 {
        return Vec::new();
    }
    data[..used].split(|&b| b == 0).map(|a| String::from_utf8_lossy(a).into_owned()).collect()
}

/// The buffer of `sysctl(KERN_PROCARGS2)`: the argument count, the path of the
/// executable, NULs as padding, the arguments, then the environment.
#[cfg(any(target_os = "macos", test))]
pub(super) fn parse_procargs2(data: &[u8]) -> Option<Vec<String>> {
    let (count, rest) = data.split_first_chunk::<4>()?;
    let count = usize::try_from(i32::from_ne_bytes(*count)).ok()?;
    let path_end = rest.iter().position(|&b| b == 0)?;
    let padded = &rest[path_end..];
    let first = padded.iter().position(|&b| b != 0)?;
    let args: Vec<String> = padded[first..]
        .split(|&b| b == 0)
        .take(count)
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect();
    (!args.is_empty()).then_some(args)
}

/// Join arguments for display, in the same style as `Trace::command_line`.
pub(super) fn join_command_line(args: &[String]) -> Option<String> {
    let mut line = match args {
        [] => return None,
        // A program that changed its title, or one without arguments.
        [only] => only.clone(),
        _ => args.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" "),
    };
    if line.len() > MAX_COMMAND_LINE {
        let cut = (0..=MAX_COMMAND_LINE).rev().find(|&i| line.is_char_boundary(i));
        line.truncate(cut.unwrap_or(0));
        line.push('…');
    }
    Some(line)
}

fn quote(arg: &str) -> String {
    if arg.is_empty() || arg.contains(char::is_whitespace) {
        format!("\"{}\"", arg.replace('"', "\\\""))
    } else {
        arg.to_string()
    }
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// The name to show for a process.
///
/// Usually the file name of the executable. If the program was started under another name
/// (`sh` for `dash`, `ls` for the multi-call binary `busybox`) that name says more. The
/// kernel's own short name `comm` tells whether `argv[0]` can be trusted.
pub(super) fn process_name(exe: &str, argv0: Option<&str>, comm: &str) -> String {
    /// Linux and macOS both cut `comm` after 15 bytes.
    const COMM_LEN: usize = 15;
    let started_as = argv0.map(file_name).filter(|name| {
        let matches = *name == comm || (comm.len() == COMM_LEN && name.starts_with(comm));
        !name.is_empty() && matches && !name.contains(char::is_whitespace)
    });
    let exe = Some(file_name(exe)).filter(|name| !name.is_empty());
    started_as.or(exe).unwrap_or(comm).to_string()
}

/// Turn a wait status into an exit code the way shells do: 128 plus the signal number for
/// a process that was killed.
pub(super) fn exit_code(wait_status: i32) -> i32 {
    match wait_status & 0x7f {
        0 => (wait_status >> 8) & 0xff,
        signal => 128 + signal,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A line as printed by Linux 6.8, with the name replaced.
    fn stat_line(comm: &str, state: char) -> Vec<u8> {
        format!(
            "4711 ({comm}) {state} 4700 4711 4700 34816 4711 4194304 1523 88 7 0 250 31 5 6 \
             20 0 3 0 987654 231923712 1337 18446744073709551615 94011632320512 94011633244701 \
             140729843451984 0 0 0 0 4096 134433283 0 0 0 17 3 0 0 0 0 0 94011633544720 \
             94011633590016 94011640823808 140729843456611 140729843456631 140729843456631 \
             140729843458027 10752\n"
        )
        .into_bytes()
    }

    #[test]
    fn stat_fields() {
        let s = parse_stat(&stat_line("cargo", 'S')).unwrap();
        assert_eq!(
            s,
            Stat {
                comm: "cargo".into(),
                state: b'S',
                ppid: 4700,
                faults: 1530,
                user_ticks: 250,
                kernel_ticks: 31,
                threads: 3,
                start_ticks: 987_654,
                start_code: 94_011_632_320_512,
                start_stack: 140_729_843_451_984,
                exit_status: Some(10752),
            }
        );
        assert_eq!(exit_code(s.exit_status.unwrap()), 42);
    }

    #[test]
    fn stat_with_odd_names() {
        for name in ["a b", "x) S 1 2", "((", "))", "tmux: server", "", ") R 1", "new\nline"] {
            let s = parse_stat(&stat_line(name, 'R')).unwrap();
            assert_eq!((s.comm.as_str(), s.state, s.ppid), (name, b'R', 4700), "{name:?}");
            assert_eq!(s.start_ticks, 987_654);
        }
        let mut raw = stat_line("?", 'Z');
        let at = raw.iter().position(|&b| b == b'?').unwrap();
        raw[at] = 0xff;
        assert_eq!(parse_stat(&raw).unwrap().comm, "\u{fffd}");
    }

    #[test]
    fn broken_stat_is_rejected() {
        let whole = stat_line("sh", 'S');
        assert_eq!(parse_stat(b""), None);
        assert_eq!(parse_stat(b"12 (sh"), None);
        assert_eq!(parse_stat(b")("), None);
        assert_eq!(parse_stat(b"12 (sh)"), None);
        assert_eq!(parse_stat(&whole[..60]), None);
        // Old kernels end before the exit code.
        let cut = whole.iter().rposition(|&b| b == b' ').unwrap();
        assert_eq!(parse_stat(&whole[..cut]).unwrap().exit_status, None);
    }

    #[test]
    fn children_list() {
        let mut out = vec![1];
        parse_children(b"12 345 6789 ", &mut out);
        parse_children(b"", &mut out);
        parse_children(b"\n", &mut out);
        parse_children(b"7 x 8", &mut out);
        assert_eq!(out, [1, 12, 345, 6789, 7, 8]);
    }

    #[test]
    fn status_and_io() {
        let status =
            b"Name:\tVmHWM: 1 kB\nVmPeak:\t  226488 kB\nVmHWM:\t   53480 kB\nVmRSS:\t 1 kB\n";
        assert_eq!(parse_peak_rss(status), Some(53_480 * 1024));
        // Zombies and kernel threads have no memory lines.
        assert_eq!(parse_peak_rss(b"Name:\tsh\nState:\tZ (zombie)\n"), None);
        let io = b"rchar: 3000\nwchar: 200\nsyscr: 10\nsyscw: 5\nread_bytes: 7\nwrite_bytes: 0\n";
        assert_eq!(parse_io(io), Some(3200));
        assert_eq!(parse_io(b"rchar: 3000\n"), None);
        assert_eq!(parse_io(b""), None);
    }

    #[test]
    fn cmdline_arguments() {
        assert_eq!(split_cmdline(b"sh\0-c\0sleep 1; exit\0"), ["sh", "-c", "sleep 1; exit"]);
        assert_eq!(split_cmdline(b"a\0\0b\0"), ["a", "", "b"]);
        assert_eq!(split_cmdline(b"npm run build\0\0\0\0"), ["npm run build"]);
        assert_eq!(split_cmdline(b"no-terminator"), ["no-terminator"]);
        assert!(split_cmdline(b"").is_empty());
        assert!(split_cmdline(b"\0\0").is_empty());
    }

    fn procargs2(count: i32, body: &[u8]) -> Vec<u8> {
        [&count.to_ne_bytes(), body].concat()
    }

    #[test]
    fn procargs2_arguments() {
        let buf = procargs2(3, b"/bin/sh\0\0\0\0\0sh\0-c\0echo 'hi'\0HOME=/Users/me\0PATH=/bin\0");
        assert_eq!(parse_procargs2(&buf).unwrap(), ["sh", "-c", "echo 'hi'"]);
        let buf = procargs2(4, b"/bin/a\0a\0\0b\0\0HOME=/\0");
        assert_eq!(parse_procargs2(&buf).unwrap(), ["a", "", "b", ""]);
    }

    #[test]
    fn procargs2_defensive() {
        assert_eq!(parse_procargs2(b""), None);
        assert_eq!(parse_procargs2(b"\x01\0"), None);
        assert_eq!(parse_procargs2(&procargs2(2, b"")), None);
        assert_eq!(parse_procargs2(&procargs2(2, b"/bin/sh")), None);
        assert_eq!(parse_procargs2(&procargs2(2, b"/bin/sh\0\0\0")), None);
        assert_eq!(parse_procargs2(&procargs2(0, b"/bin/sh\0sh\0")), None);
        assert_eq!(parse_procargs2(&procargs2(-1, b"/bin/sh\0sh\0")), None);
        // A count that is too large ends with the buffer.
        let args = parse_procargs2(&procargs2(i32::MAX, b"/bin/sh\0sh\0-c")).unwrap();
        assert_eq!(args, ["sh", "-c"]);
    }

    #[test]
    fn command_lines_for_display() {
        let line = |args: &[&str]| {
            join_command_line(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>())
        };
        assert_eq!(line(&[]), None);
        assert_eq!(line(&["git", "fetch", "--quiet"]).unwrap(), "git fetch --quiet");
        assert_eq!(line(&["sh", "-c", "echo \"a\"", ""]).unwrap(), "sh -c \"echo \\\"a\\\"\" \"\"");
        assert_eq!(line(&["npm run build"]).unwrap(), "npm run build");
        let long = line(&["ld", &"ä".repeat(MAX_COMMAND_LINE)]).unwrap();
        assert!(long.len() <= MAX_COMMAND_LINE + '…'.len_utf8());
        assert!(long.ends_with("ä…"));
    }

    #[test]
    fn names() {
        for (exe, argv0, comm, want) in [
            ("/usr/bin/cargo", Some("cargo"), "cargo", "cargo"),
            ("/usr/bin/dash", Some("/bin/sh"), "sh", "sh"),
            ("/bin/busybox", Some("sleep"), "sleep", "sleep"),
            // A script: the interpreter is what runs.
            ("/usr/bin/python3.12", Some("/usr/bin/python3"), "build.py", "python3.12"),
            // Node renames its main thread.
            ("/usr/bin/node", Some("node"), "MainThread", "node"),
            (
                "/opt/a-very-long-tool-name",
                Some("a-very-long-tool-name"),
                "a-very-long-too",
                "a-very-long-tool-name",
            ),
            ("/usr/bin/node", Some("npm run build"), "npm run build", "node"),
            ("/usr/bin/bash", Some("-bash"), "bash", "bash"),
            ("", None, "kworker/0:1", "kworker/0:1"),
            ("", Some(""), "", ""),
        ] {
            assert_eq!(process_name(exe, argv0, comm), want);
        }
    }

    #[test]
    fn exit_codes() {
        assert_eq!(exit_code(0), 0);
        assert_eq!(exit_code(42 << 8), 42);
        assert_eq!(exit_code(255 << 8), 255);
        assert_eq!(exit_code(9), 137);
        // Killed by SIGSEGV with a core dump.
        assert_eq!(exit_code(11 | 0x80), 139);
    }
}

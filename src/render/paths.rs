//! Keeps absolute paths out of reports that are made to be published.
//!
//! Output lines often name the working directory (`Compiling app (/home/ann/app)`), and
//! with it the user's name and folder layout. Only the last component is kept.

use super::format::MAX_TEXT_CHARS;

/// Shorten every absolute path in `text`. Paths below `cwd` become relative to it.
/// When in doubt about where a path ends, this hides too much rather than too little.
pub(super) fn hide_paths(text: &str, cwd: &str) -> String {
    // No report shows more of it, and crafted text would take long.
    let text: String = text.chars().take(MAX_TEXT_CHARS).collect();
    let text = relative_to(&text, cwd);
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        if starts_path(&chars, i) {
            let end = path_end(&chars, i);
            out.push_str(&shorten(&chars[i..end]));
            i = end;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

/// A command line without absolute paths. Only the name is left of the program.
pub(super) fn public_command(command: &str, cwd: &str) -> String {
    let (program, rest) = match command.strip_prefix('"').and_then(|c| c.split_once('"')) {
        Some(parts) => parts,
        None => command.split_at(command.find(' ').unwrap_or(command.len())),
    };
    if !is_absolute(program) {
        return hide_paths(command, cwd);
    }
    let name = program.rsplit(is_separator).next().unwrap_or(program);
    let quote = if name.contains(' ') { "\"" } else { "" };
    format!("{quote}{name}{quote}{}", hide_paths(rest, cwd))
}

/// True for paths with at least one component below the root.
fn is_absolute(path: &str) -> bool {
    let mut chars = path.chars();
    match (chars.next(), chars.next(), chars.next(), chars.next()) {
        (Some('/' | '\\'), Some(_), _, _) => true,
        (Some(drive), Some(':'), Some('/' | '\\'), Some(_)) => drive.is_ascii_alphabetic(),
        _ => false,
    }
}

fn is_separator(c: char) -> bool {
    matches!(c, '/' | '\\')
}

/// Drop `cwd` from paths below it. This also works if it contains spaces.
fn relative_to(text: &str, cwd: &str) -> String {
    let cwd: Vec<char> = cwd.trim_end_matches(is_separator).chars().collect();
    if cwd.iter().filter(|c| is_separator(**c)).count() == 0 || cwd.len() < 4 {
        return text.to_string();
    }
    let windows = cwd.contains(&'\\') || cwd[1] == ':';
    let same = |a: char, b: char| {
        a == b || (windows && (a.eq_ignore_ascii_case(&b) || (is_separator(a) && is_separator(b))))
    };
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        let rest = &chars[i..];
        let found = rest.len() >= cwd.len() && cwd.iter().zip(rest).all(|(a, b)| same(*a, *b));
        let next = rest.get(cwd.len()).copied();
        if found && !next.is_some_and(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.')) {
            i += cwd.len();
            let below = chars.get(i + 1).is_some_and(|c| c.is_alphanumeric() || *c == '.');
            if next.is_some_and(is_separator) && below {
                i += 1;
            } else {
                out.push_str(&shorten(&cwd));
            }
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

fn starts_path(chars: &[char], i: usize) -> bool {
    let at = |n: usize| chars.get(i + n).copied().unwrap_or(' ');
    let before = i.checked_sub(1).map(|p| chars[p]);
    let after_word = before.is_some_and(char::is_alphanumeric);

    // C:\dir or C:/dir, but not the end of a URL scheme as in http://host.
    if at(0).is_ascii_alphabetic() && at(1) == ':' {
        return at(2) == '\\' || (at(2) == '/' && at(3) != '/' && !after_word);
    }
    // \\server\share or \\?\C:\dir
    if at(0) == '\\' && at(1) == '\\' {
        return !after_word && before != Some('\\') && !at(2).is_whitespace() && at(2) != '\\';
    }
    if at(0) != '/' || !(at(1).is_alphanumeric() || matches!(at(1), '.' | '_' | '@')) {
        return false;
    }
    let relative = after_word
        || before.is_some_and(|c| matches!(c, '.' | '_' | '-' | '~' | '/' | '}' | ')' | ']' | '*'));
    !relative || chars[..i].ends_with(&['f', 'i', 'l', 'e', ':', '/', '/']) || after_flag(chars, i)
}

/// Is the text before `i` a compiler flag with the path attached, as in `-I/usr/include`?
fn after_flag(chars: &[char], i: usize) -> bool {
    let letters = chars[..i].iter().rev().take_while(|c| c.is_ascii_alphabetic()).count();
    let Some(dash) = (i - letters).checked_sub(1) else { return false };
    let starts_word = dash == 0 || matches!(chars[dash - 1], ' ' | '"' | '\'' | '-');
    letters > 0 && chars[dash] == '-' && starts_word
}

fn path_end(chars: &[char], start: usize) -> usize {
    let windows = chars[start] != '/';
    // Skip the colon of the drive letter.
    let mut i = start + 2;
    while i < chars.len() {
        let c = chars[i];
        let closes = matches!(c, ')' | ']' | '}');
        let inside = closes && chars.get(i + 1).copied().is_some_and(is_separator);
        if c == ' ' && windows {
            match continues_after_space(&chars[i + 1..]) {
                Some(len) => {
                    i += 1 + len;
                    continue;
                }
                None => break,
            }
        }
        // `\\?\C:\dir` has its drive letter further in.
        let drive = c == ':' && windows && i == start + 5 && chars[start + 2] == '?';
        let stops = c.is_whitespace()
            || matches!(c, '"' | '\'' | '`' | '<' | '>' | '|' | '*' | ',' | ';' | ':')
            || (closes && !inside);
        if stops && !drive {
            break;
        }
        i += 1;
    }
    i.min(chars.len())
}

/// Windows paths may contain spaces (`C:\Users\Ann Lee\app`). If a backslash follows
/// within the next few words, the path goes on: returns the distance to it.
fn continues_after_space(rest: &[char]) -> Option<usize> {
    let mut spaces = 0;
    for (i, &c) in rest.iter().enumerate() {
        match c {
            '\\' => return (i > 0).then_some(i),
            ' ' => spaces += 1,
            '"' | '\'' | '`' | '<' | '>' | '|' | '*' | '?' | ':' => return None,
            _ => {}
        }
        if spaces > 2 {
            return None;
        }
    }
    None
}

fn shorten(path: &[char]) -> String {
    let parts: Vec<String> = path
        .split(|c| is_separator(*c))
        .filter(|p| !p.is_empty())
        .map(|p| p.iter().collect())
        .collect();
    let [.., parent, last] = parts.as_slice() else {
        // `/`, `/api` or `C:\` say nothing about the machine.
        return path.iter().collect();
    };
    // The name of a home directory is the name of its user.
    if ["home", "users"].iter().any(|h| parent.eq_ignore_ascii_case(h)) {
        return "~".to_string();
    }
    format!("…/{last}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(cwd: &str, cases: &[(&str, &str)]) {
        for (text, want) in cases {
            assert_eq!(hide_paths(text, cwd), *want, "{text}");
        }
    }

    #[test]
    fn working_directory_becomes_relative() {
        check(
            "/home/ann/app",
            &[
                ("Compiling app v0.1.0 (/home/ann/app)", "Compiling app v0.1.0 (…/app)"),
                ("error in /home/ann/app/src/main.rs:3:1", "error in src/main.rs:3:1"),
                ("/home/ann/app-old/x", "…/x"),
            ],
        );
        check(
            r"C:\Users\Ann Lee\my app",
            &[
                (r"app (C:\Users\Ann Lee\my app)", "app (…/my app)"),
                (r"at c:/users/ann lee/my app/src/a.ts:1", "at src/a.ts:1"),
            ],
        );
        check("/home/ann", &[("in /home/ann", "in ~"), ("/home/ann/.npmrc", ".npmrc")]);
        check("/", &[("a / b", "a / b")]);
        check("", &[("a / b", "a / b")]);
    }

    #[test]
    fn other_absolute_paths_keep_their_last_part() {
        check(
            "/work",
            &[
                ("wrote /home/ann/.cache/x.bin, done", "wrote …/x.bin, done"),
                ("home is /Users/ann or C:\\Users\\ann", "home is ~ or ~"),
                ("cc -I/usr/include/foo -c a.c", "cc -I…/foo -c a.c"),
                ("open file:///home/ann/report.html", "open file://…/report.html"),
                (r"copy C:\a\b.txt to D:\c\d.txt", "copy …/b.txt to …/d.txt"),
                (r"C:\Program Files (x86)\Tool\t.exe: ok", "…/t.exe: ok"),
                (r"C:\Users\Ann Mary Lee\app\x.js:3", "…/x.js:3"),
                (r"\\server\share\x.txt", "…/x.txt"),
                (r"\\?\C:\Users\ann\x.txt", "…/x.txt"),
                (r#""C:\\Users\\ann\\x.txt""#, r#""…/x.txt""#),
                ("D:/src/app/[slug]/page.tsx", "…/page.tsx"),
            ],
        );
    }

    #[test]
    fn commands_keep_the_name_of_the_program() {
        for (command, want) in [
            ("./build.sh /x", "./build.sh /x"),
            ("/usr/bin/make all", "make all"),
            ("/work/app/run.sh --out=/work/app/dist", "run.sh --out=dist"),
            (r#""C:\my tools\my make.exe" all"#, r#""my make.exe" all"#),
            (r#""C:\Program Files\node.exe" C:\Users\ann\x.js"#, "node.exe …/x.js"),
            (
                "cargo build --manifest-path /home/ann/Cargo.toml",
                "cargo build --manifest-path …/Cargo.toml",
            ),
            ("", ""),
        ] {
            assert_eq!(public_command(command, "/work/app"), want);
        }
        assert!(!is_absolute("/") && !is_absolute(r"C:\") && !is_absolute("a/b"));
    }

    #[test]
    fn long_text_is_cut() {
        let text = "/home/ann ".repeat(MAX_TEXT_CHARS);
        assert!(hide_paths(&text, "/work").chars().count() <= MAX_TEXT_CHARS);
    }

    #[test]
    fn other_text_is_left_alone() {
        for text in [
            "Updating git repository `https://example.com/dep/x`",
            "src/home/page.tsx and ./a/b and ../c/d and ~/e/f",
            "12/34 tests passed, 50% I/O",
            "GET /api 200",
            "note: see foo::bar and a\\b",
            "שלום/עולם",
            "",
            "/",
            "C:",
            "\\\\",
        ] {
            assert_eq!(hide_paths(text, "/work"), text);
        }
    }
}

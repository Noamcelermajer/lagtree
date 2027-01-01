//! Advice for commands that were not found, because they need a shell.

/// What else a shell understands besides the names of programs.
struct Shell {
    /// Starts the shell with a command line in place of `{}`.
    usage: &'static str,
    builtins: &'static [&'static str],
}

const SH: Shell = Shell {
    usage: "sh -c '{}'",
    builtins: &[
        ".", "cd", "command", "eval", "exec", "exit", "export", "set", "type", "ulimit", "umask",
        "unset",
    ],
};

const CMD: Shell = Shell {
    usage: "cmd /c \"{}\"",
    builtins: &[
        "assoc", "call", "cd", "chdir", "cls", "copy", "del", "dir", "echo", "erase", "exit",
        "for", "ftype", "if", "md", "mkdir", "mklink", "move", "path", "popd", "pushd", "rd",
        "ren", "rename", "rmdir", "set", "start", "title", "type", "ver", "vol",
    ],
};

const POWERSHELL: Shell = Shell {
    usage: "powershell -Command \"{}\"",
    builtins: &[
        "cat", "cp", "gci", "gc", "gcm", "iex", "irm", "iwr", "kill", "ls", "man", "measure", "mv",
        "ps", "pwd", "rm", "sleep", "sls", "wget",
    ],
};

/// Verbs of common cmdlets, such as `Get-ChildItem`.
const VERBS: &str =
    "Add Clear Compare Compress ConvertFrom ConvertTo Copy Expand Export ForEach Format \
    Get Import Install Invoke Measure Move New Out Read Remove Rename Resolve Restart \
    Select Set Sort Start Stop Test Update Wait Where Write";

const OPERATORS: [char; 5] = ['&', '|', '<', '>', ';'];

/// What to type instead of a command that was not found, as the end of an error message.
/// Empty if there is no good guess. `exists` tells whether there is such a program.
pub fn for_missing(command: &[String], exists: &dyn Fn(&str) -> bool) -> String {
    let Some(hint) = hint(command, exists, cfg!(windows)) else { return String::new() };
    if cfg!(windows) && std::env::var_os("MSYSTEM").is_some() {
        // Git Bash would turn `/c` into the path of a drive.
        return format!("; {}", hint.replace("cmd /c ", "cmd //c "));
    }
    format!("; {hint}")
}

fn hint(command: &[String], exists: &dyn Fn(&str) -> bool, windows: bool) -> Option<String> {
    let program = command.first()?;
    let line = command.join(" ");
    let first = program.split_whitespace().next()?;
    let shell = shell_for(first, windows);

    if first == program {
        let shell = shell?;
        return Some(format!("it is a shell command, try: {}", shell.start(&line)));
    }
    // Otherwise it may just be a mistyped path that contains blanks.
    if shell.is_none() && !exists(first) {
        return None;
    }
    if shell.is_some() || program.contains(OPERATORS) {
        let shell = shell.unwrap_or(if windows { &CMD } else { &SH });
        return Some(format!(
            "a command line like this needs a shell, try: {}",
            shell.start(&line)
        ));
    }
    Some(format!("without the quotes it may work: lagtree -- {line}"))
}

fn shell_for(name: &str, windows: bool) -> Option<&'static Shell> {
    let knows = |shell: &Shell| shell.builtins.iter().any(|b| b.eq_ignore_ascii_case(name));
    if !windows {
        return SH.builtins.contains(&name).then_some(&SH);
    }
    if knows(&CMD) {
        return Some(&CMD);
    }
    (is_cmdlet(name) || knows(&POWERSHELL)).then_some(&POWERSHELL)
}

fn is_cmdlet(name: &str) -> bool {
    name.split_once('-').is_some_and(|(verb, noun)| {
        VERBS.split(' ').any(|v| v.eq_ignore_ascii_case(verb))
            && !noun.is_empty()
            && noun.chars().all(|c| c.is_ascii_alphanumeric())
    })
}

impl Shell {
    fn start(&self, line: &str) -> String {
        // Quotes inside of quotes would need escapes that depend on the user's shell.
        let line = if line.contains(['"', '\'']) { "..." } else { line };
        format!("lagtree -- {}", self.usage.replace("{}", line))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hint_for(command: &[&str], windows: bool) -> String {
        let command: Vec<String> = command.iter().map(|s| s.to_string()).collect();
        let exists = |name: &str| ["npm", "git"].contains(&name);
        hint(&command, &exists, windows).unwrap_or_default()
    }

    #[test]
    fn quoted_command_lines() {
        for windows in [true, false] {
            assert!(hint_for(&["npm run ci"], windows).ends_with(": lagtree -- npm run ci"));
            // Most likely a typo in a path.
            assert_eq!(hint_for(&[r"C:\Program Files\R&D\tool.exe"], windows), "");
            assert_eq!(hint_for(&["nmp"], windows), "");
            assert_eq!(hint_for(&[""], windows), "");
            assert_eq!(hint_for(&[" "], windows), "");
        }
    }

    #[test]
    fn shell_syntax() {
        let line = "git pull && npm ci";
        assert!(hint_for(&[line], true).ends_with(": lagtree -- cmd /c \"git pull && npm ci\""));
        assert!(hint_for(&[line], false).ends_with(": lagtree -- sh -c 'git pull && npm ci'"));
        assert!(hint_for(&["cd x; npm ci"], false).ends_with(" sh -c 'cd x; npm ci'"));
        let quotes = hint_for(&["git commit -m \"it's\" | npm"], true);
        assert!(quotes.ends_with(" cmd /c \"...\""), "{quotes}");
    }

    #[test]
    fn built_in_commands() {
        assert!(hint_for(&["DIR", "/b"], true).ends_with(" lagtree -- cmd /c \"DIR /b\""));
        assert!(hint_for(&["cd", ".."], true).ends_with(" cmd /c \"cd ..\""));
        assert!(hint_for(&["export", "A=1"], false).ends_with(" sh -c 'export A=1'"));
        assert_eq!(hint_for(&["dir"], false), "");
    }

    #[test]
    fn powershell_commands() {
        let hint = hint_for(&["Get-ChildItem", "-Recurse"], true);
        assert!(hint.ends_with(" powershell -Command \"Get-ChildItem -Recurse\""), "{hint}");
        assert!(hint_for(&["ls"], true).contains("powershell"));
        for program in ["docker-compose", "start-stop-daemon", "get-", "-x"] {
            assert_eq!(hint_for(&[program], true), "", "{program}");
        }
        assert_eq!(hint_for(&["Get-ChildItem"], false), "");
    }
}

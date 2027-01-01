//! What the surrounding terminal can do: colour, Unicode, and whether the command gets a
//! pseudo terminal.

use std::io::IsTerminal;

use crate::model::IoMode;
use crate::platform;

/// Width of reports that do not go to a terminal.
const DEFAULT_WIDTH: usize = 100;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum ColorChoice {
    #[default]
    Auto,
    Always,
    Never,
}

/// Looks up environment variables. Passed in so that tests do not depend on, or change,
/// the environment of the process.
pub type Env<'a> = &'a dyn Fn(&str) -> Option<String>;

pub fn process_env(name: &str) -> Option<String> {
    std::env::var_os(name).map(|v| v.to_string_lossy().into_owned())
}

/// Which of the standard streams are terminals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Terminals {
    pub stdin: bool,
    pub stdout: bool,
    pub stderr: bool,
}

impl Terminals {
    pub fn detect() -> Self {
        Self {
            stdin: std::io::stdin().is_terminal(),
            stdout: platform::is_tty_stdout(),
            stderr: std::io::stderr().is_terminal(),
        }
    }
}

/// The terminal understands no escape sequences.
pub fn is_dumb(env: Env) -> bool {
    env("TERM").as_deref() == Some("dumb")
}

/// Whether to colour a stream. See <https://no-color.org> and
/// <https://bixense.com/clicolors>.
pub fn use_color(choice: ColorChoice, env: Env, is_terminal: bool) -> bool {
    let forced = |name| env(name).is_some_and(|v| !v.is_empty() && v != "0");
    match choice {
        ColorChoice::Always => true,
        ColorChoice::Never => false,
        ColorChoice::Auto if env("NO_COLOR").is_some_and(|v| !v.is_empty()) => false,
        ColorChoice::Auto if forced("CLICOLOR_FORCE") || forced("FORCE_COLOR") => true,
        ColorChoice::Auto if env("CLICOLOR").as_deref() == Some("0") || is_dumb(env) => false,
        ColorChoice::Auto => is_terminal,
    }
}

/// Whether to stick to 7-bit characters.
pub fn use_ascii(requested: bool, env: Env) -> bool {
    // The Linux text console has a fixed font without most of the block characters.
    let limited = matches!(env("TERM").as_deref(), Some("dumb" | "linux"));
    requested || limited || (cfg!(unix) && has_legacy_charset(env))
}

/// The locale names a character set other than UTF-8. A locale without one (`C`, or
/// nothing at all in containers) says nothing about the terminal.
fn has_legacy_charset(env: Env) -> bool {
    let locale = ["LC_ALL", "LC_CTYPE", "LANG"]
        .into_iter()
        .filter_map(env)
        .find(|v| !v.is_empty())
        .unwrap_or_default();
    let charset = locale.split_once('.').map(|(_, c)| c.split('@').next().unwrap_or_default());
    charset.is_some_and(|c| !c.eq_ignore_ascii_case("utf-8") && !c.eq_ignore_ascii_case("utf8"))
}

/// How the command is connected. `stdout_taken` means that an export goes to stdout and
/// the live output to stderr instead.
pub fn io_mode(
    forced: Option<IoMode>,
    terminals: Terminals,
    stdout_taken: bool,
    env: Env,
) -> IoMode {
    let interactive =
        terminals.stdin && terminals.stderr && (terminals.stdout || stdout_taken) && !is_dumb(env);
    forced.unwrap_or(if interactive { IoMode::Pty } else { IoMode::Pipe })
}

/// Columns for a report on a stream.
pub fn report_width(is_terminal: bool) -> usize {
    if is_terminal {
        usize::from(platform::terminal_size().0)
    } else {
        DEFAULT_WIDTH
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        |name| vars.iter().find(|(n, _)| *n == name).map(|(_, v)| v.to_string())
    }

    fn auto(vars: &[(&str, &str)], is_terminal: bool) -> bool {
        use_color(ColorChoice::Auto, &env_of(vars), is_terminal)
    }

    #[test]
    fn color_follows_the_terminal_by_default() {
        assert!(auto(&[], true));
        assert!(!auto(&[], false));
        assert!(auto(&[("TERM", "xterm-256color")], true));
    }

    #[test]
    fn color_option_beats_the_environment() {
        let no = [("NO_COLOR", "1")];
        let force = [("FORCE_COLOR", "1")];
        assert!(use_color(ColorChoice::Always, &env_of(&no), false));
        assert!(!use_color(ColorChoice::Never, &env_of(&force), true));
    }

    #[test]
    fn color_variables_in_order_of_precedence() {
        assert!(!auto(&[("NO_COLOR", "1"), ("FORCE_COLOR", "1"), ("CLICOLOR_FORCE", "1")], true));
        assert!(auto(&[("NO_COLOR", "")], true));
        assert!(auto(&[("FORCE_COLOR", "1")], false));
        assert!(auto(&[("FORCE_COLOR", "3"), ("TERM", "dumb")], false));
        assert!(auto(&[("CLICOLOR_FORCE", "1"), ("CLICOLOR", "0")], false));
        for off in ["", "0"] {
            assert!(!auto(&[("FORCE_COLOR", off)], false));
            assert!(!auto(&[("CLICOLOR_FORCE", off)], false));
            assert!(auto(&[("FORCE_COLOR", off)], true));
        }
        assert!(!auto(&[("CLICOLOR", "0")], true));
        assert!(auto(&[("CLICOLOR", "1")], true));
        assert!(!auto(&[("CLICOLOR", "1")], false));
        assert!(!auto(&[("TERM", "dumb")], true));
    }

    #[test]
    fn ascii_detection() {
        assert!(use_ascii(true, &env_of(&[])));
        assert!(!use_ascii(false, &env_of(&[])));
        assert!(!use_ascii(false, &env_of(&[("TERM", "xterm")])));
        assert!(use_ascii(false, &env_of(&[("TERM", "dumb")])));
        assert!(use_ascii(false, &env_of(&[("TERM", "linux")])));
    }

    #[test]
    fn legacy_charsets() {
        let legacy = |vars: &[(&str, &str)]| has_legacy_charset(&env_of(vars));
        assert!(legacy(&[("LANG", "de_DE.ISO-8859-1")]));
        assert!(legacy(&[("LANG", "de_DE.ISO-8859-15@euro")]));
        assert!(legacy(&[("LANG", "en_US.UTF-8"), ("LC_ALL", "ru_RU.KOI8-R")]));
        assert!(!legacy(&[("LANG", "ru_RU.KOI8-R"), ("LC_ALL", "C.UTF-8")]));
        assert!(!legacy(&[("LC_ALL", ""), ("LANG", "en_US.utf8")]));
        assert!(!legacy(&[("LANG", "C")]));
        assert!(!legacy(&[]));
    }

    #[test]
    fn pseudo_terminal_only_when_everything_is_a_terminal() {
        let all = Terminals { stdin: true, stdout: true, stderr: true };
        let none = env_of(&[]);
        assert_eq!(io_mode(None, all, false, &none), IoMode::Pty);
        assert_eq!(io_mode(None, all, false, &env_of(&[("TERM", "dumb")])), IoMode::Pipe);
        for t in [
            Terminals { stdin: false, ..all },
            Terminals { stdout: false, ..all },
            Terminals { stderr: false, ..all },
        ] {
            assert_eq!(io_mode(None, t, false, &none), IoMode::Pipe, "{t:?}");
            assert_eq!(io_mode(Some(IoMode::Pty), t, false, &none), IoMode::Pty);
        }
        assert_eq!(io_mode(Some(IoMode::Pipe), all, false, &none), IoMode::Pipe);
        // `lagtree --json -- cmd | jq`: the output is shown on stderr.
        let piped = Terminals { stdout: false, ..all };
        assert_eq!(io_mode(None, piped, true, &none), IoMode::Pty);
    }
}

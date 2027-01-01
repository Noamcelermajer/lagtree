//! Human-readable names for processes.
//!
//! `node.exe` says little, `node vite` says a lot. Interpreters are named after the
//! script they run, and tools that are started many times keep a detail (such as the
//! crate `rustc` compiles) that tells the instances apart.
//!
//! Everything here is a best-effort reading of the command line. Windows hands out the
//! original string with its quotes, the Unix backends join the arguments with spaces,
//! so the boundaries between arguments are not always known.

use std::borrow::Cow;
use std::collections::HashSet;

use crate::model::ProcessSpan;

/// Names and details are cut after this many characters.
const MAX_CHARS: usize = 40;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Label {
    /// Processes with the same name belong to the same group, e.g. `rustc`, `node vite`.
    pub name: String,
    /// What this particular instance works on, e.g. `syn`.
    pub detail: Option<String>,
}

impl Label {
    fn new(name: impl Into<String>) -> Self {
        Self { name: name.into(), detail: None }
    }

    fn with_detail(name: impl Into<String>, detail: Option<String>) -> Self {
        Self { name: name.into(), detail }
    }
}

pub fn label(process: &ProcessSpan) -> Label {
    let path = if process.name.trim().is_empty() { &process.exe_path } else { &process.name };
    let (argv0, args) =
        split_program(process.command_line.as_deref().unwrap_or(""), &process.exe_path);
    let Label { name, detail } = describe(program_name(path), &argv0, args, &process.exe_path);
    let name = tidy(&name);
    Label {
        name: if name.is_empty() { "(unknown)".to_string() } else { name },
        detail: detail.map(|d| tidy(&d)).filter(|d| !d.is_empty()),
    }
}

/// Windows attaches a console host to every program that gets a console of its own. It
/// lives exactly as long as that program, and nobody ever waits for it.
pub(crate) fn is_console_host(process: &ProcessSpan) -> bool {
    let name = program_name(&process.name);
    name.eq_ignore_ascii_case("conhost") || name.eq_ignore_ascii_case("OpenConsole")
}

/// Short description of what is running right now, e.g. `rustc ×16, link`. Processes
/// that merely wait for a running child are left out. Names the three largest groups;
/// the number of further groups follows as `+2 more`.
pub fn waiting_on(active: &mut dyn Iterator<Item = &ProcessSpan>) -> String {
    let (hosts, programs): (Vec<&ProcessSpan>, Vec<&ProcessSpan>) =
        active.partition(|p| is_console_host(p));
    let candidates = if programs.is_empty() { hosts } else { programs };
    let waiting: HashSet<u64> =
        candidates.iter().filter_map(|p| p.parent_id.filter(|&id| id != p.id)).collect();

    let mut groups: Vec<(String, usize)> = Vec::new();
    for p in candidates.iter().filter(|p| !waiting.contains(&p.id)) {
        let name = label(p).name;
        match groups.iter_mut().find(|(n, _)| *n == name) {
            Some(g) => g.1 += 1,
            None => groups.push((name, 1)),
        }
    }
    // The sort is stable: equally large groups keep their place while the status updates.
    groups.sort_by_key(|g| std::cmp::Reverse(g.1));
    let hidden = groups.len().saturating_sub(3);
    groups.truncate(3);
    let mut parts: Vec<String> =
        groups.into_iter().map(|(n, c)| if c > 1 { format!("{n} ×{c}") } else { n }).collect();
    if hidden > 0 {
        parts.push(format!("+{hidden} more"));
    }
    parts.join(", ")
}

/// Splits a command line into words. Double quotes group, and a backslash is only
/// special in front of a double quote, so Windows paths survive. Single quotes group
/// only around a whole word, so apostrophes survive as well.
struct Words<'a> {
    rest: &'a str,
}

impl<'a> Words<'a> {
    fn new(text: &'a str) -> Self {
        Self { rest: text }
    }
}

impl<'a> Iterator for Words<'a> {
    type Item = Cow<'a, str>;

    fn next(&mut self) -> Option<Cow<'a, str>> {
        let text = self.rest.trim_start();
        self.rest = text;
        if text.is_empty() {
            return None;
        }
        if let Some((word, rest)) = single_quoted(text) {
            self.rest = rest;
            return Some(Cow::Borrowed(word));
        }
        let plain = text.find(|c: char| c == '"' || c.is_whitespace()).unwrap_or(text.len());
        if !text[plain..].starts_with('"') {
            let (word, rest) = text.split_at(plain);
            self.rest = rest;
            return Some(Cow::Borrowed(word));
        }

        let mut word = String::new();
        let mut end = text.len();
        let mut quoted = false;
        let mut backslashes = 0usize;
        for (i, c) in text.char_indices() {
            if c == '"' {
                // In front of a quote two backslashes stand for one, and a single one
                // makes the quote a literal character.
                word.truncate(word.len() - backslashes.div_ceil(2));
                if backslashes % 2 == 1 {
                    word.push('"');
                } else {
                    quoted = !quoted;
                }
            } else if c.is_whitespace() && !quoted {
                end = i;
                break;
            } else {
                word.push(c);
            }
            backslashes = if c == '\\' { backslashes + 1 } else { 0 };
        }
        self.rest = &text[end..];
        Some(Cow::Owned(word))
    }
}

fn single_quoted(text: &str) -> Option<(&str, &str)> {
    let inner = text.strip_prefix('\'')?;
    inner
        .match_indices('\'')
        .map(|(i, _)| (&inner[..i], &inner[i + 1..]))
        .find(|(_, rest)| rest.chars().next().is_none_or(char::is_whitespace))
}

/// Separate the program from its arguments.
fn split_program<'a>(command_line: &'a str, exe_path: &str) -> (Cow<'a, str>, Words<'a>) {
    let line = command_line.trim_start();
    // Without quotes a path that contains spaces is only recognisable as a whole.
    if let Some(head) = line.get(..exe_path.len()).filter(|h| !h.is_empty()) {
        let rest = &line[exe_path.len()..];
        if head.eq_ignore_ascii_case(exe_path) && !rest.starts_with(|c: char| !c.is_whitespace()) {
            return (Cow::Borrowed(head), Words::new(rest));
        }
    }
    let mut words = Words::new(line);
    let argv0 = words.next().unwrap_or_default();
    (argv0, words)
}

fn file_name(path: &str) -> &str {
    let path = path.trim_end_matches(['/', '\\']);
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// File name without `.exe`.
fn program_name(path: &str) -> &str {
    let name = file_name(path);
    match name.len().checked_sub(4).and_then(|at| Some((name.get(..at)?, name.get(at..)?))) {
        Some((stem, ext)) if !stem.is_empty() && ext.eq_ignore_ascii_case(".exe") => stem,
        _ => name,
    }
}

/// Single line, no control or invisible formatting characters, bounded length.
fn tidy(text: &str) -> String {
    let separator = |c: char| {
        c.is_whitespace()
            || c.is_control()
            || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
                | '\u{2060}'..='\u{2069}' | '\u{feff}')
    };
    let mut out: String = text
        .split(separator)
        .filter(|w| !w.is_empty())
        .flat_map(|w| std::iter::once(' ').chain(w.chars()))
        .skip(1)
        .take(MAX_CHARS + 1)
        .collect();
    if out.chars().count() > MAX_CHARS {
        let cut = out.char_indices().nth(MAX_CHARS - 1).map_or(out.len(), |(i, _)| i);
        out.truncate(out[..cut].trim_end().len());
        out.push('…');
    }
    out
}

fn is_hash(text: &str) -> bool {
    text.len() == 16 && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Remove the hash cargo appends to file names: `app-0123456789abcdef.exe` -> `app.exe`.
fn without_hash(name: &str) -> Cow<'_, str> {
    if let Some((stem, tail)) = name.rsplit_once('-') {
        let (hash, ext) = tail.split_at(tail.find('.').unwrap_or(tail.len()));
        if is_hash(hash) && !stem.is_empty() {
            return Cow::Owned(format!("{stem}{ext}"));
        }
    }
    Cow::Borrowed(name)
}

fn describe(exe: &str, argv0: &str, mut args: Words, exe_path: &str) -> Label {
    match exe {
        // One binary that acts as many tools, depending on the name it is called by.
        "busybox" | "toybox" | "coreutils" => {
            let called = program_name(argv0);
            if !called.is_empty() && called != exe {
                return describe_program(called, called, args, "");
            }
            match args.next() {
                Some(tool) if is_plain_word(&tool) => describe_program(&tool, &tool, args, ""),
                _ => Label::new(exe),
            }
        }
        "sccache" | "ccache" | "distcc" => match args.next() {
            Some(tool) if !tool.starts_with('-') => {
                let inner = describe_program(program_name(&tool), &tool, args, "");
                Label::with_detail(format!("{exe} {}", inner.name), inner.detail)
            }
            _ => Label::new(exe),
        },
        _ => describe_program(exe, argv0, args, exe_path),
    }
}

fn describe_program(exe: &str, argv0: &str, mut args: Words, exe_path: &str) -> Label {
    if let Some(runtime) = Runtime::of(exe) {
        return runtime_label(runtime, argv0, args);
    }
    if let Some((tool, _)) = find_tool(exe) {
        return tool_label(tool, args);
    }

    let lower = exe.to_ascii_lowercase();
    // Cargo writes either form, depending on its version.
    if matches!(lower.as_str(), "build-script-build" | "build_script_build") {
        return Label::with_detail("build-script-build", build_script_package(exe_path));
    }
    let detail = if matches!(lower.as_str(), "rustc" | "rustdoc" | "clippy-driver") {
        crate_name(args)
    } else if is_c_compiler(&lower) {
        compiled_file(args)
    } else if is_linker(&lower) {
        linked_file(args)
    } else if lower == "compile" && exe_path.replace('\\', "/").contains("/pkg/tool/") {
        // The Go compiler is told which package it compiles.
        args.find(|a| a == "-p").and_then(|_| args.next()).map(Cow::into_owned)
    } else {
        None
    };
    Label::with_detail(without_hash(exe), detail)
}

// Interpreters and shells

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Runtime {
    Node,
    /// `bun` and `deno`: run scripts, but have subcommands like a tool.
    Toolkit(&'static str),
    Python(&'static str),
    Ruby,
    Perl,
    Php,
    Java,
    Shell(&'static str),
    PowerShell(&'static str),
    Cmd,
}

impl Runtime {
    fn of(program: &str) -> Option<Self> {
        let name = program.to_ascii_lowercase();
        // `python3.12`, `php8.3`, `ruby3.2`
        let name = name.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
        Some(match name {
            "node" | "nodejs" => Runtime::Node,
            "bun" => Runtime::Toolkit("bun"),
            "deno" => Runtime::Toolkit("deno"),
            "python" | "pythonw" => Runtime::Python("python"),
            // Starts the real interpreter as a child, so it keeps its own name.
            "py" | "pyw" => Runtime::Python("py"),
            "ruby" => Runtime::Ruby,
            "perl" => Runtime::Perl,
            "php" => Runtime::Php,
            "java" | "javaw" => Runtime::Java,
            "sh" => Runtime::Shell("sh"),
            "bash" => Runtime::Shell("bash"),
            "zsh" => Runtime::Shell("zsh"),
            "dash" => Runtime::Shell("dash"),
            "ash" => Runtime::Shell("ash"),
            "ksh" => Runtime::Shell("ksh"),
            "fish" => Runtime::Shell("fish"),
            "pwsh" => Runtime::PowerShell("pwsh"),
            "powershell" => Runtime::PowerShell("powershell"),
            "cmd" => Runtime::Cmd,
            _ => return None,
        })
    }
}

/// How an interpreter reads the options in front of its script.
struct Options {
    /// Short options followed by code.
    code: &'static str,
    /// Short options followed by the name of a module to run.
    module: &'static str,
    /// Short options that make it read code from standard input.
    stdin: &'static str,
    /// Short options with a value, attached or as the next word.
    valued: &'static str,
    /// Short options that use up the rest of their word.
    attached: &'static str,
    long_code: &'static [&'static str],
    long_valued: &'static [&'static str],
}

const NO_OPTIONS: Options = Options {
    code: "",
    module: "",
    stdin: "",
    valued: "",
    attached: "",
    long_code: &[],
    long_valued: &[],
};
const NODE: Options = Options {
    code: "ep",
    valued: "rC",
    long_code: &["--eval", "--print"],
    long_valued: &[
        "--require",
        "--import",
        "--loader",
        "--experimental-loader",
        "--conditions",
        "--env-file",
        "--test-reporter",
        "--watch-path",
        "--title",
    ],
    ..NO_OPTIONS
};
const PYTHON: Options = Options {
    code: "c",
    module: "m",
    valued: "WX",
    attached: "V",
    long_valued: &["--check-hash-based-pycs"],
    ..NO_OPTIONS
};
const RUBY: Options = Options { code: "e", valued: "IrCE", attached: "WTxKiF0", ..NO_OPTIONS };
const PERL: Options = Options { code: "eE", valued: "I", attached: "MmixDCFVd", ..NO_OPTIONS };
const PHP: Options = Options { code: "rBRE", valued: "cdzSt", ..NO_OPTIONS };
const SHELL: Options = Options {
    code: "c",
    stdin: "s",
    valued: "oO",
    long_valued: &["--rcfile", "--init-file", "--init-command"],
    ..NO_OPTIONS
};

enum Target<'a> {
    Script(Cow<'a, str>),
    Module(Cow<'a, str>),
    /// Code on the command line, given with this option letter.
    Code(char),
    Nothing,
}

/// Skip the interpreter's own options and find out what it runs.
fn find_target<'a>(args: &mut Words<'a>, options: &Options) -> Target<'a> {
    while let Some(word) = args.next() {
        if word == "--" {
            return args.next().map_or(Target::Nothing, Target::Script);
        }
        if word == "-" {
            return Target::Nothing;
        }
        if let Some(option) = word.strip_prefix("--") {
            if options.long_code.contains(&&*word) {
                return Target::Code(option.chars().next().unwrap_or('e'));
            }
            if options.long_valued.contains(&&*word) {
                args.next();
            }
            continue;
        }
        let Some(letters) = word.strip_prefix('-') else { return Target::Script(word) };
        for (i, c) in letters.char_indices() {
            let attached = &letters[i + c.len_utf8()..];
            if options.code.contains(c) {
                return Target::Code(c);
            }
            if options.stdin.contains(c) {
                return Target::Nothing;
            }
            if options.module.contains(c) {
                let module = if attached.is_empty() {
                    args.next()
                } else {
                    Some(Cow::Owned(attached.to_string()))
                };
                return module.map_or(Target::Nothing, Target::Module);
            }
            if options.valued.contains(c) {
                if attached.is_empty() {
                    args.next();
                }
                break;
            }
            if options.attached.contains(c) {
                break;
            }
        }
    }
    Target::Nothing
}

fn runtime_label(runtime: Runtime, argv0: &str, args: Words) -> Label {
    match runtime {
        Runtime::Node => script_label("node", &NODE, argv0, args),
        Runtime::Python(name) => script_label(name, &PYTHON, argv0, args),
        Runtime::Ruby => script_label("ruby", &RUBY, argv0, args),
        Runtime::Perl => script_label("perl", &PERL, argv0, args),
        Runtime::Php => script_label("php", &PHP, argv0, args),
        Runtime::Java => java_label(args),
        Runtime::Toolkit(name) => toolkit_label(name, args),
        Runtime::PowerShell(name) => powershell_label(name, args),
        Runtime::Cmd => cmd_label(args),
        // `/bin/sh` is a link to another shell on most systems. Login shells are
        // started with a dash in front of their name.
        Runtime::Shell(name) => match Runtime::of(program_name(argv0).trim_start_matches('-')) {
            Some(Runtime::Shell(link)) => shell_label(link, args),
            _ => shell_label(name, args),
        },
    }
}

fn script_label(name: &str, options: &Options, argv0: &str, mut args: Words) -> Label {
    // npm, puma and others replace their command line by a title such as `npm run x`.
    if is_plain_word(argv0) && Runtime::of(program_name(argv0)).is_none() {
        return match find_tool(argv0) {
            Some((tool, _)) => tool_label(tool, args),
            None => Label::new(format!("{name} {argv0}")),
        };
    }
    match find_target(&mut args, options) {
        Target::Script(path) if name == "node" => node_label(&path, args),
        Target::Script(path) => Label::new(format!("{name} {}", script_name(&path))),
        Target::Module(module) => Label::new(format!("{name} {module}")),
        // A worker process of a pool, not code that somebody typed.
        Target::Code(_) if args.rest.contains("multiprocessing") => Label::new(name),
        Target::Code(option) => Label::new(format!("{name} -{option}")),
        Target::Nothing => Label::new(name),
    }
}

fn node_label(script: &str, mut args: Words) -> Label {
    let stem = script_stem(file_name(script));
    match stem.strip_suffix("-cli").unwrap_or(stem) {
        manager @ ("npm" | "pnpm" | "yarn") => tool_label(manager, args),
        runner @ ("npx" | "pnpx") => {
            let package = operand(&mut args, &["-p", "--package", "-w", "--workspace"]);
            Label::with_detail(runner, package.map(|p| file_name(&p).to_string()))
        }
        // `.yarn/releases/yarn-4.1.0.cjs`
        _ if stem.strip_prefix("yarn-").is_some_and(|v| v.starts_with(char::is_numeric)) => {
            tool_label("yarn", args)
        }
        _ => Label::new(format!("node {}", script_name(script))),
    }
}

const SCRIPT_EXTENSIONS: &[&str] =
    &["js", "mjs", "cjs", "ts", "mts", "cts", "jsx", "tsx", "py", "pyw", "pyc", "rb", "pl", "php"];
/// Script names that say nothing about the program.
const GENERIC_STEMS: &[&str] = &["index", "cli", "main", "bin", "__main__"];
/// The same, but only for files inside an installed package.
const GENERIC_PACKAGE_STEMS: &[&str] = &[
    "build",
    "child",
    "cmd",
    "entry",
    "forks",
    "launcher",
    "process",
    "processChild",
    "run",
    "server",
    "start",
    "threads",
    "worker",
];
/// Directories that say nothing about the project either.
const CONTAINER_DIRS: &[&str] =
    &["bin", "build", "cjs", "dist", "es", "esm", "js", "lib", "out", "src", "ts"];

fn script_stem(file: &str) -> &str {
    match file.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && SCRIPT_EXTENSIONS.contains(&ext) => stem,
        _ => file,
    }
}

fn looks_like_script(word: &str) -> bool {
    word.contains(['/', '\\']) || script_stem(word) != word
}

/// Path components without drive letters, with `.` and `..` resolved as far as possible.
fn components(path: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    for part in path.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            _ if part.ends_with(':') => {}
            _ => parts.push(part),
        }
    }
    parts
}

/// A short name for a script: its file name, or its package if the file name is generic.
fn script_name(path: &str) -> String {
    let parts = components(path);
    let Some((&file, dirs)) = parts.split_last() else { return String::new() };
    let file = program_name(file);
    let stem = script_stem(file);
    let generic = GENERIC_STEMS.contains(&stem);

    if let Some(at) = dirs.iter().rposition(|d| *d == "node_modules") {
        let package = match dirs[at + 1..] {
            [scope, name, ..] if scope.starts_with('@') => format!("{scope}/{name}"),
            [name, ..] if name != ".bin" => name.to_string(),
            _ => return stem.to_string(),
        };
        let generic = generic || GENERIC_PACKAGE_STEMS.contains(&stem);
        return if generic { package } else { stem.to_string() };
    }
    if !generic {
        return file.to_string();
    }
    match dirs.iter().rfind(|d| !CONTAINER_DIRS.contains(d)) {
        Some(project) => project.to_string(),
        None => parts[parts.len().saturating_sub(2)..].join("/"),
    }
}

/// `bun` and `deno` take a script or a subcommand.
fn toolkit_label(name: &str, mut args: Words) -> Label {
    const VALUED: &[&str] = &["--cwd", "--config", "-c"];
    let script = |path: &str| Label::new(format!("{name} {}", script_name(path)));
    let Some(command) = operand(&mut args, VALUED) else { return Label::new(name) };
    if looks_like_script(&command) {
        return script(&command);
    }
    if !is_plain_word(&command) {
        return Label::new(name);
    }
    let target = match &*command {
        "run" | "x" | "task" => operand(&mut args, VALUED),
        _ => None,
    };
    match target {
        Some(path) if command == "run" && looks_like_script(&path) => script(&path),
        target => Label::with_detail(format!("{name} {command}"), target.map(Cow::into_owned)),
    }
}

fn java_label(mut args: Words) -> Label {
    const VALUED: &[&str] = &[
        "-cp",
        "-classpath",
        "--class-path",
        "-p",
        "--module-path",
        "--upgrade-module-path",
        "--add-modules",
        "--limit-modules",
        "--add-exports",
        "--add-opens",
        "--add-reads",
        "--patch-module",
        "--source",
    ];
    let class_name = |class: &str| class.rsplit(['.', '/']).next().unwrap_or(class).to_string();
    while let Some(word) = args.next() {
        let program = match &*word {
            "-jar" => args.next().map(|jar| file_name(&jar).to_string()),
            "-m" | "--module" => args.next().map(|m| class_name(&m)),
            w if VALUED.contains(&w) => {
                args.next();
                continue;
            }
            w if w.starts_with(['-', '@']) => continue,
            w if w.ends_with(".java") => Some(file_name(w).to_string()),
            // The class that starts Maven is just called `Launcher`.
            "org.codehaus.plexus.classworlds.launcher.Launcher" => Some("maven".to_string()),
            w => Some(class_name(w)),
        };
        return Label::new(program.map_or("java".to_string(), |p| format!("java {p}")));
    }
    Label::new("java")
}

fn shell_label(name: &str, mut args: Words) -> Label {
    match find_target(&mut args, &SHELL) {
        Target::Script(path) => Label::new(format!("{name} {}", script_name(&path))),
        Target::Code(_) => inline_label(name, args.rest),
        _ => Label::new(name),
    }
}

/// Name for code passed to a shell on the command line, after the first real command.
fn inline_label(name: &str, rest: &str) -> Label {
    let rest = rest.trim_start();
    // glibc's system() passes `-c -- command`.
    let rest = rest.strip_prefix("-- ").unwrap_or(rest).trim_start();
    // With quotes the code is one word, without them it is everything that follows.
    let code = if rest.starts_with(['"', '\'']) {
        Words::new(rest).next().unwrap_or_default()
    } else {
        Cow::Borrowed(rest)
    };
    Label::new(match first_command(&code) {
        Some(command) => format!("{name}: {command}"),
        None => format!("{name} -c"),
    })
}

/// Split shell code into its simple commands. Good enough to find the first one.
fn split_commands(code: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut quote = None;
    let mut prev = ' ';
    for (i, c) in code.char_indices() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            }
        } else if c == '"' || (c == '\'' && !prev.is_alphanumeric()) {
            quote = Some(c);
        } else if matches!(c, ';' | '|' | '\n') || (c == '&' && prev != '>') {
            parts.push(&code[start..i]);
            start = i + 1;
        }
        prev = c;
    }
    parts.push(&code[start..]);
    parts
}

/// The first command in `code` that does more than prepare the shell.
fn first_command(code: &str) -> Option<String> {
    // Words in front of the command that matters.
    const PREFIXES: &[&str] =
        &["exec", "command", "env", "time", "nohup", "call", "then", "do", "else"];
    const PREPARATION: &[&str] = &[
        "cd", "pushd", "popd", "set", "setlocal", "export", "umask", "ulimit", "trap", "chcp",
        "echo", "true", ":", "test", "[", "[[", "if", "for", "while", "until", "case", "rem",
    ];
    let listed =
        |list: &[&str], word: &str| list.iter().any(|entry| entry.eq_ignore_ascii_case(word));

    let mut fallback = None;
    for part in split_commands(code) {
        let mut sourced = false;
        let command = Words::new(part).find_map(|word| {
            let word = word.trim_start_matches(['(', '{', '@', '!']);
            let source = matches!(word, "." | "source");
            sourced |= source;
            let skip = source || word.is_empty() || listed(PREFIXES, word) || is_assignment(word);
            (!skip).then(|| word.trim_end_matches([')', '}']).to_string())
        });
        let Some(command) = command.filter(|c| !c.is_empty() && !c.starts_with('#')) else {
            continue;
        };
        let name = lowercase_batch_extension(program_name(&command));
        if sourced || command.starts_with('$') || listed(PREPARATION, &command) {
            fallback.get_or_insert(name);
        } else {
            return Some(name);
        }
    }
    fallback
}

/// `NAME=value`
fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// The same script is started as `npm.CMD` or `npm.cmd`, depending on who looked it up.
fn lowercase_batch_extension(name: &str) -> String {
    match name.rsplit_once('.') {
        Some((stem, ext)) if ["cmd", "bat"].iter().any(|e| ext.eq_ignore_ascii_case(e)) => {
            format!("{stem}.{}", ext.to_ascii_lowercase())
        }
        _ => name.to_string(),
    }
}

fn cmd_label(args: Words) -> Label {
    let Some(code) = cmd_code(args.rest) else { return Label::new("cmd") };
    // `^` escapes the next character. An escaped space belongs to a path, as in
    // `C:\Program^ Files\nodejs\npm.cmd`, and must not split it.
    let code = match code.contains('^') {
        true => Cow::Owned(code.replace("^ ", "_").replace('^', "")),
        false => Cow::Borrowed(code),
    };
    Label::new(match first_command(&code) {
        Some(command) => format!("cmd {command}"),
        None => "cmd".to_string(),
    })
}

/// The command that `cmd /c` or `cmd /k` runs.
fn cmd_code(args: &str) -> Option<&str> {
    let mut rest = args.trim_start();
    let code = loop {
        // Switches may be glued together: `/d/s/c"npm run build"`.
        let switch = rest.strip_prefix('/')?;
        let letter = switch.chars().next()?;
        let after = &switch[letter.len_utf8()..];
        if matches!(letter.to_ascii_lowercase(), 'c' | 'k' | 'r') {
            break after.trim();
        }
        let value = after.find(|c: char| c == '/' || c.is_whitespace()).unwrap_or(after.len());
        rest = after[value..].trim_start();
    };
    let Some(inner) = code.strip_prefix('"') else { return Some(code) };
    let quoted_program = inner.find('"').is_some_and(|end| {
        let path = inner[..end].to_ascii_lowercase();
        path.contains(['\\', '/'])
            && [".exe", ".cmd", ".bat", ".com"].iter().any(|ext| path.ends_with(ext))
    });
    if quoted_program {
        return Some(code);
    }
    // Otherwise cmd removes the first and the last quote.
    Some(inner.strip_suffix('"').unwrap_or(inner))
}

fn powershell_label(name: &str, mut args: Words) -> Label {
    const VALUED: &[&str] = &[
        "executionpolicy",
        "windowstyle",
        "version",
        "outputformat",
        "inputformat",
        "configurationname",
        "workingdirectory",
        "settingsfile",
        "psconsolefile",
        "custompipename",
    ];
    loop {
        let before = args.rest;
        let Some(word) = args.next() else { return Label::new(name) };
        let Some(option) = word.strip_prefix('-') else {
            return if word.to_ascii_lowercase().ends_with(".ps1") {
                Label::new(format!("{name} {}", file_name(&word)))
            } else {
                inline_label(name, before)
            };
        };
        // Options can be shortened as long as they are unambiguous.
        let option = option.to_ascii_lowercase();
        let is = |full: &str| !option.is_empty() && full.starts_with(option.as_str());
        if is("file") {
            let script = args.next().unwrap_or_default();
            return Label::new(format!("{name} {}", file_name(&script)));
        } else if is("command") {
            return inline_label(name, args.rest);
        } else if is("encodedcommand") || option == "ec" {
            return Label::new(format!("{name} -EncodedCommand"));
        } else if VALUED.iter().any(|full| is(full)) || option == "ep" || option == "wd" {
            args.next();
        }
    }
}

// Tools with subcommands

/// Tools whose first argument says what they do, each with the options that take a
/// value and may come before it.
const TOOLS: &[(&str, &[&str])] = &[
    (
        "git",
        &[
            "-C",
            "-c",
            "--git-dir",
            "--work-tree",
            "--namespace",
            "--config-env",
            "--attr-source",
            // Only used by git itself, for example while it clones with --depth.
            "--shallow-file",
        ],
    ),
    ("cargo", &["-C", "-Z", "--config", "--color"]),
    ("docker", &["-H", "-c", "-l", "--host", "--context", "--config", "--log-level"]),
    ("podman", &["--url", "--connection", "--log-level", "--root"]),
    ("kubectl", &["-n", "-s", "--namespace", "--context", "--kubeconfig"]),
    ("go", &["-C"]),
    ("uv", &["--directory", "--project", "--config-file", "--color", "--with", "-p", "--python"]),
    ("dotnet", &[]),
    ("gradle", &["-p", "-b", "-c", "-g", "-I", "-x", "--project-dir", "--gradle-user-home"]),
    ("mvn", &["-f", "-s", "-gs", "-t", "-P", "-pl", "-T", "-l", "-rf"]),
    ("npm", &["-C", "-w", "--prefix", "--workspace", "--loglevel"]),
    ("pnpm", &["-C", "-F", "--dir", "--filter", "--loglevel"]),
    ("yarn", &["--cwd"]),
    ("rustup", &[]),
];
/// Tools that start something the user named, as in `npm run build`.
const RUNNERS: &[&str] = &["npm", "pnpm", "yarn", "uv", "go"];

fn find_tool(name: &str) -> Option<(&'static str, &'static [&'static str])> {
    TOOLS.iter().copied().find(|(tool, _)| name.eq_ignore_ascii_case(tool))
}

fn tool_label(name: &str, mut args: Words) -> Label {
    let valued = find_tool(name).map_or(&[][..], |(_, valued)| valued);
    let Some(command) = operand(&mut args, valued) else { return Label::new(name) };
    // `dotnet path/to/program.dll`
    if name == "dotnet" && command.to_ascii_lowercase().ends_with(".dll") {
        return Label::new(format!("{name} {}", file_name(&command)));
    }
    if !is_plain_word(&command) {
        return Label::new(name);
    }
    let runs = matches!(&*command, "run" | "run-script" | "exec" | "x" | "dlx");
    let target = if runs && RUNNERS.contains(&name) { operand(&mut args, valued) } else { None };
    Label::with_detail(format!("{name} {command}"), target.map(|t| program_name(&t).to_string()))
}

/// The next word that is not an option, an option's value or a toolchain (`+nightly`).
fn operand<'a>(args: &mut Words<'a>, valued: &[&str]) -> Option<Cow<'a, str>> {
    while let Some(word) = args.next() {
        if word == "--" {
            return args.next();
        }
        if !word.starts_with(['-', '+']) {
            return Some(word);
        }
        if valued.contains(&&*word) {
            args.next();
        }
    }
    None
}

fn is_plain_word(word: &str) -> bool {
    !word.is_empty()
        && word.len() <= 24
        && word.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':'))
        && !word.starts_with('-')
}

// Compilers and linkers

fn crate_name(mut args: Words) -> Option<String> {
    while let Some(word) = args.next() {
        let name = match word.strip_prefix("--crate-name") {
            Some("") => args.next()?.into_owned(),
            Some(name) => name.strip_prefix('=')?.to_string(),
            None if word.ends_with(".rs") && !word.starts_with('-') => file_name(&word).to_string(),
            None => continue,
        };
        // Cargo uses this name when it only asks for properties of the target.
        return Some(name).filter(|n| n != "___");
    }
    None
}

/// The crate a build script belongs to, from `build/<crate>-<hash>/build-script-build`
/// or `build/<crate>/<hash>/out/build_script_build`.
fn build_script_package(exe_path: &str) -> Option<String> {
    let parts = components(exe_path);
    let (_, dirs) = parts.split_last()?;
    let dir = dirs.iter().rfind(|d| **d != "out" && !is_hash(d))?;
    Some(without_hash(dir).into_owned()).filter(|d| d != "build" && d != "deps")
}

/// `gcc`, `clang-17`, `x86_64-linux-gnu-g++-13`, `cl`, and the compiler proper of GCC.
fn is_c_compiler(program: &str) -> bool {
    let name = program.trim_end_matches(|c: char| c.is_ascii_digit() || matches!(c, '.' | '-'));
    let name = name.rsplit('-').next().unwrap_or(name);
    matches!(
        name,
        "cc" | "c++" | "gcc" | "g++" | "clang" | "clang++" | "cl" | "cc1plus" | "cc1obj" | "nvcc"
    )
}

fn is_linker(program: &str) -> bool {
    let name = program.rsplit('-').next().unwrap_or(program);
    matches!(name, "ld" | "ld64" | "ld64.lld" | "lld" | "link" | "lib" | "mold" | "collect2")
        || name.starts_with("ld.")
}

fn compiled_file(mut args: Words) -> Option<String> {
    const SOURCES: &[&str] =
        &["c", "cc", "cpp", "cxx", "c++", "m", "mm", "s", "S", "C", "i", "ii", "cu", "ixx", "cppm"];
    let mut output = None;
    while let Some(word) = args.next() {
        if word == "-o" {
            output = args.next();
        } else if !word.starts_with('-') {
            // `/Tp` and `/Tc` tell MSVC the language of the file that follows.
            let path = word.strip_prefix("/Tp").or(word.strip_prefix("/Tc")).unwrap_or(&word);
            let file = file_name(path);
            if file.rsplit_once('.').is_some_and(|(_, ext)| SOURCES.contains(&ext)) {
                return Some(file.to_string());
            }
        }
    }
    output.map(|o| without_hash(file_name(&o)).into_owned())
}

fn linked_file(mut args: Words) -> Option<String> {
    while let Some(word) = args.next() {
        let path = if word == "-o" {
            args.next()?
        } else if word.starts_with(['/', '-'])
            && word.get(1..5).is_some_and(|option| option.eq_ignore_ascii_case("out:"))
        {
            Cow::Owned(word[5..].to_string())
        } else {
            continue;
        };
        return Some(without_hash(file_name(&path)).into_owned());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdata::{span, Rng};

    fn process(exe_path: &str, command_line: &str) -> ProcessSpan {
        let mut p = span(1, None, file_name(exe_path), 0.0, 1.0);
        p.exe_path = exe_path.to_string();
        p.command_line = Some(command_line.to_string());
        p
    }

    fn name(exe: &str, command_line: &str) -> String {
        label(&process(exe, command_line)).name
    }

    fn detail(exe: &str, command_line: &str) -> Option<String> {
        label(&process(exe, command_line)).detail
    }

    /// Checks `(executable, command line, expected name)`.
    fn check(cases: &[(&str, &str, &str)]) {
        for (exe, line, want) in cases {
            assert_eq!(name(exe, line), *want, "{line}");
        }
    }

    #[test]
    fn words_follow_windows_quoting() {
        let words = |s: &str| Words::new(s).map(Cow::into_owned).collect::<Vec<_>>();
        assert_eq!(words(r"a  b\c d"), ["a", r"b\c", "d"]);
        assert_eq!(words(r#""C:\a b\" x"#), [r#"C:\a b" x"#]);
        assert_eq!(words(r#""C:\a b\\" x"#), [r"C:\a b\", "x"]);
        assert_eq!(words(r#"/OUT:"C:\a b\c.exe" y"#), [r"/OUT:C:\a b\c.exe", "y"]);
        assert_eq!(words(r#""say \"hi\" now" """#), [r#"say "hi" now"#, ""]);
        assert_eq!(words("'a b' it's fine"), ["a b", "it's", "fine"]);
        assert_eq!(words(r"C:\Users\O'Brien\x y"), [r"C:\Users\O'Brien\x", "y"]);
        assert_eq!(words("\"never closed"), ["never closed"]);
        assert!(words(" \t\n").is_empty());
    }

    #[test]
    fn plain_programs() {
        check(&[
            (r"C:\tools\Foo.EXE", "foo bar", "Foo"),
            ("/usr/bin/tsc", "tsc -p .", "tsc"),
            ("", "", "(unknown)"),
            (".exe", "", ".exe"),
            ("/app/target/debug/deps/app-0123456789abcdef", "x", "app"),
        ]);
        let mut p = span(1, None, "(exited too fast)", 0.0, 1.0);
        p.command_line = None;
        assert_eq!(label(&p), Label::new("(exited too fast)"));
    }

    #[test]
    fn node_scripts() {
        let node = r"C:\Program Files\nodejs\node.exe";
        check(&[
            ("/usr/bin/node", "node /w/node_modules/typescript/bin/tsc -p .", "node tsc"),
            ("/usr/bin/node", "node /w/node_modules/.bin/tsc -p .", "node tsc"),
            (node, &format!(r#""{node}" "C:\my app\node_modules\vite\bin\vite.js""#), "node vite"),
            (node, &format!(r"{node} --no-warnings .\node_modules\vite\bin\vite.js"), "node vite"),
            (
                "node",
                "node /w/node_modules/.pnpm/a@9/node_modules/a/bin/eslint.js .",
                "node eslint",
            ),
            ("node", "node /w/node_modules/@angular/cli/lib/cli/index.js", "node @angular/cli"),
            ("node", "node /w/node_modules/jest-worker/build/processChild.js", "node jest-worker"),
            ("node", "node --require ts-node/register /w/server/index.ts", "node server"),
            ("node", "node -r dotenv/config scripts/build.mjs", "node build.mjs"),
            ("node", "node /home/me/shop/dist/main.js", "node shop"),
            ("node", r"node  src\index.js ", "node src/index.js"),
            ("node", "node index.js", "node index.js"),
            ("node", r"node C:\index.js", "node index.js"),
            ("node", "node -e \"require('child_process')\"", "node -e"),
            ("node", "node --print 1+1", "node -p"),
            ("node", "node --inspect", "node"),
            ("node", "node", "node"),
            ("node", "", "node"),
        ]);
    }

    #[test]
    fn package_managers() {
        let npm = r"C:\Program Files\nodejs\node_modules\npm\bin\npm-cli.js";
        check(&[
            ("node.exe", &format!("\"node.exe\"  \"{npm}\" run build"), "npm run"),
            ("node", "node /usr/lib/npm/bin/npm-cli.js --prefix web install", "npm install"),
            ("node", "node /usr/bin/npm test", "npm test"),
            ("node", "node /usr/bin/npm", "npm"),
            ("node", "node /usr/lib/npm/bin/npx-cli.js --yes prettier .", "npx"),
            ("node", "node /w/.yarn/releases/yarn-4.1.0.cjs workspaces foreach", "yarn workspaces"),
            ("node", "node /x/corepack/dist/pnpm.js --filter web run dev", "pnpm run"),
            ("node", r"node C:\n\node_modules\npm\bin\npm-prefix.js", "node npm-prefix"),
            // Titles that replaced the original command line.
            ("/usr/bin/node", "npm run build", "npm run"),
            ("/usr/bin/node", "next-server (v15.1.0)", "node next-server"),
        ]);
        assert_eq!(detail("node", &format!("node \"{npm}\" run build")).unwrap(), "build");
        assert_eq!(detail("node", "npm run build").unwrap(), "build");
        assert_eq!(detail("node", "node /b/npx-cli.js --yes prettier .").unwrap(), "prettier");
        assert_eq!(detail("node", &format!("node \"{npm}\" install")), None);
    }

    #[test]
    fn bun_and_deno() {
        check(&[
            ("bun", "bun run build", "bun run"),
            ("bun", "bun run ./scripts/gen.ts", "bun gen.ts"),
            ("bun", "bun --cwd web install", "bun install"),
            ("bun", "bun server.ts", "bun server.ts"),
            ("deno.exe", "deno.exe run -A --unstable main.ts", "deno main.ts"),
            ("deno", "deno", "deno"),
        ]);
        assert_eq!(detail("bun", "bun run build").unwrap(), "build");
        assert_eq!(detail("deno", "deno task dev").unwrap(), "dev");
    }

    #[test]
    fn python_scripts() {
        check(&[
            ("/usr/bin/python3.12", "python3 -m pytest -x", "python pytest"),
            ("python", "python -Im pip install x", "python pip"),
            ("python", "python -mhttp.server", "python http.server"),
            ("python.exe", "python.exe -c \"print(1)\"", "python -c"),
            ("python", "python -u -W ignore -X dev script.py --flag", "python script.py"),
            ("pythonw.exe", "pythonw.exe app.pyw", "python app.pyw"),
            ("py.exe", "py -3.12 setup.py build", "py setup.py"),
            ("python", "python /v/lib/site-packages/black/__main__.py .", "python black"),
            ("python.exe", r#""C:\v\python.exe" "C:\v\Scripts\pytest.exe" -q"#, "python pytest"),
            ("python", "python -", "python"),
            (
                "python.exe",
                r#""C:\p\python.exe" "-B" "-c" "from multiprocessing.spawn import spawn_main; spawn_main(parent_pid=1)" "--multiprocessing-fork""#,
                "python",
            ),
        ]);
        assert_eq!(detail("python", "python script.py"), None);
    }

    #[test]
    fn other_interpreters() {
        let maven = "org.codehaus.plexus.classworlds.launcher.Launcher";
        check(&[
            ("ruby", "ruby -I lib -rbundler/setup /gems/bin/rspec spec", "ruby rspec"),
            ("ruby3.2", "ruby3.2 -e 'puts 1'", "ruby -e"),
            ("ruby", "puma 6.4 (tcp://localhost)", "ruby puma"),
            ("perl", "perl -w -Mstrict -I lib Makefile.PL", "perl Makefile.PL"),
            ("perl", "perl -lane print", "perl -e"),
            ("perl", "perl -i.orig fix.pl x", "perl fix.pl"),
            ("php8.3", "php8.3 -d memory_limit=-1 artisan migrate", "php artisan"),
            ("java", "java -Xmx2g -cp a.jar:b.jar org.example.app.Server", "java Server"),
            ("java.exe", r#""C:\j\java.exe" -Dx=y -jar "C:\my libs\foo.jar" a"#, "java foo.jar"),
            ("java", "java -m com.example/com.example.Tool", "java Tool"),
            ("java", "java Hi.java", "java Hi.java"),
            ("java", &format!("java -classpath /m/boot.jar {maven} package"), "java maven"),
            ("java", "java -version", "java"),
        ]);
    }

    #[test]
    fn shells() {
        check(&[
            ("/usr/bin/dash", "sh -c make all", "sh: make"),
            ("/usr/bin/dash", "/bin/sh -c -- make all", "sh: make"),
            ("bash.exe", r#""C:\Git\bash.exe" -c "cd web && CI=1 npm run build""#, "bash: npm"),
            ("bash", "bash -eo pipefail -c cd x; ./configure --prefix=/y", "bash: configure"),
            ("bash", "bash --noprofile --norc -eo pipefail /tmp/step.sh", "bash step.sh"),
            ("bash", "-bash", "bash"),
            ("sh", "sh -s -- --yes", "sh"),
            ("sh", "sh -c for i in 1 2 3; do sleep 1; done", "sh: sleep"),
            ("sh", "sh -c # a comment\nset -e\nexec cc -c a.c", "sh: cc"),
            ("sh", "sh -c . ./env.sh && cargo build", "sh: cargo"),
            ("sh", "sh -c make >log 2>&1 && echo ok", "sh: make"),
            ("sh", "sh -c cd x 2>&1 && make", "sh: make"),
            ("sh", "sh -c cd /tmp", "sh: cd"),
            ("sh", "sh -c", "sh -c"),
            ("sh", "sh /w/node_modules/.bin/tsc -p .", "sh tsc"),
            ("zsh", "zsh -lc 'make all'", "zsh: make"),
            ("fish", "fish build.fish", "fish build.fish"),
            ("busybox", "busybox sh -c make", "sh: make"),
            ("coreutils", "sleep 5", "sleep"),
        ]);
    }

    #[test]
    fn windows_shells() {
        check(&[
            (
                "cmd.exe",
                r#"cmd.exe /e:ON /v:OFF /d /c ""C:\path\npm.cmd" run build""#,
                "cmd npm.cmd",
            ),
            ("cmd.exe", r#"cmd.exe /d /c ""C:\Program Files\nodejs\npm.CMD" ci""#, "cmd npm.cmd"),
            ("cmd.exe", r#"cmd /c "C:\Program Files\nodejs\npm.cmd" run build"#, "cmd npm.cmd"),
            ("cmd.exe", r#"cmd.exe /d /s /c "C:\Program^ Files\n\npm.CMD ^"ci^"""#, "cmd npm.cmd"),
            ("cmd.exe", r#"cmd.exe /c CALL "C:\n\\node.exe" "C:\n\npm-prefix.js""#, "cmd node"),
            ("cmd.exe", "cmd.exe /d /s /c node src/index.js && node hidden.js", "cmd node"),
            ("cmd.exe", r#"cmd /d/s/c"cd /d x && vite build""#, "cmd vite"),
            ("cmd.exe", "cmd.exe", "cmd"),
            ("cmd.exe", "cmd.exe /é", "cmd"),
            (
                "powershell.exe",
                r#""C:\p\powershell.exe" -NoProfile -Command "git --version; npm --version""#,
                "powershell: git",
            ),
            (
                "powershell.exe",
                r"powershell -NoP -ExecutionPolicy Bypass -File .\build.ps1 -x",
                "powershell build.ps1",
            ),
            ("pwsh", "pwsh -command . '/tmp/run step.ps1'", "pwsh: run step.ps1"),
            ("pwsh", r#"pwsh -c "$x = 1; & 'C:\a b\tool.exe' go""#, "pwsh: tool"),
            ("pwsh", "pwsh -enc ZQBjAGgAbwA=", "pwsh -EncodedCommand"),
            ("pwsh", "pwsh ./deploy.ps1", "pwsh deploy.ps1"),
        ]);
    }

    #[test]
    fn subcommands() {
        check(&[
            ("git.exe", "git -C sub -c core.x=y fetch --quiet origin", "git fetch"),
            ("git", "git --version", "git"),
            (
                "git.exe",
                "git --shallow-file C:/w/.git/shallow.lock index-pack --stdin --fix-thin",
                "git index-pack",
            ),
            ("git", "git --config-env http.x=Y --attr-source HEAD~1 status", "git status"),
            ("cargo", "cargo +nightly --config x build --release", "cargo build"),
            ("docker", "docker --context remote build -t x .", "docker build"),
            ("go", "go build ./...", "go build"),
            ("uv", "uv sync", "uv sync"),
            ("dotnet", "dotnet build -c Release", "dotnet build"),
            ("dotnet", r#"dotnet "C:\sdk\MSBuild.dll" /m"#, "dotnet MSBuild.dll"),
            ("git-remote-https", "git-remote-https origin https://x", "git-remote-https"),
            ("make", "make all", "make"),
        ]);
        assert_eq!(detail("uv", "uv run --with x pytest -q").unwrap(), "pytest");
        assert_eq!(detail("git", "git fetch origin"), None);
    }

    #[test]
    fn compiler_details() {
        for (exe, line, want) in [
            ("rustc", "rustc --crate-name syn --edition=2021 src/lib.rs", Some("syn")),
            ("rustc.exe", "rustc.exe -vV", None),
            ("rustc", "rustc - --crate-name ___ --print=file-names", None),
            ("rustc", "rustc hello.rs", Some("hello.rs")),
            ("gcc", "gcc -O2 -I. -c src/a.c -o a.o", Some("a.c")),
            ("x86_64-linux-gnu-g++-13", "g++ -MF x.d -c /src/b.cpp", Some("b.cpp")),
            ("clang", "clang a.o b.o -o /out/app", Some("app")),
            ("cc1plus", "cc1plus -quiet c.cc -o /tmp/x.s", Some("c.cc")),
            ("cl.exe", r#"cl.exe /nologo /c /Fo"x y\d.obj" "x y\d.cpp""#, Some("d.cpp")),
            ("clang-cl.exe", r"clang-cl.exe /c /Tpe.cxx", Some("e.cxx")),
            ("gcc", "gcc --version", None),
            ("ld", "ld -plugin x.so -o /w/target/debug/deps/app-0123456789abcdef", Some("app")),
            ("link.exe", r#""link.exe" /NOLOGO a.o "/OUT:C:\my dir\app.exe""#, Some("app.exe")),
            ("lld-link.exe", "lld-link.exe -out:app.dll", Some("app.dll")),
            ("ld64.lld", "ld64.lld -objc_abi_version 2 -o lib.dylib", Some("lib.dylib")),
            ("link.exe", "link.exe @args.rsp", None),
            ("clang-tidy", "clang-tidy a.c", None),
        ] {
            assert_eq!(detail(exe, line).as_deref(), want, "{line}");
        }
        assert_eq!(name("clang", "clang a.o -o app"), "clang");

        let go = "/go/pkg/tool/linux_amd64/compile";
        assert_eq!(detail(go, "compile -o $WORK/b1/_pkg_.a -p net/http").unwrap(), "net/http");
        assert_eq!(detail("/bin/compile", "compile -p x"), None);
    }

    #[test]
    fn compiler_caches_name_the_compiler() {
        let l = label(&process("sccache", "sccache /r/bin/rustc --crate-name syn"));
        assert_eq!(l, Label::with_detail("sccache rustc", Some("syn".into())));
        assert_eq!(name("sccache", "sccache --show-stats"), "sccache");
    }

    #[test]
    fn build_scripts_name_their_crate() {
        for path in [
            "/w/target/debug/build/ring-0123456789abcdef/build-script-build",
            r"C:\w\target\debug\build\ring/0123456789abcdef\out\build_script_build.exe",
        ] {
            let l = label(&process(path, "x"));
            assert_eq!(l, Label::with_detail("build-script-build", Some("ring".into())));
        }
    }

    #[test]
    fn labels_are_short_and_printable() {
        let l = name("python", &format!("python {}.py", "x".repeat(200)));
        assert_eq!(l.chars().count(), 40);
        assert!(l.ends_with('…'));
        assert_eq!(name("python", "python \"a\x1b[31m\n\u{202e}b.py\""), "python a [31m b.py");
        let exact = "x".repeat(40);
        assert_eq!(name(&exact, ""), exact);
    }

    #[test]
    fn odd_command_lines_never_panic() {
        const PIECES: &[&str] = &[
            "\"",
            "'",
            "\\",
            "\\\"",
            " ",
            " ",
            "\n",
            "-",
            "--",
            "-c",
            "-m",
            "/c",
            "/",
            "é",
            "日本",
            "=",
            "&&",
            "&",
            ";",
            "^",
            "$",
            "(",
            ".",
            "..",
            "node_modules",
            "@",
            ":",
            ".js",
            "index.js",
            "run",
            "-o",
            "/OUT:",
            "--crate-name",
            "x",
            "\u{0}",
            "\u{202e}",
            "%",
        ];
        const PROGRAMS: &[&str] = &[
            "node",
            "bun",
            "python3",
            "py",
            "ruby",
            "perl",
            "php",
            "java",
            "sh",
            "bash",
            "pwsh",
            "cmd.exe",
            "git",
            "npm",
            "dotnet",
            "rustc",
            "gcc",
            "link.exe",
            "busybox",
            "sccache",
            "build-script-build",
            "compile",
            "é.exe",
            "",
            "'",
        ];
        let mut rng = Rng::new(7);
        for _ in 0..20_000 {
            let args: String =
                (0..rng.below(14)).map(|_| PIECES[rng.below(PIECES.len())]).collect();
            let exe = PROGRAMS[rng.below(PROGRAMS.len())];
            let line = if rng.below(4) == 0 { args } else { format!("{exe} {args}") };
            let mut p = process(exe, &line);
            p.exe_path = if rng.below(2) == 0 { exe.to_string() } else { line.clone() };
            let l = label(&p);
            for text in std::iter::once(&l.name).chain(&l.detail) {
                let count = text.chars().count();
                assert!((1..=40).contains(&count), "{line:?} -> {text:?}");
                assert!(!text.contains(char::is_control), "{line:?} -> {text:?}");
            }
        }
    }

    #[test]
    fn very_long_command_lines() {
        for exe in ["gcc", "node", "cmd.exe", "sh", "java", "link.exe", "sccache"] {
            for piece in ["a.o ", "\"", "\\", "x", "-x ", "/c;", "sccache "] {
                let line = format!("{exe} {}", piece.repeat(32 * 1024 / piece.len()));
                assert!(name(exe, &line).chars().count() <= 40);
            }
        }
    }

    #[test]
    fn waiting_on_names_leaves_only() {
        let mut all = vec![span(1, None, "cargo", 0.0, 1.0), span(2, Some(1), "make", 0.0, 1.0)];
        all.extend((3..7).map(|i| span(i, Some(1), "rustc", 0.0, 1.0)));
        all.push(span(7, Some(3), "ld", 0.0, 1.0));
        assert_eq!(waiting_on(&mut all.iter()), "rustc ×3, make, ld");
        all.extend((8..10).map(|i| span(i, Some(1), "cc", 0.0, 1.0)));
        all.push(span(10, Some(1), "ar", 0.0, 1.0));
        assert_eq!(waiting_on(&mut all.iter()), "rustc ×3, cc ×2, make, +2 more");
        assert_eq!(waiting_on(&mut std::iter::empty()), "");
    }

    #[test]
    fn waiting_on_ignores_console_hosts() {
        let all = [span(1, None, "ping.exe", 0.0, 1.0), span(2, Some(1), "conhost.exe", 0.0, 1.0)];
        assert_eq!(waiting_on(&mut all.iter()), "ping");
        assert_eq!(waiting_on(&mut all[1..].iter()), "conhost");
    }
}

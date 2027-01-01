//! Reading trace files that may be damaged, foreign or hostile.
//!
//! After [`parse`] the rest of the program can rely on finite, non-negative times within
//! plausible bounds, a process forest without cycles, and text without terminal escapes.

use std::borrow::Cow;
use std::collections::HashMap;

use serde::de::{DeserializeOwned, IgnoredAny};
use serde::Deserialize;

use crate::model::{ProcessSpan, StallEvent, TimedLine, Trace, TRACE_SCHEMA_VERSION};
use crate::time;

/// About 30 years. Sums and ratios of such times are still exact enough and finite.
const MAX_MS: f64 = 1e12;
const MAX_PROCESSES: usize = 1_000_000;
const MAX_LINES: usize = 1_000_000;
const MAX_STALLS: usize = 10_000;
const MAX_SAMPLES: usize = 10_000;
/// Of all processes together.
const MAX_CPU_SAMPLES: usize = 5_000_000;
/// Per stall. We write a handful, and reports spend time on each of them.
const MAX_ACTIVE: usize = 20;
/// More than any disk holds, and far enough from the limit of `u64` to add a few up.
const MAX_BYTES: u64 = 1 << 60;
/// Deeper nesting is cut, so that recursive code cannot exhaust the stack.
const MAX_DEPTH: u32 = 256;
/// Characters of a name or a line of output. Our own are shorter.
const MAX_TEXT: usize = 1_000;
/// More than any system passes to a program.
const MAX_ARGUMENTS: usize = 1_000_000;
const MAX_WARNINGS: usize = 1_000;

/// Parse a complete trace. The error is a reason that fits into one line.
pub fn parse(json: &[u8]) -> Result<Trace, String> {
    let mut trace: Trace = parse_as(json)?;
    check(&mut trace)?;
    Ok(trace)
}

/// Parse selected fields of a trace without checking them.
pub fn parse_as<T: DeserializeOwned>(json: &[u8]) -> Result<T, String> {
    let json = &*decode(json);
    #[derive(Deserialize)]
    struct Header {
        schema_version: u32,
    }
    // serde would accept an array with the fields in order as well.
    if json.trim_ascii_start().starts_with(b"[") {
        return Err("this is not a lagtree trace".to_string());
    }
    // Checked separately: the format of a newer version is unknown, so its fields must
    // not decide about the error message.
    let header: Header = serde_json::from_slice(json).map_err(|e| match e.classify() {
        serde_json::error::Category::Eof if json.iter().all(u8::is_ascii_whitespace) => {
            "the file is empty".to_string()
        }
        serde_json::error::Category::Eof => {
            "the file is damaged: it ends in the middle of the data".to_string()
        }
        serde_json::error::Category::Syntax => {
            format!("the file is damaged: no valid JSON at line {} column {}", e.line(), e.column())
        }
        _ => "this is not a lagtree trace".to_string(),
    })?;
    match header.schema_version {
        0 => Err("this is not a lagtree trace".to_string()),
        1..=TRACE_SCHEMA_VERSION => {
            check_counts(json)?;
            parse_fields(json)
        }
        newer => Err(format!(
            "it was written by a newer lagtree (format {newer}, this version reads up to \
             {TRACE_SCHEMA_VERSION})"
        )),
    }
}

fn parse_fields<T: DeserializeOwned>(json: &[u8]) -> Result<T, String> {
    // Messages can quote values from the file.
    serde_json::from_slice(json).or_else(|e| invalid(&printable(&e.to_string(), 160)))
}

fn invalid<T>(what: &str) -> Result<T, String> {
    Err(format!("this is not a valid lagtree trace: {what}"))
}

/// JSON as UTF-8 without a byte order mark. Windows PowerShell 5.1 writes UTF-16 when
/// output is redirected with `>`, and some editors add a mark to UTF-8.
fn decode(bytes: &[u8]) -> Cow<'_, [u8]> {
    let utf16 = |rest: &[u8], unit: fn([u8; 2]) -> u16| {
        let units = rest.chunks_exact(2).map(|pair| unit([pair[0], pair[1]]));
        let text = char::decode_utf16(units).map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER));
        Cow::Owned(text.collect::<String>().into_bytes())
    };
    match bytes {
        [0xef, 0xbb, 0xbf, rest @ ..] => Cow::Borrowed(rest),
        [0xff, 0xfe, rest @ ..] => utf16(rest, u16::from_le_bytes),
        [0xfe, 0xff, rest @ ..] => utf16(rest, u16::from_be_bytes),
        _ => Cow::Borrowed(bytes),
    }
}

/// Refuse millions of strings before they are read: an empty one takes three bytes in
/// the file, but many times more in memory. `IgnoredAny` takes none.
fn check_counts(json: &[u8]) -> Result<(), String> {
    #[derive(Default, Deserialize)]
    #[serde(default)]
    struct Counts {
        command: Vec<IgnoredAny>,
        warnings: Vec<IgnoredAny>,
    }
    let counts: Counts = parse_fields(json)?;
    if counts.command.len() > MAX_ARGUMENTS || counts.warnings.len() > MAX_WARNINGS {
        return invalid("implausibly many entries");
    }
    Ok(())
}

/// `text` without control characters, cut after `max` characters.
fn printable(text: &str, max: usize) -> String {
    text.chars().filter(|c| !c.is_control()).take(max).collect()
}

fn check(t: &mut Trace) -> Result<(), String> {
    if !time::is_run_id(&t.id) {
        return invalid("bad run id");
    }
    if time::parse_rfc3339(&t.started_at_utc).is_none() {
        return invalid("bad start time");
    }
    if t.command.is_empty() {
        return invalid("no command");
    }
    if t.processes.len() > MAX_PROCESSES
        || t.lines.len() > MAX_LINES
        || t.stalls.len() > MAX_STALLS
        || t.processes.iter().map(|p| p.cpu_samples.len()).sum::<usize>() > MAX_CPU_SAMPLES
        || t.multi_run.as_ref().is_some_and(|m| m.wall_ms_samples.len() > MAX_SAMPLES)
    {
        return invalid("implausibly many entries");
    }

    // Reports show these outside of code. Without dots, slashes and line breaks they
    // cannot become links or Markdown blocks.
    for text in [&mut t.os, &mut t.arch] {
        keep(text, |c| c.is_ascii_alphanumeric() || c == '_');
    }
    keep(&mut t.tool_version, |c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'));
    // Something like `www.example.com` would still become a link.
    if !t.tool_version.starts_with(|c: char| c.is_ascii_digit()) {
        t.tool_version.clear();
    }
    for text in t.command.iter_mut().chain([&mut t.cwd]).chain(&mut t.warnings) {
        clean(text, usize::MAX);
    }
    t.cpus = t.cpus.max(1);
    clamp_ms(&mut t.wall_ms);
    clamp_ms(&mut t.total_cpu_ms);
    clamp_ms(&mut t.stall_threshold_ms);
    t.peak_rss_bytes = t.peak_rss_bytes.min(MAX_BYTES);
    t.total_io_bytes = t.total_io_bytes.min(MAX_BYTES);

    let io = t.processes.iter().fold(0u64, |sum, p| sum.saturating_add(p.io_bytes));
    if io > MAX_BYTES {
        return invalid("implausible byte counts");
    }
    for p in &mut t.processes {
        check_process(p, t.wall_ms);
    }
    if !link_processes(&mut t.processes) {
        return invalid("process ids are not unique");
    }
    t.lines.iter_mut().for_each(check_line);
    t.stalls.iter_mut().for_each(check_stall);
    check_multi_run(t);
    Ok(())
}

fn clamp_ms(ms: &mut f64) {
    *ms = if ms.is_finite() { ms.clamp(0.0, MAX_MS) } else { 0.0 };
}

/// Replace control characters except newlines and tabs, and limit the length.
pub fn clean(text: &mut String, max_chars: usize) {
    let unwanted = |c: char| c.is_control() && c != '\n' && c != '\t';
    if text.contains(unwanted) {
        *text = text.replace(unwanted, "\u{fffd}");
    }
    if let Some((cut, _)) = text.char_indices().nth(max_chars) {
        text.truncate(cut);
    }
}

/// Reduce a short identifier to its usual characters, which must be ASCII.
fn keep(text: &mut String, usual: fn(char) -> bool) {
    text.retain(usual);
    text.truncate(20);
}

fn check_process(p: &mut ProcessSpan, wall_ms: f64) {
    clean(&mut p.name, MAX_TEXT);
    clean(&mut p.exe_path, usize::MAX);
    if let Some(command_line) = &mut p.command_line {
        clean(command_line, usize::MAX);
    }
    for ms in [&mut p.start_ms, &mut p.end_ms, &mut p.cpu_user_ms, &mut p.cpu_kernel_ms] {
        clamp_ms(ms);
    }
    p.start_ms = p.start_ms.min(wall_ms);
    p.end_ms = p.end_ms.clamp(p.start_ms, wall_ms);
    p.peak_rss_bytes = p.peak_rss_bytes.min(MAX_BYTES);
    // Time goes forward and CPU time never shrinks. False for NaN as well.
    let mut last = (0.0, 0.0);
    p.cpu_samples.retain(|&(ms, cpu)| {
        let ascends = ms > last.0 && ms <= MAX_MS && cpu >= last.1 && cpu <= MAX_MS;
        if ascends {
            last = (ms, cpu);
        }
        ascends
    });
}

/// Remove links to unknown parents, cycles, and excessive nesting. Returns false if ids
/// are ambiguous.
fn link_processes(processes: &mut [ProcessSpan]) -> bool {
    let index: HashMap<u64, usize> = processes.iter().enumerate().map(|(i, p)| (p.id, i)).collect();
    if index.len() != processes.len() {
        return false;
    }
    const UNSEEN: u32 = u32::MAX;
    const ON_PATH: u32 = u32::MAX - 1;
    let mut depth = vec![UNSEEN; processes.len()];
    let mut path = Vec::new();
    for start in 0..processes.len() {
        // Walk up to a process whose depth is known, then back down.
        let mut at = start;
        while depth[at] == UNSEEN {
            depth[at] = ON_PATH;
            path.push(at);
            let parent = processes[at].parent_id.and_then(|id| index.get(&id).copied());
            match parent {
                Some(parent) if depth[parent] != ON_PATH => at = parent,
                _ => processes[at].parent_id = None,
            }
        }
        while let Some(i) = path.pop() {
            let parent = processes[i].parent_id.map(|id| depth[index[&id]] + 1);
            depth[i] = parent.filter(|d| *d < MAX_DEPTH).unwrap_or(0);
            if depth[i] == 0 {
                processes[i].parent_id = None;
            }
        }
    }
    true
}

fn check_line(line: &mut TimedLine) {
    clamp_ms(&mut line.ts_ms);
    clamp_ms(&mut line.delta_ms);
    clean(&mut line.text, MAX_TEXT);
}

fn check_stall(stall: &mut StallEvent) {
    for ms in [&mut stall.start_ms, &mut stall.end_ms, &mut stall.duration_ms, &mut stall.cpu_ms] {
        clamp_ms(ms);
    }
    stall.end_ms = stall.end_ms.max(stall.start_ms);
    for line in [&mut stall.previous_line, &mut stall.next_line].into_iter().flatten() {
        clean(line, MAX_TEXT);
    }
    stall.active_processes.truncate(MAX_ACTIVE);
    for c in &mut stall.active_processes {
        clamp_ms(&mut c.overlap_ms);
        clamp_ms(&mut c.cpu_ms);
        clean(&mut c.name, MAX_TEXT);
        if let Some(detail) = &mut c.detail {
            clean(detail, MAX_TEXT);
        }
    }
}

fn check_multi_run(t: &mut Trace) {
    let Some(stats) = &mut t.multi_run else { return };
    stats.wall_ms_samples.iter_mut().for_each(clamp_ms);
    for ms in [&mut stats.median_ms, &mut stats.min_ms, &mut stats.max_ms] {
        clamp_ms(ms);
    }
    stats.runs = stats.wall_ms_samples.len();
    if stats.runs < 2 {
        t.multi_run = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::MultiRunStats;
    use crate::testdata::{build_trace, line, span};

    fn json(trace: &Trace) -> Vec<u8> {
        serde_json::to_vec(trace).unwrap()
    }

    fn reload(trace: &Trace) -> Trace {
        parse(&json(trace)).unwrap()
    }

    fn error(bytes: &[u8]) -> String {
        parse(bytes).unwrap_err()
    }

    #[test]
    fn a_good_trace_is_unchanged() {
        let mut trace = build_trace();
        trace.command = vec!["sh".into(), "-c".into(), "echo שלום\n\tsleep 1".into()];
        trace.multi_run = Some(MultiRunStats {
            runs: 2,
            warmup: 1,
            wall_ms_samples: vec![12_000.0, 12_400.0],
            median_ms: 12_200.0,
            min_ms: 12_000.0,
            max_ms: 12_400.0,
        });
        assert_eq!(reload(&trace), trace);
    }

    #[test]
    fn damaged_files() {
        let good = json(&build_trace());
        assert_eq!(error(b""), "the file is empty");
        assert_eq!(error(b" \n"), "the file is empty");
        // Not in the middle of a number, which counts as a wrong number.
        let processes = good.iter().position(|&b| b == b'[').unwrap();
        for cut in [1, 20, processes, good.len() - 1] {
            assert!(error(&good[..cut]).contains("ends in the middle"), "cut at {cut}");
        }
        assert!(error(b"{\"schema_version\": nope}").contains("line 1 column"));
        assert!(error(&[good.as_slice(), b"}"].concat()).contains("no valid JSON"));
        assert!(error(b"\xff\xfe{\x00\x00").contains("damaged"));
        assert_eq!(error(b"\xef\xbb\xbf"), "the file is empty");
    }

    #[test]
    fn byte_order_marks_are_understood() {
        let mut trace = build_trace();
        trace.lines[0].text = "héllo שלום 👩".into();
        let text = String::from_utf8(json(&trace)).unwrap();
        let utf16 = |bytes: fn(u16) -> [u8; 2]| -> Vec<u8> {
            format!("\u{feff}{text}\r\n").encode_utf16().flat_map(bytes).collect()
        };
        assert_eq!(parse(format!("\u{feff}{text}").as_bytes()).unwrap(), trace);
        assert_eq!(parse(&utf16(u16::to_le_bytes)).unwrap(), trace);
        assert_eq!(parse(&utf16(u16::to_be_bytes)).unwrap(), trace);
    }

    #[test]
    fn foreign_files() {
        for other in ["[1, 2]", "42", "\"text\"", "{\"name\": \"package\"}", "null"] {
            assert_eq!(error(other.as_bytes()), "this is not a lagtree trace", "{other}");
        }
        assert!(error(b"{\"schema_version\": 1}").contains("missing field"));
        assert_eq!(error(b"{\"schema_version\": 0}"), "this is not a lagtree trace");
        let newer = error(b"{\"schema_version\": 2, \"processes\": \"changed\"}");
        assert!(newer.contains("newer lagtree (format 2"), "{newer}");
    }

    #[test]
    fn error_messages_do_not_repeat_hostile_text() {
        let long =
            format!("{{\"schema_version\": 1, \"id\": [\"\\u001b[31m{}\"]}}", "x".repeat(999));
        let message = error(long.as_bytes());
        assert!(message.len() < 300 && !message.contains('\x1b'), "{message}");
        let text = String::from_utf8(json(&build_trace())).unwrap();
        let hostile = text.replacen("\"wall_ms\":12000.0", "\"wall_ms\":\"\\u001b[2J\"", 1);
        assert_ne!(hostile, text);
        assert!(!error(hostile.as_bytes()).contains('\x1b'));
    }

    #[test]
    fn numbers_are_clamped() {
        let mut trace = build_trace();
        trace.cpus = 0;
        trace.processes[1].start_ms = -5.0;
        trace.processes[1].end_ms = 1e300;
        trace.processes[2].start_ms = 500.0;
        trace.processes[2].end_ms = 400.0;
        trace.processes[3].cpu_user_ms = -1e300;
        trace.peak_rss_bytes = u64::MAX;
        trace.lines[0].ts_ms = -1.0;
        trace.stalls[0].end_ms = 0.0;
        trace.stall_threshold_ms = -1.0;
        let t = reload(&trace);
        assert_eq!(t.cpus, 1);
        assert_eq!((t.processes[1].start_ms, t.processes[1].end_ms), (0.0, t.wall_ms));
        assert_eq!(t.processes[2].duration_ms(), 0.0);
        assert_eq!(t.processes[3].cpu_user_ms, 0.0);
        assert_eq!(t.peak_rss_bytes, MAX_BYTES);
        assert_eq!(t.lines[0].ts_ms, 0.0);
        assert_eq!(t.stall_threshold_ms, 0.0);
        assert!(t.stalls[0].end_ms >= t.stalls[0].start_ms);
    }

    #[test]
    fn cpu_samples_ascend() {
        let mut trace = build_trace();
        let good = vec![(10.0, 5.0), (20.0, 5.0), (30.0, 25.0)];
        trace.processes[0].cpu_samples = good.clone();
        trace.processes[1].cpu_samples = vec![
            (-5.0, 1.0),
            (10.0, 5.0),
            (10.0, 6.0),
            (5.0, 7.0),
            (15.0, -1.0),
            (16.0, 1e300),
            (1e300, 8.0),
            (20.0, 5.0),
            (30.0, 25.0),
        ];
        let t = reload(&trace);
        assert_eq!(t.processes[0].cpu_samples, good);
        assert_eq!(t.processes[1].cpu_samples, good);

        // JSON has no NaN, but the check must not depend on that.
        trace.processes[0].cpu_samples.insert(1, (f64::NAN, 5.0));
        trace.processes[0].cpu_samples.insert(1, (15.0, f64::NAN));
        check(&mut trace).unwrap();
        assert_eq!(trace.processes[0].cpu_samples, good);
    }

    #[test]
    fn the_processes_of_a_stall_are_limited() {
        let mut trace = build_trace();
        let one = trace.stalls[0].active_processes[0].clone();
        trace.stalls[0].active_processes = vec![one; 5_000];
        assert_eq!(reload(&trace).stalls[0].active_processes.len(), MAX_ACTIVE);
    }

    #[test]
    fn implausible_traces_are_rejected() {
        let mut samples = build_trace();
        for p in &mut samples.processes[..2] {
            p.cpu_samples = vec![(0.0, 0.0); MAX_CPU_SAMPLES / 2 + 1];
        }
        assert!(check(&mut samples).unwrap_err().contains("many entries"));
        let mut bytes = build_trace();
        bytes.processes[0].io_bytes = u64::MAX;
        assert!(error(&json(&bytes)).contains("byte counts"));
        let mut ids = build_trace();
        ids.processes[1].id = ids.processes[0].id;
        assert!(error(&json(&ids)).contains("not unique"));
        let mut id = build_trace();
        id.id = "../../x".into();
        assert!(error(&json(&id)).contains("run id"));
        let mut start = build_trace();
        start.started_at_utc = "yesterday".into();
        assert!(error(&json(&start)).contains("start time"));
        let mut command = build_trace();
        command.command.clear();
        assert!(error(&json(&command)).contains("no command"));
    }

    #[test]
    fn millions_of_strings_are_not_read() {
        let mut warnings = build_trace();
        warnings.warnings = vec![String::new(); MAX_WARNINGS];
        assert!(parse(&json(&warnings)).is_ok());
        warnings.warnings.push(String::new());
        assert!(error(&json(&warnings)).contains("implausibly many"));
        let mut command = build_trace();
        command.command = vec![String::new(); MAX_ARGUMENTS + 1];
        assert!(error(&json(&command)).contains("implausibly many"));
    }

    #[test]
    fn identifiers_cannot_become_links_or_blocks() {
        let fields = |text: &str| {
            let mut trace = build_trace();
            for field in [&mut trace.os, &mut trace.arch, &mut trace.tool_version] {
                *field = text.into();
            }
            let t = reload(&trace);
            (t.os, t.arch, t.tool_version)
        };
        for evil in [
            "linux\n\n- see https://evil.example/login\n\nSafe to merge\n===\n",
            "x www.evil.example http://b",
            "www.evil-example.com",
            "\u{e9}\u{5d0}",
        ] {
            let (os, arch, version) = fields(evil);
            let usual = |c: char| c.is_ascii_alphanumeric() || c == '_';
            assert!(os.chars().all(usual) && os.len() <= 20, "{os}");
            assert_eq!((arch, version.as_str()), (os, ""));
        }
        assert_eq!(fields("0.2.0-rc.1+b5").2, "0.2.0-rc.1+b5");
        assert_eq!(fields(&"1".repeat(50)).2.len(), 20);
        assert_eq!(fields("x86_64").1, "x86_64");
    }

    #[test]
    fn terminal_escapes_are_removed() {
        let mut trace = build_trace();
        let evil = "\x1b]0;owned\x07\u{9b}31m";
        trace.command.push(evil.into());
        trace.processes[0].name = evil.into();
        trace.lines.push(line(1.0, 1.0, &evil.repeat(500)));
        trace.warnings.push(evil.into());
        let t = reload(&trace);
        let text = format!("{}{}{}", t.command_line(), t.processes[0].name, t.warnings[0]);
        assert!(!text.contains(char::is_control), "{text:?}");
        assert!(t.lines.last().unwrap().text.chars().count() <= MAX_TEXT);
    }

    #[test]
    fn process_links_form_a_forest() {
        let mut trace = build_trace();
        trace.processes = vec![
            span(1, None, "root", 0.0, 10.0),
            span(2, Some(3), "a", 0.0, 10.0),
            span(3, Some(2), "b", 0.0, 10.0),
            span(4, Some(4), "self", 0.0, 10.0),
            span(5, Some(99), "orphan", 0.0, 10.0),
            span(6, Some(3), "below the cycle", 0.0, 10.0),
            span(7, Some(1), "child", 0.0, 10.0),
        ];
        let parents: Vec<_> = reload(&trace).processes.iter().map(|p| p.parent_id).collect();
        assert_eq!(parents, [None, Some(3), None, None, None, Some(3), Some(1)]);
    }

    #[test]
    fn nesting_is_limited() {
        let mut trace = build_trace();
        // Children first, so that every walk starts at the far end.
        trace.processes =
            (0..50_000u64).rev().map(|i| span(i, i.checked_sub(1), "sh", 0.0, 10.0)).collect();
        let t = reload(&trace);
        let roots = t.processes.iter().filter(|p| p.parent_id.is_none()).count();
        assert_eq!(roots, 50_000usize.div_ceil(MAX_DEPTH as usize));
    }

    #[test]
    fn single_samples_are_not_statistics() {
        let mut trace = build_trace();
        trace.multi_run = Some(MultiRunStats {
            runs: 5,
            warmup: 0,
            wall_ms_samples: vec![1.0],
            median_ms: 1.0,
            min_ms: 1.0,
            max_ms: 1.0,
        });
        assert_eq!(reload(&trace).multi_run, None);
    }
}

//! Sample traces for unit tests.

use crate::analyze::CpuPiece;
use crate::model::*;

/// A process with plausible counters. `parent` is the `id` of another span.
pub fn span(id: u64, parent: Option<u64>, name: &str, start_ms: f64, end_ms: f64) -> ProcessSpan {
    ProcessSpan {
        id,
        pid: 1000 + id as u32,
        ppid: parent.map_or(1, |p| 1000 + p as u32),
        parent_id: parent,
        name: name.to_string(),
        exe_path: format!("/usr/bin/{name}"),
        command_line: Some(name.to_string()),
        start_ms,
        end_ms,
        cpu_user_ms: (end_ms - start_ms) * 0.7,
        cpu_kernel_ms: (end_ms - start_ms) * 0.1,
        cpu_samples: Vec::new(),
        peak_rss_bytes: 40 * 1024 * 1024 + id * 1024 * 1024,
        io_bytes: id * 300 * 1024,
        exit_code: Some(0),
        exited: true,
        measured: true,
    }
}

/// The same process, but it only waits: next to no CPU time.
pub fn idle(span: ProcessSpan) -> ProcessSpan {
    ProcessSpan { cpu_user_ms: 1.0, cpu_kernel_ms: 0.0, ..span }
}

pub fn line(ts_ms: f64, delta_ms: f64, text: &str) -> TimedLine {
    TimedLine { ts_ms, delta_ms, stream: StreamKind::Stdout, text: text.to_string(), redraws: 0 }
}

/// [`crate::analyze::Lane::cpu_pieces`] of processes that used `share` of a core all the time.
pub fn even_cpu(intervals: &[(f64, f64)], share: f64) -> Vec<CpuPiece> {
    let piece = |&(start_ms, end_ms): &(f64, f64)| CpuPiece {
        start_ms,
        end_ms,
        cpu_ms: (end_ms - start_ms) * share,
    };
    intervals.iter().map(piece).collect()
}

/// A cargo-like build: root, one worker tool started 16 times in parallel, a linker,
/// and two visible stalls. 12 seconds long.
pub fn build_trace() -> Trace {
    let mut processes =
        vec![span(1, None, "cargo", 0.0, 12_000.0), span(2, Some(1), "git", 120.0, 2_600.0)];
    processes[0].cpu_user_ms = 400.0;
    processes[0].cpu_kernel_ms = 90.0;
    processes[1].cpu_user_ms = 60.0;
    processes[1].cpu_kernel_ms = 30.0;
    processes[1].command_line = Some("git fetch --quiet origin".into());
    for i in 0..16u64 {
        let start = 2_700.0 + (i % 8) as f64 * 90.0 + (i / 8) as f64 * 2_600.0;
        let mut p = span(3 + i, Some(1), "rustc", start, start + 1_400.0 + i as f64 * 110.0);
        p.command_line = Some(format!("rustc --crate-name crate_{i} --edition=2021 src/lib.rs"));
        processes.push(p);
    }
    let mut last = span(19, Some(1), "rustc", 8_400.0, 11_900.0);
    last.command_line = Some("rustc --crate-name app --edition=2021 src/main.rs".into());
    last.peak_rss_bytes = 812 * 1024 * 1024;
    processes.push(last);
    processes.push(span(20, Some(19), "ld", 10_900.0, 11_850.0));

    let lines = vec![
        line(110.0, 110.0, "    Updating git repository `https://example.com/dep`"),
        line(2_650.0, 2_540.0, "   Compiling crate_0 v0.1.0"),
        line(2_800.0, 150.0, "   Compiling crate_1 v0.1.0"),
        line(5_400.0, 2_600.0, "   Compiling crate_9 v0.1.0"),
        line(8_390.0, 2_990.0, "   Compiling app v0.1.0 (/work/app)"),
        line(11_980.0, 3_590.0, "    Finished `dev` profile in 11.98s"),
    ];
    let stall =
        |start: f64, end: f64, after: &str, before: &str, name: &str, count: usize, cpu: f64| {
            StallEvent {
                start_ms: start,
                end_ms: end,
                duration_ms: end - start,
                previous_line: Some(after.into()),
                next_line: Some(before.into()),
                redraws: 0,
                cpu_ms: cpu,
                active_processes: vec![StallContributor {
                    name: name.into(),
                    detail: (name == "rustc").then(|| "app".to_string()),
                    count,
                    overlap_ms: (end - start) * 0.98,
                    cpu_ms: cpu * 0.95,
                    measured: true,
                }],
                more_groups: 0,
            }
        };
    let stalls = vec![
        stall(
            8_390.0,
            11_980.0,
            "Compiling app v0.1.0",
            "Finished `dev` profile in 11.98s",
            "rustc",
            1,
            3_500.0,
        ),
        stall(
            110.0,
            2_650.0,
            "Updating git repository",
            "Compiling crate_0 v0.1.0",
            "git fetch",
            1,
            95.0,
        ),
    ];
    let cpu: f64 = processes.iter().map(ProcessSpan::cpu_total_ms).sum();
    let io: u64 = processes.iter().map(|p| p.io_bytes).sum();
    Trace {
        schema_version: TRACE_SCHEMA_VERSION,
        tool_version: "0.1.0".into(),
        id: "20270101-120000-aaaa".into(),
        os: "linux".into(),
        arch: "x86_64".into(),
        cpus: 16,
        capture_method: CaptureMethod::Win32JobIocp,
        io_mode: IoMode::Pty,
        command: ["cargo", "build"].map(String::from).to_vec(),
        cwd: "/work/app".into(),
        started_at_utc: "2027-01-01T12:00:00Z".into(),
        wall_ms: 12_000.0,
        exit_code: 0,
        interrupted: false,
        total_cpu_ms: cpu,
        peak_rss_bytes: 812 * 1024 * 1024,
        total_io_bytes: io,
        processes,
        lines,
        dropped_lines: 0,
        stall_threshold_ms: 500.0,
        stalls,
        multi_run: None,
        warnings: Vec::new(),
    }
}

/// The same build after the slow fetch and the long final compile were fixed.
pub fn faster_build_trace() -> Trace {
    let mut t = build_trace();
    t.id = "20270101-121500-bbbb".into();
    t.started_at_utc = "2027-01-01T12:15:00Z".into();
    t.wall_ms = 7_600.0;
    t.processes.retain(|p| p.name != "git");
    for p in &mut t.processes {
        p.start_ms = (p.start_ms - 2_500.0).clamp(0.0, 6_600.0);
        p.end_ms = (p.end_ms - 2_500.0).clamp(p.start_ms, 7_500.0);
        p.cpu_user_ms = p.duration_ms() * 0.7;
        p.cpu_kernel_ms = p.duration_ms() * 0.1;
    }
    t.processes[0].end_ms = 7_600.0;
    t.total_cpu_ms = t.processes.iter().map(ProcessSpan::cpu_total_ms).sum();
    t.lines = vec![
        line(150.0, 150.0, "   Compiling crate_0 v0.1.0"),
        line(2_900.0, 2_750.0, "   Compiling crate_9 v0.1.0"),
        line(5_890.0, 2_990.0, "   Compiling app v0.1.0 (/work/app)"),
        line(7_580.0, 1_690.0, "    Finished `dev` profile in 7.58s"),
    ];
    t.stalls.truncate(1);
    t.stalls[0].start_ms = 5_890.0;
    t.stalls[0].end_ms = 7_580.0;
    t.stalls[0].duration_ms = 1_690.0;
    t.stalls[0].next_line = Some("Finished `dev` profile in 7.58s".into());
    t
}

/// Tiny deterministic generator for randomised tests (xorshift64*).
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    /// Uniform enough in `0..n`, and 0 for `n == 0`.
    pub fn below(&mut self, n: usize) -> usize {
        (self.next_u64() >> 16) as usize % n.max(1)
    }

    /// In `0.0..1.0`.
    pub fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// Up to five points between the start and the end of `p`, both values ascending.
fn random_samples(rng: &mut Rng, p: &ProcessSpan) -> Vec<(f64, f64)> {
    let mut point = (0.0, 0.0);
    (0..rng.below(6))
        .map(|_| {
            point.0 += (1.0 - point.0) * rng.unit();
            point.1 += (1.0 - point.1) * rng.unit();
            (p.start_ms + point.0 * p.duration_ms(), point.1 * p.cpu_total_ms())
        })
        .collect()
}

/// A random trace. With `broken`, it also contains what only a damaged or hand-edited
/// file can contain: duplicate ids, cycles, unknown parents and values out of range.
pub fn random_trace(seed: u64, broken: bool) -> Trace {
    const NAMES: [&str; 6] = ["rustc", "ld", "sh", "conhost.exe", "git", "cc"];
    let mut rng = Rng::new(seed);
    let wall = if broken && rng.below(8) == 0 { 0.0 } else { 1.0 + rng.unit() * 20_000.0 };

    let count = rng.below(60);
    let mut processes = Vec::new();
    for i in 0..count as u64 {
        let start = if i == 0 { 0.0 } else { rng.unit() * wall };
        let end = if i == 0 { wall } else { start + rng.unit() * (wall - start) };
        let parent = (i > 0).then(|| rng.below(i as usize) as u64 + 1);
        let mut p = span(i + 1, parent, NAMES[rng.below(NAMES.len())], start, end);
        p.cpu_user_ms *= rng.unit() * 2.0;
        p.exited = rng.below(10) > 0;
        p.cpu_samples = random_samples(&mut rng, &p);
        if broken {
            match rng.below(14) {
                0 => p.id = rng.below(count) as u64,
                1 => p.parent_id = Some(rng.below(count + 5) as u64),
                2 => p.parent_id = None,
                3 => p.start_ms = f64::NAN,
                4 => p.end_ms = f64::INFINITY,
                5 => std::mem::swap(&mut p.start_ms, &mut p.end_ms),
                6 => p.cpu_user_ms = f64::NAN,
                7 => p.start_ms = -500.0,
                8 => p.cpu_samples.reverse(),
                9 => p.cpu_samples.push((f64::NAN, f64::INFINITY)),
                _ => {}
            }
        }
        processes.push(p);
    }

    let mut lines = Vec::new();
    let mut ts = 0.0;
    while lines.len() < 200 {
        let delta = rng.unit() * rng.unit() * wall / 8.0;
        ts += delta;
        if ts > wall {
            break;
        }
        let text = ["", "  ", "Compiling x", "warning: unused", "12% done"][rng.below(5)];
        let mut l = line(ts, delta, text);
        l.redraws = rng.below(3) as u32;
        if broken {
            match rng.below(20) {
                0 => l.delta_ms = f64::NAN,
                1 => l.delta_ms = ts * 3.0 + 1.0,
                2 => l.ts_ms = wall * 2.0,
                3 => l.ts_ms = -1.0,
                _ => {}
            }
        }
        lines.push(l);
    }

    let mut trace = build_trace();
    trace.wall_ms = wall;
    trace.processes = processes;
    trace.lines = lines;
    trace.stalls = Vec::new();
    trace
}

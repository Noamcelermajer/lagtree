//! Sample traces for unit tests.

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
        peak_rss_bytes: 40 * 1024 * 1024 + id * 1024 * 1024,
        io_bytes: id * 300 * 1024,
        exit_code: Some(0),
        exited: true,
    }
}

pub fn line(ts_ms: f64, delta_ms: f64, text: &str) -> TimedLine {
    TimedLine { ts_ms, delta_ms, stream: StreamKind::Stdout, text: text.to_string(), redraws: 0 }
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
                after_line: after.into(),
                before_line: before.into(),
                redraws: 0,
                cpu_ms: cpu,
                active_processes: vec![StallContributor {
                    name: name.into(),
                    detail: (name == "rustc").then(|| "app".to_string()),
                    count,
                    overlap_ms: (end - start) * 0.98,
                    cpu_ms: cpu * 0.95,
                }],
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
        p.start_ms = (p.start_ms - 2_500.0).max(0.0);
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
    t.stalls[0].before_line = "Finished `dev` profile in 7.58s".into();
    t
}

// The prototype front end below is replaced by `cli` and `app`.
#![allow(dead_code)]

mod analyze;
mod diff;
mod label;
mod model;
mod platform;
mod render;
mod storage;
mod stream;
#[cfg(test)]
mod testdata;

use model::{IoMode, RunOptions};

fn main() {
    let (flags, rest): (Vec<String>, Vec<String>) = {
        let mut args: Vec<String> = std::env::args().skip(1).collect();
        let at = args.iter().position(|a| a == "--").unwrap_or(0);
        let rest = args.split_off(at);
        (args, rest.into_iter().skip(1).collect())
    };
    let has = |f: &str| flags.iter().any(|a| a == f);
    let (term_cols, term_rows) = platform::terminal_size();
    let opts = RunOptions {
        command: rest,
        mode: if has("--pipe") { IoMode::Pipe } else { IoMode::Pty },
        gutter: !has("--no-gutter"),
        color: platform::is_tty_stdout(),
        ascii: false,
        summary_only: has("--summary-only"),
        amber_ms: 500.0,
        red_ms: 2000.0,
        term_cols,
        term_rows,
        max_recorded_lines: 50_000,
        output_to_stderr: false,
        null_stdin: false,
    };
    match platform::run_command(&opts) {
        Ok(o) => {
            eprintln!(
                "{} wall={:.1}ms exit={} procs={} lines={} warnings={:?}",
                o.capture_method.label(),
                o.wall_ms,
                o.exit_code,
                o.processes.len(),
                o.lines.len(),
                o.warnings
            );
            for p in &o.processes {
                eprintln!("{:>8.0} {:>8.0} {:?}", p.start_ms, p.end_ms, p.command_line);
            }
            std::process::exit(o.exit_code)
        }
        Err(e) => {
            eprintln!("lagtree: {e}");
            std::process::exit(125)
        }
    }
}

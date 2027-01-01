//! Small synthetic workloads for the integration tests.
//!
//! Run one by hand with `cargo run --example workload -- stall 600`.

use std::io::{self, Write};
use std::process::{Child, Command, ExitCode};
use std::time::{Duration, Instant};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let text: Vec<&str> = args.iter().map(String::as_str).collect();
    match text.as_slice() {
        ["lines", n] => {
            for i in 0..number(n) {
                println!("line {i:05}");
            }
        }
        // A silent wait caused by a child process.
        ["stall", ms] => {
            println!("before the wait");
            wait(vec![child(&["sleep", ms])]);
            println!("after the wait");
        }
        ["sleep", ms] => std::thread::sleep(Duration::from_millis(number(ms))),
        ["burn", ms] => {
            let end = Instant::now() + Duration::from_millis(number(ms));
            let mut x = 1u64;
            while Instant::now() < end {
                x = std::hint::black_box(x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1));
            }
        }
        // Many children at once.
        ["burst", n, ms] => {
            wait((0..number(n)).map(|_| child(&["sleep", ms])).collect());
            println!("burst done");
        }
        // Processes nested `depth` levels deep.
        ["chain", depth, ms] => match number(depth) {
            0 => std::thread::sleep(Duration::from_millis(number(ms))),
            d => wait(vec![child(&["chain", &(d - 1).to_string(), ms])]),
        },
        ["progress"] => {
            let mut out = io::stdout();
            for p in (0..=100).step_by(20) {
                let _ = write!(out, "\rdownloading {p}%");
                let _ = out.flush();
                std::thread::sleep(Duration::from_millis(20));
            }
            println!("\n\x1b[32mgreen\x1b[0m line");
        }
        ["alt-screen"] => {
            println!("before tui");
            print!("\x1b[?1049h\x1b[2J\x1b[Hfull screen content");
            let _ = io::stdout().flush();
            std::thread::sleep(Duration::from_millis(100));
            print!("\x1b[?1049l");
            println!("after tui");
        }
        ["both-streams"] => {
            println!("to stdout");
            eprintln!("to stderr");
        }
        ["no-newline"] => print!("no newline at the end"),
        // Leaves a process behind that outlives this one and keeps its output open.
        ["leave-behind", ms] => {
            drop(child(&["sleep", ms]));
            println!("parent done");
        }
        ["args", rest @ ..] => {
            for a in rest {
                println!("arg={a}");
            }
        }
        ["cat"] => {
            let _ = io::copy(&mut io::stdin(), &mut io::stdout());
        }
        ["exit", code] => std::process::exit(code.parse().unwrap_or(1)),
        _ => {
            eprintln!("unknown workload: {args:?}");
            return ExitCode::from(2);
        }
    }
    ExitCode::SUCCESS
}

fn number(s: &str) -> u64 {
    s.parse().unwrap_or_else(|_| panic!("not a number: {s}"))
}

fn child(args: &[&str]) -> Child {
    let exe = std::env::current_exe().expect("own path");
    Command::new(exe).args(args).spawn().expect("start child")
}

fn wait(children: Vec<Child>) {
    for mut c in children {
        let _ = c.wait();
    }
}

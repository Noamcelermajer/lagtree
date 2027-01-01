mod analyze;
mod app;
mod cli;
mod diff;
mod export;
mod label;
mod list;
mod model;
mod platform;
mod render;
mod run;
mod storage;
mod stream;
mod term;
#[cfg(test)]
mod testdata;
mod time;

fn main() {
    std::process::exit(app::main(std::env::args_os().collect()));
}

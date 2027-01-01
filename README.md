<h1 align="center">lagtree</h1>

<p align="center"><b>Put <code>lagtree --</code> in front of any slow command to see which line, which subprocess and which silent wait took the time.</b></p>

<p align="center">
  <a href="https://github.com/Noamcelermajer/lagtree/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/Noamcelermajer/lagtree/actions/workflows/ci.yml/badge.svg"></a>
  <a href="https://github.com/Noamcelermajer/lagtree/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/Noamcelermajer/lagtree"></a>
  <img alt="Platforms: Windows, Linux, macOS" src="https://img.shields.io/badge/platforms-Windows%20%7C%20Linux%20%7C%20macOS-blue">
  <a href="LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-green"></a>
</p>

<p align="center"><img src="assets/demo.svg" alt="lagtree running npm run ci: each output line gets its delay, then a summary shows the process waterfall and the longest silent waits" width="900"></p>

<p align="center"><sub>A real recording, played back faster. The times shown are the measured ones.</sub></p>

`npm run ci` takes 24 seconds. Which part? The log does not say, and a profiler only looks inside one
program. lagtree wraps the whole command and watches everything it starts, with nothing to configure and
no administrator rights.

## Install

**Windows** (PowerShell)

```powershell
irm https://raw.githubusercontent.com/Noamcelermajer/lagtree/main/install.ps1 | iex
```

**Linux and macOS**

```sh
curl -fsSL https://raw.githubusercontent.com/Noamcelermajer/lagtree/main/install.sh | sh
```

Both scripts download the archive for your system from the
[latest release](https://github.com/Noamcelermajer/lagtree/releases/latest), check its SHA-256 sum and
install one binary for your user only. You can also download an archive yourself, or build from source with
Rust 1.85 or newer:

```sh
cargo install --git https://github.com/Noamcelermajer/lagtree
```

Then try it on something slow:

```sh
lagtree -- cargo build
lagtree -- npm run ci
lagtree -- git clone --depth 1 https://github.com/rust-lang/log
```

## What you get

### 1. The delay before every line, while it runs

Each line gets the time since the line before it: dim when it was quick, amber from half a second, red from
two seconds. Colors, progress bars and prompts keep working, and full-screen programs such as `vim` are left
alone.

### 2. A waterfall of every process the command started

<img src="assets/waterfall.svg" alt="Waterfall chart of the processes started by npm run ci" width="900">

Bars are darker where a process used more CPU, so waiting looks different from working. Groups of similar
workers become one row (`rustc ×32`). Each row shows wall time, CPU time, peak memory and I/O.

### 3. The silent waits, with the processes that ran during them

When a command prints nothing for a while, lagtree names the gap, the lines around it, and which processes
were busy or idle in that time.

### 4. A before and after comparison

```sh
lagtree -- npm run ci     # before
# ...make your change...
lagtree -- npm run ci     # after
lagtree diff
```

<img src="assets/diff.svg" alt="Comparison of two runs of npm run ci, before and after running the steps in parallel" width="900">

One run each way can mislead you. Use `--runs 5` to record the median of several runs; `diff` then says
whether the change is larger than the spread between runs.

## Everyday use

| Command | What it does |
| --- | --- |
| `lagtree -- <command>` | Run a command and show the report |
| `lagtree last` | Show the last report again |
| `lagtree list` | List the saved runs (the newest 50 are kept) |
| `lagtree diff` | Compare the last two runs of the same command |
| `lagtree diff before.json after.json` | Compare two trace files |
| `lagtree replay trace.json` | Show the report for a trace file, for example from CI |
| `lagtree last --svg report.svg` | Save the report as an image |
| `lagtree last --md` | Print the report as Markdown for a pull request |
| `lagtree --runs 5 --warmup 1 -- <command>` | Measure several runs and keep the median one |
| `lagtree --summary-only -- <command>` | Hide the delays and show only the report |

Run `lagtree --help` for all options. The exit code is the command's own, so lagtree can stay in scripts.

### In GitHub Actions

```yaml
- run: lagtree --md "$GITHUB_STEP_SUMMARY" -o trace.json -- npm run ci
- uses: actions/upload-artifact@v4
  if: always()
  with: { name: lagtree-trace, path: trace.json }
```

Download the trace and open it with `lagtree replay trace.json`.

## How it measures, and what it can miss

The report names the method it used, because they are not equally precise.

| | Windows | Linux | macOS |
| --- | --- | --- | --- |
| Method | Job object with completion port | `/proc`, read every 5 ms | `libproc`, read every 5 ms |
| Finds very short processes | Every one | Can miss those shorter than about 5 ms | Can miss those shorter than about 5 ms |
| Start and end times | Exact | Start exact to 10 ms, end to about 5 ms | Start exact, end to about 5 ms |
| CPU time and peak memory | Exact, at exit | Last reading before exit | Last reading before exit |
| I/O | All reads and writes, files, pipes and network | Same, per process | Disk only |

- On Linux and macOS the totals for the whole command come from the operating system, so CPU time is
  complete even if a short process was missed.
- lagtree shows *that* a process was busy or idle, not *why*. Use a sampling profiler for that next step.
- A "stall" means no output. The command may have been working hard; the CPU figure tells you which.
- Work done by a daemon that was already running (Docker, Gradle, a language server) belongs to that daemon
  and does not show up.

## Compared with other tools

| | lagtree | `time` | [hyperfine](https://github.com/sharkdp/hyperfine) | [ets](https://github.com/zmwangx/ets) | [gnomon](https://github.com/paypal/gnomon) | `cargo build --timings` |
| --- | --- | --- | --- | --- | --- | --- |
| Delay for each output line | ✅ | – | – | ✅ | ✅ | – |
| Time for each subprocess | ✅ | – | – | – | – | Cargo's own units |
| Explains silent gaps | ✅ | – | – | – | – | – |
| Compares two runs | ✅ | – | ✅ | – | – | – |
| Statistics over many runs | Median and range | – | ✅ Best choice | – | – | – |
| Works with any command | ✅ | ✅ | ✅ | ✅ | ✅ | Cargo only |
| Windows | ✅ | Shell dependent | ✅ | – | ✅ | ✅ |

If you need to know whether command A is 3% faster than command B, use hyperfine. If you build only Rust
code, `cargo build --timings` knows more about crates than lagtree can. lagtree is for the question before
those: where does the time go at all?

## Your data

lagtree sends nothing anywhere. Traces are saved in your user cache folder and contain the command line, the
subprocess command lines, the folder and the output text, so **look at a trace before you share it**. Set
`LAGTREE_CACHE_DIR` to keep them elsewhere.

## Contributing

Bug reports with a trace file are especially useful. See [CONTRIBUTING.md](CONTRIBUTING.md) for how to build
and test, and [SECURITY.md](SECURITY.md) for reporting vulnerabilities. Changes are listed in the
[changelog](CHANGELOG.md).

[MIT](LICENSE) © Noamcelermajer

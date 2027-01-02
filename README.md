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

`npm run ci` takes 23 seconds. Which part? The log does not say, and a profiler only looks inside one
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

**Homebrew** (macOS, and Linux on x86_64)

```sh
brew install Noamcelermajer/tap/lagtree
```

**Cargo** (Windows, Linux and macOS, builds from source with Rust 1.85 or newer)

```sh
cargo install --locked lagtree
```

Both scripts download the archive for your system from the
[latest release](https://github.com/Noamcelermajer/lagtree/releases/latest), check its SHA-256 sum and
install one binary for your user only. You can also download an archive yourself, or build the newest
code from `main`:

```sh
cargo install --locked --git https://github.com/Noamcelermajer/lagtree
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
two seconds. Colors, progress bars and prompts keep working, and full-screen programs such as `vim` get
no delays in front of their rows.

### 2. A waterfall of every process the command started

<img src="assets/waterfall.svg" alt="Waterfall chart of the processes started by npm run ci" width="900">

Bars show when a process ran and when it worked: in the image, gray is running and blue is using the CPU; in the
terminal, `█` is busy and `░` is waiting. So the `npm` and `cmd` wrappers above do not look like the culprit.
Groups of similar workers become one row (`rustc ×32`).

In the terminal, each row shows the wall time and, if there is room, CPU time (from 80 columns), peak memory
(from 96) and I/O (from 120). `--json` always has all of them. The image shows the wall time only.

### 3. The silent waits, with the processes that ran during them

When a command prints nothing for a while, lagtree names the gap, the lines around it, the processes that ran
in that time, and how much CPU time they used in it. That tells hard work from waiting for something else.

### 4. A before and after comparison

```sh
lagtree -- npm run ci     # before
# ...make your change...
lagtree -- npm run ci     # after
lagtree diff
```

<img src="assets/diff.svg" alt="Comparison of two runs of npm run ci, before and after running the steps in parallel" width="900">

One run each way can mislead you. Use `--runs 5` to record the median of several runs; `diff` then says
whether the change is larger than the spread between runs. Nobody can answer a prompt then, so repeated runs use
pipes instead of a terminal. Many programs hold their output back in a pipe; add `--pty` if the delays between
lines matter to you.

## Everyday use

| Command | What it does |
| --- | --- |
| `lagtree -- <command>` | Run a command and show the report |
| `lagtree last` | Show the last report again |
| `lagtree list` | List the newest 20 saved runs; `--limit 0` lists all. lagtree keeps 50 |
| `lagtree diff` | Compare the last two runs of the same command |
| `lagtree -o before.json -- <command>` | Also write a trace file, to keep or to share |
| `lagtree last -o before.json` | Write the trace file of the last run afterwards |
| `lagtree diff before.json after.json` | Compare two trace files |
| `lagtree replay trace.json` | Show the report for a trace file, for example from CI |
| `lagtree last --svg report.svg` | Save the report as an image |
| `lagtree last --md` | Print the report as Markdown for a pull request |
| `lagtree --runs 5 --warmup 1 -- <command>` | Measure several runs and keep the median one |
| `lagtree --no-gutter -- <command>` | Show the output without the delays, then the report |
| `lagtree --summary-only -- <command>` | Hide the output of the command and show only the report |

Run `lagtree --help` for all options. The exit code is the command's own, so lagtree can stay in scripts.

In Windows PowerShell 5.1, write Markdown and images with a file name (`--md report.md`) and not with `>`,
which damages the characters of the chart. `--json` is not affected.

### For coding agents and scripts

Without a measurement, a coding agent that should make a build faster has to guess from the configuration which
step is slow. These commands show it, and then whether the change helped:

```sh
lagtree --summary-only --md -- npm run build
# ...change something...
lagtree --summary-only --md -- npm run build
lagtree diff --md
```

- **stdout** gets one Markdown report of about a page: the processes, the longest waits and what ran during them.
- **stderr** gets messages from lagtree, such as a command that was not found. Without `--summary-only` it also
  gets the output of the command. The usual report is only added if stderr is a terminal.
- `--summary-only` hides error messages of the command, too. They are in the trace: `lagtree last --json`.
- `--json` prints everything that was recorded: all processes and all lines of output (up to 50,000, each cut
  after 200 characters). That can be many megabytes, so `--md` is the better choice for reading.
- `lagtree list --json` and `lagtree diff --json` work as well. All JSON has a `schema_version`, and the format
  can still change before 1.0. In the list, `wall_ms` is the median if a run was repeated with `--runs`.

### In GitHub Actions

For Linux and macOS runners:

```yaml
- run: |
    curl -fsSL https://raw.githubusercontent.com/Noamcelermajer/lagtree/main/install.sh | sh
    echo "$HOME/.local/bin" >> "$GITHUB_PATH"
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
| Finds very short processes | Yes, the system announces each one | Can miss those shorter than about 5 ms | Can miss those shorter than about 5 ms |
| Start and end times | Exact | Start exact to 10 ms, end to about 5 ms | Start exact, end to about 5 ms |
| CPU time and peak memory | Read at exit: peak memory exact, CPU time in steps of about 16 ms | Last reading before exit | Last reading before exit; unknown for processes of other users, such as `sudo` |
| I/O | Bytes passed through read and write calls: files and pipes, but hardly any network traffic | Same | Disk only |

- On Linux and macOS the totals for the whole command come from the operating system, so CPU time is
  complete even if a short process was missed.
- lagtree shows *that* a process was busy or idle, not *why*. Use a sampling profiler for that next step.
- A "stall" means no output. The command may have been working hard; the CPU figure tells you which. It comes
  from samples taken about every 50 ms, as does the shading of the bars, so it is rough for very short waits.
- On macOS without a pseudo terminal (in CI, in a pipe, or with `--pipe`), a background process is missed if
  its parent exits within about 5 ms of starting it, however long it runs itself.
- lagtree does not wait for background processes that are still running when the command has exited. What they
  print after that is not shown, and they can fail when they write more.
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

# Changelog

All notable changes to lagtree are listed here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.1.0] - 2027-01-01

First release. `lagtree -- <command>` runs a command, shows where its time goes and exits with the status of the command.

### Added

- Timing gutter: every line of output is shown with the time that passed since the line before it, coloured by how long that was. The command runs in a pseudo terminal if lagtree itself runs in a terminal, otherwise with plain pipes. `--pty` and `--pipe` override that.
- Waterfall: after the command has finished, a chart of all subprocesses with wall time, CPU time, peak memory (RSS) and I/O. Similar processes that run side by side are folded into one row.
- Stalls: the longest waits between two lines of output, and the subprocesses that were running during each of them.
- Saved runs: `lagtree last`, `lagtree list` and `lagtree replay` show earlier runs again. `--output` writes a run to a trace file.
- Comparison of two runs with `lagtree diff`, with a note on how far the difference can be trusted.
- Repeated runs with `--runs` and `--warmup`, reported with median, minimum and maximum.
- Reports and comparisons as Markdown (`--md`), as an SVG image (`--svg`) and as JSON (`--json`).
- Prebuilt binaries for Windows (x86_64), Linux (x86_64, glibc) and macOS (x86_64 and arm64), with install scripts for all three.

### Known limitations

- On Linux and macOS the process tree is sampled every 5 ms. Processes that live for a shorter time can be missing from the report. On Windows the system announces each new process, so short ones are captured too.
- Work that is handed to a program outside the process tree, such as a build server or container daemon that was already running, does not show up.
- The CPU time within a stall is an estimate: only the total per process is known, and it is spread evenly over the lifetime of the process.
- A process that was running during a stall is not necessarily its cause. lagtree reports what overlapped, not why it was slow.
- I/O means bytes passed through read and write calls on Windows and Linux, but disk traffic on macOS. The numbers are not comparable between these systems.

[0.1.0]: https://github.com/Noamcelermajer/lagtree/releases/tag/v0.1.0

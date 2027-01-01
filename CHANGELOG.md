# Changelog

All notable changes to lagtree are listed here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.1.0] - 2027-01-01

First release. `lagtree -- <command>` runs a command, shows where its time goes and exits with the status of the command.

### Added

- Timing gutter: every line of output is shown with the time that passed since the line before it, coloured by how long that was. The command runs in a pseudo terminal if lagtree itself runs in a terminal, otherwise and for repeated runs with plain pipes. `--pty` and `--pipe` override that.
- Waterfall: after the command has finished, a chart of all subprocesses with wall time, CPU time, peak memory (RSS) and I/O. The bars show when a process ran and when it used the CPU. Similar processes that run side by side are folded into one row.
- Stalls: the longest waits between two lines of output, the subprocesses that were running during each of them, and the CPU time they used in it.
- Saved runs: `lagtree last`, `lagtree list` and `lagtree replay` show earlier runs again. `--output` writes a run to a trace file, while it is measured or later.
- Comparison of two runs with `lagtree diff`, with a note on how far the difference can be trusted.
- Repeated runs with `--runs` and `--warmup`, reported with median, minimum and maximum.
- Reports and comparisons as Markdown (`--md`), as an SVG image (`--svg`) and as JSON (`--json`). If such a report goes to stdout, the usual one is only shown if stderr is a terminal, so that scripts and coding agents read one report and not two.
- Prebuilt binaries for Windows (x86_64), Linux (x86_64, glibc) and macOS (x86_64 and arm64), with install scripts for all three.

### Known limitations

- On Linux and macOS the process tree is sampled every 5 ms. Processes that live for a shorter time can be missing from the report. On Windows the system announces each new process, so short ones are captured too.
- On macOS without a pseudo terminal, a background process is missed if its parent exits within about 5 ms of starting it, however long it runs itself.
- Output that background processes print after the command has exited is not shown, and they can fail when they write more.
- lagtree redraws the output of a pseudo terminal itself to add the gutter. Hyperlinks and strikethrough are dropped, on Windows window titles too except those of full-screen programs, and on Linux and macOS line drawing characters and the no-wrap mode are not supported. `--pipe` passes the output through unchanged; the order between stdout and stderr is kept if both go to the same place.
- In a pseudo terminal on Windows, lines hidden under a PowerShell progress pane get the time at which they become visible. A long line among them can be recorded as two if it wraps between blanks, a pane without a background colour can join the lines before and after it, and resizing the window while a pane is open can garble the recorded lines. If a program prints exactly one full row at once and then pauses, the row counts as a line of its own.
- Upper rows of a list that is redrawn in place keep the time of their first frame. If exactly as many lines are printed at once where such a list was, they look like its next frame, and the last of them gets the wait.
- If the window is resized while a full-screen program such as an editor is open, the first line printed after it can be recorded as part of a long line above it, or after an empty line.
- On macOS, CPU time, memory and I/O of processes of other users, such as `sudo` and what it starts, are unknown. The report marks them.
- On Windows, everything that the command starts stays in one job object, so that no process is missed. A program that insists on starting a process outside of it (`CREATE_BREAKAWAY_FROM_JOB`) gets "access denied".
- On Windows without a pseudo terminal, Ctrl+C within about a tenth of a second after the start can be lost. Press it again.
- Commands with arguments that are not valid Unicode are refused.
- Work that is handed to a program outside the process tree, such as a build server or container daemon that was already running, does not show up.
- On Windows, CPU time is counted in steps of about 16 ms. It is rough for processes that use less than about 100 ms, and 0 ms can mean less than one step.
- The CPU time within a stall, and the shading of the bars, come from samples taken about every 50 ms. Both are rough for very short waits and processes.
- A process that was running during a stall is not necessarily its cause. lagtree reports what overlapped, not why it was slow. It names idle servers and wrappers after the programs that worked or were waited for, but that is a judgement from CPU use and process times.
- I/O means bytes passed through read and write calls on Windows and Linux, but disk traffic on macOS. The numbers are not comparable between these systems. Most network traffic is not counted.
- The JSON formats can still change before version 1.0. Each has a `schema_version`.

[0.1.0]: https://github.com/Noamcelermajer/lagtree/releases/tag/v0.1.0

# Contributing

Bug reports and pull requests are welcome. For a larger change, please open an issue first, so
that we can agree on the direction before you spend time on it.

## Build and test

You need Rust 1.85 or newer, installed with [rustup](https://rustup.rs).

```sh
cargo run -- -- cargo --version    # the first -- is for cargo, the second for lagtree
cargo fmt
cargo clippy --all-targets -- -D warnings
cargo test
```

CI runs the same checks on Windows, Linux and macOS, plus `cargo check` with Rust 1.85 and a
check that the files linked in the README exist. Do not add `--all-targets` to `cargo test`:
cargo then does not rebuild `examples/workload.rs`, the program that the end-to-end tests run.

Much of the code is specific to one platform. You can check the others without having them:

```sh
rustup target add x86_64-pc-windows-msvc x86_64-unknown-linux-gnu aarch64-apple-darwin
cargo clippy --all-targets --target x86_64-pc-windows-msvc -- -D warnings
cargo clippy --all-targets --target x86_64-unknown-linux-gnu -- -D warnings
cargo clippy --all-targets --target aarch64-apple-darwin -- -D warnings
```

This only compiles the code. Say in the pull request which platforms you have run it on.

## Where things are

| Path | Content |
| --- | --- |
| `src/cli.rs`, `src/app.rs` | Command line options, and what happens for each of them |
| `src/model.rs` | The trace: what is saved, exported as JSON and read back |
| `src/platform/` | Runs the command and captures the process tree |
| `src/platform/windows/` | Job object and I/O completion port, ConPTY |
| `src/platform/unix/` | PTY, sampling of `/proc` (Linux) and libproc (macOS) |
| `src/stream/` | Splits the output into timed lines and draws the live gutter |
| `src/label.rs` | Readable process names, e.g. `node vite` instead of `node.exe` |
| `src/analyze.rs` | Waterfall rows, stalls and totals |
| `src/diff.rs` | Comparison of two traces |
| `src/render/` | Reports for the terminal, Markdown and SVG |
| `src/storage.rs` | Saved runs, reading and writing trace files |
| `src/testdata.rs` | Sample traces for unit tests |

Capturing, analysing and rendering are separate. Code in `analyze`, `diff`, `label` and
`render` works on a finished trace and can be tested without starting a process.

## Guidelines

- Reports must not claim more than was measured. Estimated or sampled values are labelled.
- Tests are deterministic: no real delays where a timestamp can be passed in.
- Comments explain why something is done, and every `unsafe` block has a `SAFETY` comment.
- New dependencies need a good reason.
- An incompatible change of the JSON format needs a new `TRACE_SCHEMA_VERSION`.
- Mention changes that users notice in `CHANGELOG.md`.

If you change the install scripts, check `install.sh` with
[shellcheck](https://www.shellcheck.net) and try `install.ps1` in Windows PowerShell 5.1 as
well as in PowerShell 7. `LAGTREE_BASE_URL` makes both download from another address, such as
a local `python -m http.server`.

## Releases

For maintainers:

1. Set the new version in `Cargo.toml` and run `cargo check`, which updates `Cargo.lock`.
2. Add a section `## [x.y.z] - YYYY-MM-DD` to `CHANGELOG.md`, with a link at the end of the
   file. Its text becomes the release notes. Write each list item on one line, because GitHub
   keeps line breaks in release notes.
3. Commit, push to `main` and wait for CI.
4. Push the tag: `git tag vx.y.z && git push origin vx.y.z`.
5. When the release is out, set the new version and checksums in
   [homebrew-tap](https://github.com/Noamcelermajer/homebrew-tap).
6. Check out the tag and run `cargo publish --locked`. A version on crates.io can never be
   replaced, so do this last.

The release workflow compares the tag with `Cargo.toml`, runs the tests, builds the archives
for all four targets, writes `SHA256SUMS.txt`, attests the build and creates the GitHub
release. Nothing is published unless all of that succeeds. In the end it runs both install scripts
on fresh machines (`install.yml`, which can also be started by hand). Tags with a suffix, such as
`v0.2.0-rc.1`, become prereleases, which the install scripts ignore unless
`LAGTREE_VERSION` asks for one.

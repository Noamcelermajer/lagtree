# Security

## Reporting a vulnerability

Please report security problems privately, not in a public issue: open the repository's
**Security** tab and choose **Report a vulnerability**, or go directly to
<https://github.com/Noamcelermajer/lagtree/security/advisories/new>.

Include the version (`lagtree --version`), the operating system and the steps to reproduce
the problem. There is no guaranteed response time.

## Supported versions

Only the latest release gets security fixes.

## What matters in this project

lagtree runs the command you give it, with your rights and your environment. That is its
purpose and not a vulnerability. It is not a sandbox. These are the places where a mistake
would be one:

- **Starting the command.** The arguments must reach the program exactly as given. Batch
  files (`.cmd`, `.bat`) on Windows are the difficult case, because `cmd.exe` parses their
  arguments again. lagtree quotes them so that an argument cannot start another command
  (CVE-2024-24576, CVE-2024-43402), and refuses arguments that cannot be passed safely.
- **Reading trace files.** A trace may come from someone else. Opening or comparing one must
  never run anything, write outside the requested output file or crash lagtree, and its text
  must not be able to send control sequences to your terminal.
- **Generated Markdown and SVG.** Command lines and program output end up in these files.
  They must be escaped, so that they cannot add markup, links or scripts.
- **Install scripts and releases.** The scripts verify the SHA-256 checksum of what they
  download and do not need administrator rights.

## Traces can contain secrets

A trace contains the full command lines of all captured processes, the working directory and
the recorded output. Passwords and tokens that were passed as arguments or printed by a
program are in it, too. lagtree does not detect or remove them.

- Saved runs are kept in your user cache directory, or in `LAGTREE_CACHE_DIR` if it is set.
- A file written with `-o`, `--md` or `--svg` gets the usual permissions of new files. If it
  replaces a file, it keeps the permissions of that file where the file system allows it.
- Check trace files and `--json`, `--md` or `--svg` reports before you attach them to an issue
  or a pull request, or print them in a public CI log.

## Verifying a download

Each release has a `SHA256SUMS.txt`. It shows that a download is intact, but it comes from the
same place as the archives. The build provenance attestation shows that an archive was built
by the release workflow of this repository. Check it with the GitHub CLI:

```sh
gh attestation verify lagtree-v0.1.0-x86_64-unknown-linux-gnu.tar.gz --repo Noamcelermajer/lagtree
```

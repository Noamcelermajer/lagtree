---
name: Bug report
about: Something does not work, or a report shows wrong numbers
labels: bug
---

<!--
Security problems: please do not open an issue, see SECURITY.md.

Output, reports and trace files contain command lines, paths and program output.
Remove passwords, tokens and anything private before you paste them here.
-->

**What happened**

**What you expected instead**

**How to reproduce it**

The full command line, ideally with a command that others can run too:

```
lagtree -- ...
```

**Output**

```
```

**Environment**

- `lagtree --version`:
- Operating system and version:
- Terminal and shell:
- Installed from (release archive, install script, `cargo install`):

**Anything else**

Does it also happen with `--pipe`? If a report is wrong, a trace file helps, once private
data is removed: `lagtree last --output trace.json` writes the one of the last run.

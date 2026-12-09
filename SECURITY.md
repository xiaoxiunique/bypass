# Security Policy

## Execution Model

`bp` is a personal terminal coding agent designed for zero-interruption workflows. **By design, `bp` does not sandbox tool execution or prompt for permission before running shell commands or editing files.**

Built-in safety nets:
- **Plan mode (`Shift+Tab` / `/plan`)**: restricts file-modifying tools (`edit`, `write`, `apply_patch`) to `.bp/plans/*.md`.
- **Doom-loop guard**: blocks repeated identical tool calls.
- **Shadow git snapshots (`/undo`, `/redo`)**: tracks file changes per turn without touching the repository's own `.git`.

If you run `bp` on untrusted repositories, against untrusted web content, or in unattended autonomous modes (`/auto`, `/goal`, `bp cron`), run it inside a container, VM, or disposable git worktree.

## Local Trust Boundaries

- **Credentials**: `~/.config/bp/config.toml` (when managed by `bp mcp`) and `~/.bp/accounts.json` are written atomically with `0600` permissions. External tool credential importers (`opencode_import`, `ccswitch_import`) are **off by default** and only read external state when explicitly enabled.
- **Session sockets**: per-session Unix domain sockets (`~/.bp/run/*.sock` or `/tmp/bp-<uid>/*.sock`) use `0700` directories, `0600` sockets, and `peer_cred` UID verification on every accepted connection.

## Reporting a Vulnerability

Please do not open a public GitHub issue for security vulnerabilities (such as local privilege escalation via session sockets, unintended command injection in tool wrappers, or credential leaks).

Use GitHub's private vulnerability reporting (Security Advisories) on this repository, or contact the maintainer privately with reproduction steps and affected versions.

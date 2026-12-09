# Contributing to bp

Thanks for your interest in contributing to `bp`.

## Workspace Layout

Dependency direction: `bp-types <- bp-llm <- bp-core <- bp-tools <- bp-cli`.

- `crates/bp-types` — wire/event/message types (`serde` only).
- `crates/bp-llm` — OpenAI Chat Completions, OpenAI Responses, and Anthropic Messages clients plus `models.toml`.
- `crates/bp-core` — hook-driven agent loop, JSONL tree sessions, SQLite/FTS5 index, compaction, `/undo` snapshots, and config.
- `crates/bp-tools` — built-in tools, fuzzy edit matching, `apply_patch`, LSP, MCP, background terminals, and subagents.
- `crates/bp-cli` — TUI, `-p`/`--json` print mode, `--rpc` JSONL mode, Unix session socket, and scheduler.

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) and [AGENTS.md](AGENTS.md) for core invariants before making structural changes.

## Local Development

```sh
cargo check --workspace --all-targets
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo build --release
```

### Testing Guidelines

- All unit and agent-loop tests run completely offline using `bp_core::testkit::Mock` (a local scripted SSE server). Never add tests that hit external networks.
- Tests that touch `~/.bp` or `~/.config/bp` must isolate state via `bp_core::session::tests_env::home(dir)` or `BP_CONFIG_DIR`.
- Name tests as descriptive snake_case sentences (e.g. `steer_preempts_a_streaming_answer`).

### Code Style

- Match the surrounding hand-formatted style; do not run `cargo fmt` across unrelated files.
- Keep policy in `Hooks` implementations rather than branching inside `bp-core`'s agent loop.
- Preserve byte-stability of the prompt-cache prefix (`system`, `tools`, and message prefix) for side calls and in-place compaction.
- Update documentation (`README.md` or `docs/USAGE.md`) in the same PR as any user-visible change.

### Commits

Use short, imperative Conventional Commits (`feat(tui): ...`, `fix(llm): ...`, `docs: ...`) with a brief body explaining the problem and why the change fixes it.

# AGENTS.md

bp is a personal terminal coding agent in Rust (macOS arm64 first; Linux only needs to compile). User-facing behaviour is `README.md` and `docs/USAGE.md`; the architecture and its invariants are in `docs/ARCHITECTURE.md`. `CLAUDE.md` states the same rules as this file.

## Project structure

Workspace crates, dependency direction `bp-types ← bp-llm ← bp-core ← bp-tools ← bp-cli` (`crates/*`, resolver 2, edition 2021, unpublished):

- **bp-types** — `Message`/`Part`, `AgentEvent`, `Usage`, stop reasons. serde only.
- **bp-llm** — the three wire protocols, chosen by a provider's `api`: `chat_compat.rs` (OpenAI Chat Completions), `responses.rs` (OpenAI Responses; Codex client headers only for a provider set `codex_client`), `anthropic.rs` (Messages, explicit cache breakpoints). `models.toml` (embedded via `include_str!`) holds per-model facts matched by longest glob on model id; users override in `~/.config/bp/models.toml`.
- **bp-core** — agent loop (`agent.rs`) and all state: sessions (JSONL trees, `session.rs`) with a SQLite/FTS5 index (`index.rs`), config + provider import (`config.rs`, `opencode*.rs`, `ccswitch.rs`), compaction, `/undo` snapshots, jobs, hooks, memory, prompt assembly (`prompt.rs`).
- **bp-tools** — built-in tools and the "smart layer": `builtins()` in `lib.rs` assembles the registry + default hook chain; fuzzy edit matcher (`replace.rs`), Codex `apply_patch` (`patch.rs`), in-process search, LSP, MCP, subagents.
- **bp-cli** — the `bp` binary: TUI (`tui/`), print/JSON (`-p`) and RPC (`--rpc`) modes, per-session Unix socket, `bp cron`/`scheduler`, `init`, `login`. `setup.rs` builds the `Agent` for every mode; `child.rs` builds subagents.

Other dirs: `prompts/` and `crates/bp-tools/{desc,prompts}/` are `include_str!`'d into the binary; `bench/` is the eval set (tasks + `run.py`); `scripts/`, `assets/`, `docs/`.

## Commands

```sh
cargo build --release                  # target/release/bp
cargo check --workspace --all-targets  # what the `check` tool runs
cargo test                             # whole workspace
cargo test -p bp-core                  # one crate
cargo test -p bp-core plain_turn       # one test, by name substring
cargo clippy
bench/reference.sh                     # proves every bench task is solvable and its verifier sound
BENCH_MODEL=<provider>/<model> bench/run.py --agents bp,opencode --runs 3 [--tasks py-*]   # needs a release build and a live provider
```

- **Do not run `cargo fmt`.** The code is not rustfmt-formatted (long single-line expressions, no `rustfmt.toml`); it would rewrite nearly every file. Match the surrounding style by hand. There is no `rust-toolchain`, `clippy.toml` or CI config — checks are local.
- Prefer the `check`/`test` tools over raw cargo; they filter output to errors.

## Code style

- Hand-formatted, dense Rust: long single-line expressions, no trailing-comment banners, `//!` doc headers per module.
- Errors: `anyhow` for fallible functions, `thiserror` for typed protocol errors (`bp-llm`); avoid new error enums without cause.
- Serde for all wire/state types; async via tokio, tools implement the async `Tool` trait.
- Imports: std first, then external crates, then `bp_*`; `use` lists are alphabetized inside a group.

## Testing

- `#[tokio::test]` (async) and `#[test]`, inline in each module under `#[cfg(test)]`, plus agent-loop tests in `crates/bp-core/src/agent_tests.rs`.
- Test names are descriptive snake_case phrases (`steer_preempts_a_streaming_answer`), not `test_*`.
- Tests never hit the network: `bp_core::testkit::Mock` is a scripted SSE chat-completions server (queue `Script`s, then assert on captured request bodies).
- Tests touching `~/.bp` state must use `bp_core::session::tests_env::home(dir)` (sets `BP_HOME` under a process-wide lock). `BP_CONFIG_DIR` similarly redirects `~/.config/bp`.

## Commits and PRs

- `type(scope): summary` (`feat`, `fix`, `style`; scopes like `tui`, `agent`, `compact`, `responses`, `mcp`), with a prose body explaining the problem and why the change fixes it.
- A user-visible change updates `README.md` in the same commit, in its existing terse, plain-prose style.
- No `Co-Authored-By` / AI attribution lines.

## Key invariants (do not break)

- **Mechanism vs policy.** `bp-core`'s loop knows nothing about the smart layer; policy (plan mode, doom-loop guard, reminders, tool-call repair, max-steps, diagnostics, truncation) plugs in through the `Hooks` trait (`bp-core/src/hooks.rs`). Add behaviour as a hook, not a branch in `agent.rs`.
- **The prompt cache is the design centre.** Side requests (`/side`, `/ask`, summary, `/auto`, forks, compaction) re-send the session's *last request exactly as sent* (`Handle.sent`, `SentSlot`) and only append to the end. Preserve byte-stability of the prefix when changing prompts, tools, or request assembly.
- **Pending input follows Codex** (`inbox.rs`): Enter steers into the running turn, Tab queues the next one.
- No permission system or sandbox by design; doom-loop detection and plan mode's read-only restriction are the only gates.
- Editing anything under `prompts/`, `crates/bp-tools/{desc,prompts}/` or `crates/bp-llm/models.toml` needs a rebuild to take effect.

## Environment

- `BP_DUMP_DIR=<dir>` writes every request body as sent; `BP_LOG` sets the log filter (logs in `~/.bp/logs/`); `BP_HOME` / `BP_CONFIG_DIR` redirect state and config.
- `bench/results/` and `target/` are untracked build/run output — do not commit them.

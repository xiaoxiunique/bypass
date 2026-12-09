# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

bp is a personal terminal coding agent in Rust (macOS arm64 first; Linux only needs to compile). User-facing behaviour is documented in `README.md` and `docs/USAGE.md`; the architecture and its invariants are in `docs/ARCHITECTURE.md`.

## Commands

```sh
cargo build --release                  # target/release/bp
cargo test                             # whole workspace
cargo test -p bp-core                  # one crate
cargo test -p bp-core plain_turn       # one test, by name substring
cargo clippy
bench/reference.sh                     # proves every bench task is solvable and its verifier sound
BENCH_MODEL=<provider>/<model> bench/run.py --agents bp,opencode --runs 3 [--tasks py-*]   # needs a release build and a live provider
```

- **Do not run `cargo fmt` on the workspace.** The code is not rustfmt-formatted (long single-line expressions, no `rustfmt.toml`); `cargo fmt` would rewrite nearly every file. Match the surrounding style by hand.
- Tests never hit the network: `bp_core::testkit::Mock` is a scripted SSE chat-completions server (queue `Script`s, then assert on the captured request bodies). Agent-loop tests live in `crates/bp-core/src/agent_tests.rs`.
- Tests that touch `~/.bp` state must use `bp_core::session::tests_env::home(dir)`, which sets `BP_HOME` under a process-wide lock. `BP_CONFIG_DIR` similarly redirects `~/.config/bp`.
- `BP_DUMP_DIR=<dir>` writes every request body as sent; `BP_LOG` sets the log filter (logs in `~/.bp/logs/`).

## Architecture

Workspace crates, dependency direction `bp-types ← bp-llm ← bp-core ← bp-tools ← bp-cli`:

- **bp-types** — `Message`/`Part`, `AgentEvent`, `Usage`, stop reasons. serde only.
- **bp-llm** — the three wire protocols, chosen by a provider's `api`: `chat_compat.rs` (OpenAI Chat Completions, with per-vendor `Compat` flags and thinking formats detected by provider *and* by model id), `responses.rs` (OpenAI Responses; Codex client headers only for a provider set `codex_client`), `anthropic.rs` (Messages, explicit cache breakpoints). `models.toml` (embedded via `include_str!`) holds per-model facts — context, thinking levels, prompt file, edit tool, compat overrides, `[[price]]` tables — matched by longest glob on model id; users override in `~/.config/bp/models.toml`.
- **bp-core** — the agent loop (`agent.rs`) and everything stateful: sessions (JSONL trees, `session.rs`) with a SQLite/FTS5 index (`index.rs`), config merging and provider import (`config.rs`, `opencode*.rs`, `ccswitch.rs`), compaction, `/undo` snapshots (shadow git repo), jobs/scheduling, lifecycle hooks, memory, system-prompt assembly (`prompt.rs`, which embeds `prompts/*.md`).
- **bp-tools** — built-in tools and the "smart layer". `builtins()` in `lib.rs` assembles the tool registry and the default hook chain. Tool descriptions are `desc/*.txt`, internal prompts `prompts/*.txt`, both `include_str!`'d. Includes OpenCode's 9-step fuzzy edit matcher (`replace.rs`), Codex-style `apply_patch` (`patch.rs`, used instead of edit/write for GPT models), in-process ripgrep/fd/nucleo search, LSP diagnostics, MCP client, subagent fleet.
- **bp-cli** — the `bp` binary: TUI (ratatui, `tui/`), print/JSON (`-p`) and RPC (`--rpc`) modes, per-session Unix socket, `bp cron`/`scheduler`, `init`, `login`. `setup.rs` builds an `Agent` from config + flags and is shared by every mode; `child.rs` builds subagents (explore, general, oracle, fork).

### Key invariants

- **Mechanism vs policy.** The loop in `bp-core` knows nothing about the smart layer; policy (plan mode, doom-loop guard, reminders, tool-call repair, max-steps, diagnostics, truncation) plugs in through the `Hooks` trait (`bp-core/src/hooks.rs`). Add behaviour as a hook, not as a branch in `agent.rs`.
- **The prompt cache is the design centre.** Side requests (`/side`, `/ask`, the summary line, `/auto` supervisor, forks, compaction) re-send the session's *last request exactly as sent* — recorded in `Handle.sent` (`SentSlot`) — and only append to the end. Anything that changes the system prompt, the tool list, or the middle of the history makes the next request re-read everything at full price. That is why a session's system prompt is stored at session start and reused on resume, why the date change is a trailing reminder (`DateNote`), and why pruning is off by default. Preserve byte-stability of the prefix when changing prompts, tools, or request assembly.
- **Pending input follows Codex** (`inbox.rs`): Enter steers into the running turn (injected before the next sampling request, cancelling a streaming answer; running tools finish), Tab queues a new turn after this one.
- No permission system or sandbox by design; doom-loop detection and plan mode's read-only restriction are the only gates, both hooks.
- Assets under `prompts/`, `crates/bp-tools/desc/`, `crates/bp-tools/prompts/` and `crates/bp-llm/models.toml` are compiled into the binary — a rebuild is needed to see changes.

## Conventions

- Commits: `type(scope): summary` (`feat`, `fix`, `style`; scopes like `tui`, `agent`, `compact`, `responses`, `mcp`), with a prose body explaining the problem and why the change fixes it.
- A user-visible change updates `README.md` in the same commit, in its existing terse, plain-prose style.

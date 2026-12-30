# Architecture

`bp` is a Cargo workspace of five crates with a strict one-way dependency graph:

```text
bp-types  ←  bp-llm  ←  bp-core  ←  bp-tools  ←  bp-cli
```

## Crates

| Crate | Responsibility |
|---|---|
| `bp-types` | Wire and state data structures (`Message`, `Part`, `AgentEvent`, `Usage`, `StopReason`). Depends only on `serde`. |
| `bp-llm` | Three streaming wire protocols (`chat_compat.rs` for OpenAI Chat Completions, `responses.rs` for OpenAI Responses, `anthropic.rs` for Anthropic Messages), lenient JSON argument repair (`json_repair.rs`), and `models.toml` metadata/pricing catalog. |
| `bp-core` | The minimal agent loop (`agent.rs`), `Hooks` extension trait (`hooks.rs`), Codex-style input queue (`inbox.rs`), tree-structured JSONL sessions (`session.rs`) with SQLite/FTS5 search (`index.rs`), compaction (`compact.rs`), shadow-git `/undo` snapshots (`snapshot.rs`), scheduled jobs (`jobs.rs`), lifecycle hooks (`lifecycle.rs`), memory (`memory.rs`), and config loading (`config.rs`). |
| `bp-tools` | Built-in tools and the policy ("smart") layer assembled in `lib.rs`: 9-step fuzzy edit matcher (`replace.rs`), Codex `apply_patch` (`patch.rs`), in-process search (`search.rs`), LSP diagnostics (`lsp.rs`), MCP client (`mcp.rs`), background terminals (`terminals.rs`), subagent fleet (`fleet.rs`, `agents.rs`), web search/fetch (`web.rs`), and tool guards (`smart.rs`, `mode.rs`). |
| `bp-cli` | The `bp` binary: interactive ratatui TUI (`tui/`), headless print/JSON mode (`-p`), JSONL RPC mode (`rpc.rs`), per-session Unix domain socket (`socket.rs`), `bp cron`/`scheduler` (`sched.rs`), hot binary upgrade (`upgrade.rs`), and subagent spawning (`child.rs`). |

## Core Design Invariants

### 1. Mechanism vs. Policy

`bp-core`'s turn loop (`Agent::run_turn`) owns sampling, retries, streaming preemption, tool dispatch, and persistence. Policy — plan mode read-only gates, doom-loop blocking, truncation, tool-call repair, max-steps, diagnostics, MCP dynamic tool injection — plugs in via the `Hooks` trait (`crates/bp-core/src/hooks.rs`):

- `prepare_request(&mut TurnRequest, &[Message])` — adjust system prompt, tool specs, or trailing synthetic messages before sending.
- `transform_context(&mut Vec<Message>)` — view-time transformations without mutating persisted history.
- `before_tool(&ToolCallView) -> ToolGate` — allow or block a tool call.
- `after_tool(&ToolCallView, &mut ToolOutput)` — truncate output, append diagnostics, etc.
- `on_event(&AgentEvent)` — observe lifecycle and streaming events.

### 2. Prompt Cache as the Design Centre

Provider prompt caches reward byte-identical prefixes (`system`, `tools`, and message prefix). `Agent` maintains a `Sent` snapshot (`Handle.sent`) of the exact last request as sent — including everything injected by `prepare_request` hooks — and tracks a FNV-1a `prefix_fingerprint`.

Every auxiliary feature reuses that exact prefix and only appends at the tail:
- **In-place compaction** (`summary_in_place`) asks the session model to summarize at the end of its cached conversation before falling back to a separate text-only summary.
- **`/side` and `/ask`** fork from `Handle.sent` past a boundary note without writing back to the main session.
- **Subagent `fork`** inherits the parent's `system`, `tools`, `model`, and `cache_key`.
- **Summaries, session titles, and `/auto` supervision** append a single prompt to the cached prefix.
- **Session prompt pinning** stores the initial system prompt in the session file so date rollovers or binary upgrades never silently invalidate the prefix on resume.

### 3. Atomic Input Queue (Codex Model)

`Inbox` (`crates/bp-core/src/inbox.rs`) holds `running`, `accepting_steers`, `steers`, `rejected`, and `queued` under one lock:
- **Enter (steer)** enters before the next sampling step and cancels an in-flight stream (`instant_interrupt`).
- **Tab (queue)** waits until the active turn ends and runs as its own turn.
- Atomic `try_steer`, `try_queue`, and `next_turn_input_or_idle` eliminate check-then-act races across TUI, RPC, Unix sockets, background terminals, and subagent completions.

### 4. External Host & Lifecycle Protocol

`bp` integrates with any terminal multiplexer, IDE, or orchestrator via two standard mechanisms:
- **[RPC v2](RPC.md)** uses one agent owner, one stdout writer and a per-attachment event journal in `bp-cli/src/rpc/server.rs`. The server polls the exclusive operation alongside input and events. Live controls, cancellation and questions remain responsive while a verifier runs. Switching sessions replaces the agent and its resources and starts a new stream.
- **Lifecycle hooks (`[hooks]` or `BP_LIFECYCLE_COMMAND`)**: invokes an external command with a JSON payload on stdin for `SessionStart`, `UserPromptSubmit`, `PreToolUse`, `Waiting`, `Stop` (including `last_assistant_message` and `tools_used`), `Error`, `SessionEnd`, and `Auto*` events.

### 5. Autonomous runs

`bp-cli/src/execution.rs` groups model turns, child completions and pursuit checks into one result. A verifier runs after outstanding child notifications have been processed. The receipt includes the last check and the delta of the shared budget. A scheduled prompt sent to a live TUI waits for its runner's reply. The scheduler uses a separate process for isolated jobs and checks its receipt against its exit status.

The shared `RunEnv` carries a budget. The meter charges each returned usage record once with the price of that request's model. Copies of `Sent` carry the same ledger for side requests. A cancellation token stops peers at the limit. Per-model prices never live in a shared mutable current-model slot.

An isolated child starts on a dedicated branch and checkout. Its prompt, working directory, tool paths and LSP use the new checkout. A fork preserves the parent's request prefix and appends the new working directory to its task. The child session stores checkout metadata outside the conversation. The fleet reports changed paths and possible overlaps to the parent before it declares completion.

### 6. Offline-First Testing

Tests use a local scripted SSE server, `bp_core::testkit::Mock`, to queue responses and record request bodies. The process tests in `crates/bp-cli/tests/runtime.rs` launch the actual executable with disposable state, configuration and working directories. Run them with `cargo test -p bp-cli --test runtime`.

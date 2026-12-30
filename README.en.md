<p align="center">
  <img src="assets/logo/logo.png" width="96" alt="bp">
</p>

<h1 align="center">bp</h1>

<p align="center"><a href="README.md">简体中文</a> · <strong>English</strong></p>

<p align="center">
  <strong>A Rust autonomous coding engine in under 20 MB of RAM, built around byte-stable prompt caching, deterministic verification, isolated worktrees, and cross-session collaboration.</strong>
</p>

<p align="center">
  <a href="#what-makes-bp-different">What Makes bp Different</a> ·
  <a href="#benchmarks">Benchmarks</a> ·
  <a href="#quick-start">Quick Start</a> ·
  <a href="#commands--keys">Commands &amp; Keys</a> ·
  <a href="docs/RPC.md">RPC Runtime</a> ·
  <a href="docs/USAGE.md">Full Reference</a>
</p>

<p align="center">
  <a href="assets/promo/bp-promo.mp4"><img src="assets/promo/bp-promo.gif" width="800" alt="bp in 35 seconds: steering a running turn, side requests on the cached prefix, an unattended worktree run, and benchmark numbers"></a>
  <br>
  <sub>35 s tour · click for the full-quality video with sound</sub>
</p>

---

`bp` pairs a tiny, hook-driven Rust core (under 20 MB of RAM while working) with battle-tested editing tools (nine-step fuzzy matching, Codex `apply_patch`, in-process ripgrep/fzf, LSP diagnostics, lazy MCP) and four capabilities built for serious, unattended multi-repo development:

## What Makes bp Different

1. **Unattended runs you can actually trust overnight**
   - **`bp --worktree [name]`**: runs in an isolated git worktree under `~/.bp/worktrees/` — auto-removes clean runs, keeps dirty runs with exact `git merge` / cleanup commands on exit.
   - **`/goal --verify "<cmd>" [condition]`**: deterministic shell verification after every turn (`cargo test`, `pytest`, `tsc`); failures skip the LLM judge and feed the clean error tail straight into the next turn.
   - **Shared cost limit** with `--max-cost <usd>` or `/budget <usd>`. Parent, children, judges and side calls share one estimate. Reaching the limit stops new requests and cancels outstanding work. Concurrent usage can overshoot.
   - **[Run results](docs/USAGE.md#execution-results)** distinguish verified, unfinished, timed-out and interrupted work. Use `--timeout` in print mode and `bp cron log --json` to inspect scheduled runs.
   - **Independent child checkouts** with `bp --isolate-agents` for writable children or `isolation: "worktree"` on a single task. Each starts at Git HEAD. Inspect changes and potential overlaps with `/agent <id>` and `/agent <id> diff` before integrating them.
2. **Cross-session multi-repo collaboration (`ask_session` & `/ask`)**
   - Built-in **`ask_session`** tool lets an agent in one repo query another live (or closed) `bp` session over its local Unix socket — reusing that session's cached prompt prefix read-only, with zero copy-pasting between frontend/backend/app repos.
3. **Prompt Cache X-Ray (`/cache`) & byte-stable prefix reuse**
   - `/side`, `/ask`, live summaries, session titles, `fork` subagents, `/auto` supervisors, and in-place compaction all reuse the exact cached prefix.
   - **`/cache`** pinpoints the exact layer where a cache miss diverged (`system` line number, added/removed MCP tool, mutated message index, or TTL expiry) alongside dollar savings vs. waste.
4. **Reverse Mode for targets you are authorized to analyze (`bp --reverse`, `/reverse`)**
   - For security audits, interoperability and debugging your own clients: a Startup Gate (target, scope, tools, delivery) before any deliverable is written or anything but a read-only probe runs, graded evidence (E1 runtime … E4 guess), a circuit breaker that stops dynamic hooking after three failures until new static evidence is found, and 16 built-in playbooks covering web, Android, iOS, macOS, mini-programs and native binaries. Enforced by hooks, shared with subagents, kept across compaction. See [docs/REVERSE_MODE_SOP.md](docs/REVERSE_MODE_SOP.md).
5. **Embeddable headless coding runtime in under 20 MB (`bp --rpc`)**
   - [JSONL RPC v2](docs/RPC.md) supports session forks and switching, task and budget controls, diff preview and restore, event replay and recovery. Existing stdio prompts still work. See the [Python](examples/rpc/python_client.py) and [TypeScript](examples/rpc/ts_client.ts) clients.

## Benchmarks

bp against each vendor's own agent **on the same model**, every agent from a clean profile (no user instructions, plugins or MCP servers): 22 tasks in 6 languages, 5 of them checked by hidden tests, 3 runs each, side by side. Medians; *original · harder* tasks.

| Model | Agent | Pass | Time / task | Input tokens / task | Output tokens / task | Agent memory (language servers apart) |
|---|---|---:|---:|---:|---:|---:|
| Claude Sonnet 5.5 | **bp** | 66 / 66 | **14.8 s · 31.6 s** | **38k · 57k** | **0.56k** · 2.94k | **17 MB** |
| | Claude Code 2.1.310 | 66 / 66 | 19.4 s · 33.6 s | 54k · 72k | 0.81k · **2.93k** | 206 MB |
| GPT 6.1 Sol | **bp** | 66 / 66 | **31.5 s · 64.5 s** | **38k · 44k** | 0.41k · **2.39k** | **17 MB** |
| | Codex 0.156.1 | 66 / 66 | 34.5 s · 68.2 s | 60k · 65k | **0.40k** · 2.48k | 140 MB |
| DeepSeek v4.1 Flash | **bp** | 66 / 66 | **14.7 s · 50.4 s** | **36k · 63k** | **0.53k · 4.72k** | **21 MB** |
| | OpenCode 1.19.4 | 66 / 66 | 20.7 s · 60.5 s | 60k · 97k | 0.57k · 4.94k | 623 MB |

Before doing anything, bp installs as one 18 MB binary (others: 173–312 MB), starts in 4 ms (9–204 ms) and idles in 13 MB (77–516 MB). Where it does not win: output tokens on two halves of a row, ties in effect (2.94k against 2.93k, 0.41k against 0.40k). Method, uncached tokens, language-server memory and every number: [bench/RESULTS.md](bench/RESULTS.md).

## Why bp

- **Native Rust footprint**: single 18 MB binary, starts in milliseconds, under 20 MB of RAM while working (others take 140–650 MB) — run 10 sessions side by side or headless cron jobs without burning memory.
- **Prompt-cache first**: `bp` records the exact request prefix (`system`, `tools`, message history) and reuses it across `/side`, `/ask`, summaries, titles, `/auto`, `fork` subagents, and in-place compaction — and flags unexpected cache misses with cost impact in the TUI.
- **Waiting costs no turns**: a long build moves to the background after 2 minutes and wakes the session when it ends, `run_in_background` with `until_output` / `until` returns the moment a server is ready, `sleep` polling is refused, and `keep_alive` keeps tunnels, proxies and dev servers up (restarted on exit or failed health check), so the model never burns turns guessing how long to wait or restarting `iproxy` by hand.
- **Zero-interruption steering (Codex input model)**: press **Enter** mid-turn to steer immediately (preempting a streaming answer), **Tab** to queue for the next turn, **Shift+Tab** to toggle read-only plan mode, and `/undo` / `/redo` backed by shadow git trees that never touch your `.git`.
- **Autonomous & scriptable**:
  - `/goal <condition>` — separate evaluator checks progress after every turn until met.
  - `/auto [goal]` — supervisor drives multi-turn work on the cached prefix, up to 100 turns, surviving restarts.
  - `/loop [--quiet] [--persist] [interval|"cron"] <prompt>` — recurring, cron, or self-paced loops with isolated quiet checks (`NO_CHANGE` stays silent), session persistence across `--resume`, pause/resume/circuit-breaker, and unified `schedule` view.
  - `bp -p "..." --json`, `bp --rpc` (JSONL stdio), per-session Unix sockets, `bp cron add --worktree --max-cost`, and generic lifecycle hooks (`[hooks]` / `BP_LIFECYCLE_COMMAND`).
- **Seamless self-upgrade**: a running TUI watches its own binary and hot-replaces itself via `exec` once idle after a rebuild, resuming your conversation in place.
- **Three wire protocols, one interface**: OpenAI Chat Completions (`openai-completions`), OpenAI Responses (`openai-responses`), and Anthropic Messages (`anthropic` with explicit cache breakpoints and adaptive thinking).

## Quick Start

### 1. Install

**Homebrew (macOS & Linux):**

```sh
brew install xiaoxiunique/tap/bypass
```

**Shell installer (pre-built binary, SHA-256 verified, no Rust needed):**

```sh
curl -fsSL https://raw.githubusercontent.com/xiaoxiunique/bypass/main/scripts/install.sh | sh
```

**Build from source (requires Rust, edition 2021):**

```sh
git clone https://github.com/xiaoxiunique/bypass.git
cd bypass
cargo install --path crates/bp-cli --locked
```

### 2. Set an API Key

Already signed in to OpenCode (Go or Zen plan), or using CC Switch or [magpie](https://github.com/yetone/magpie)? Just run `bp`: with no model set, it finds them, asks before using them, and lets you pick a default model, then starts. With none of them, it asks for a DeepSeek, Kimi, Zhipu GLM or OpenRouter API key, checks it with the vendor, and saves it to `~/.config/bp/config.toml` (mode 600).

`bp` also picks up standard API key environment variables with zero config:

```sh
export ANTHROPIC_API_KEY="sk-ant-..."   # or OPENAI_API_KEY / OPENROUTER_API_KEY / DEEPSEEK_API_KEY
bp
```

Or configure custom providers, models, MCP servers, and hooks in `~/.config/bp/config.toml`:

```sh
bp config   # opens config.toml in $VISUAL / $EDITOR and validates on save
bp init     # checks PATH, models, scheduler, and MCP setup; offers to install rg, fd, uv, bun, jq, sd, ast-grep, yq, gh, shellcheck
```

Example `~/.config/bp/config.toml`:

```toml
model = "anthropic/claude-sonnet-4-6"
thinking = "high"

[provider.anthropic]
api = "anthropic"
base_url = "https://api.anthropic.com/v1"
api_key_env = "ANTHROPIC_API_KEY"
models = ["claude-sonnet-4-6", "claude-opus-4-6", "claude-haiku-4-5"]

[provider.openai]
api = "openai-responses"
base_url = "https://api.openai.com/v1"
api_key_env = "OPENAI_API_KEY"
models = ["gpt-5", "gpt-5-mini"]

[mcp.filesystem]
command = ["npx", "-y", "@modelcontextprotocol/server-filesystem", "."]
enabled = false   # off until loaded via /mcp or the `mcp` tool
```

### 3. Run

```sh
bp                                                      # interactive TUI in the current directory
bp --worktree fix-auth --max-cost 2.0                   # isolated git worktree and a $2 estimated budget
bp --worktree -p '/goal --verify "cargo test" --verify-timeout 10m --max-turns 6' --max-cost 3.0 --timeout 1800 --json
bp -c                                                   # continue this directory's latest session
bp --resume <id|keyword>                                # resume by session id or title search
bp --model openai/gpt-5                                 # override model for this run
bp -p "fix the failing tests"                           # headless single-prompt (--json for JSONL)
bp --rpc                                                # JSONL stdio runtime for external hosts
```

## Commands & Keys

### Keys

| Key | Action |
|---|---|
| **Enter** | Send; while running, **steer** into the active turn (preempts streaming) |
| **Tab** | Queue message for the next turn |
| **Esc** | Interrupt turn (and send pending steers immediately) |
| **Shift+←** | Pull last queued message back into the input |
| **Shift+Tab** | Toggle read-only **plan mode** |
| **Ctrl+V** | Attach clipboard image (with local macOS Vision OCR fallback) |
| **`/`** / **`@`** / **`#`** | Command menu / file picker / `.bp/features.md` feature picker |

### Highlighted Slash Commands

| Command | What it does |
|---|---|
| `/model [query]` · `/thinking <level>` | Switch model (fuzzy match; the session goes on with the new model's own system prompt) or thinking effort (`off`/`low`/`medium`/`high`/`max`) |
| `/side [question]` | Side conversation forked on the cached prefix while main work continues |
| `/ask <project> <question>` | Ask another live or closed `bp` session over its Unix socket |
| `/undo` · `/redo` | Restore or reapply the last turn's file changes via shadow git snapshots |
| `/goal [--verify "<cmd>"] <cond>` · `/auto` · `/loop` | Deterministic command verification, supervised execution, and recurring loops |
| `/cache` · `/budget [usd\|off]` · `/status` | Prompt Cache X-Ray divergence report, shared estimated budget, token/cost breakdown |
| `/compact` · `/export [file]` | In-place cached compaction and Markdown export |
| `/plan` · `/build` · `/review` · `/oracle` | Plan mode, read-only diff review, stronger-model second opinion |
| `/reverse [on\|off\|status\|pack]` | Reverse Mode: Startup Gate, graded evidence, circuit breaker, playbooks |
| `bp audit` · `/audit` | Check the host and local MCP, Skill and Hook configurations. Use `bp audit --json` for a local report or `/audit ai` to send the report to a model for triage. |
| `/mcp` · `/agents` · `/ps` · `/tui` | Toggle MCP servers, manage background subagents/terminals, configure TUI |
| `/init` · `/features` · `/memory` | Generate `AGENTS.md`, index project features, inspect per-project memory |

## Security Model

`bp` is built for high-trust, zero-interruption development: **it does not sandbox shell commands or pop up per-tool approval prompts.** Guardrails are plan mode (`Shift+Tab`), doom-loop blocking, and instant `/undo` file snapshots. Use a container or VM for untrusted code. Git worktrees isolate file changes, while shell processes still run with host permissions. See [SECURITY.md](SECURITY.md) for details.

External tool importers (`opencode_import`, `ccswitch_import`) are **disabled by default** and only read external configs if explicitly enabled in `config.toml`. `bp init` finds an OpenCode login (Go or Zen plan), CC Switch entries or a [magpie](https://github.com/yetone/magpie) gateway on the machine, asks before turning them on, and offers a default model from them.

## Documentation

- [docs/USAGE.md](docs/USAGE.md) — Complete CLI, TUI, providers, tools, MCP, subagents, lifecycle hooks, and configuration reference
- [docs/RPC.md](docs/RPC.md) — JSONL RPC protocol & [Python](examples/rpc/python_client.py) / [TypeScript](examples/rpc/ts_client.ts) embedding examples
- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) — Crate layout, hook architecture, prompt-cache invariants, and protocol design
- [CONTRIBUTING.md](CONTRIBUTING.md) — Building, offline testing, and contribution guide
- [SECURITY.md](SECURITY.md) — Trust model and vulnerability reporting

## License

[MIT](LICENSE). bp builds on OpenCode, Pi and Codex; their notices are in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

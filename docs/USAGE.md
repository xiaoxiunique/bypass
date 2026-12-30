# bp Reference Manual

Full reference for `bp`'s CLI, TUI, providers, tools, parallel work, autonomous modes, context management, lifecycle hooks, and configuration.

- [Command line](#command-line)
- [The TUI](#the-tui)
- [Models and providers](#models-and-providers)
- [Tools](#tools)
- [Parallel work and other sessions](#parallel-work-and-other-sessions)
- [Running on its own](#running-on-its-own)
- [Context and the prompt cache](#context-and-the-prompt-cache)
- [Memory & Sessions](#memory--sessions)
- [Lifecycle events](#lifecycle-events)
- [Configuration](#configuration)
- [Files and environment](#files-and-environment)

## Command line

```sh
bp                         # interactive TUI in the current directory
bp --worktree [name]       # run in an isolated git worktree under ~/.bp/worktrees/
bp --isolate-agents        # require separate Git worktrees for writable children
bp --max-cost 2.0          # share a $2 estimated budget across the run
bp --reverse               # start in Reverse Mode (docs/REVERSE_MODE_SOP.md)
bp reverse pack status|list [--platform …] [--phase …] [--tag …]   # the playbook pack and local overlays
bp -c                      # continue this directory's latest session
bp --resume <id|keyword>   # a session by id, id prefix or title keyword
bp --model provider/model  # pick the model for this run
bp -p "prompt"             # one prompt headless, final answer on stdout
bp -p "prompt" --json      # JSONL events including a final run_result before agent_end
bp -p "prompt" --timeout 600  # overall task deadline in seconds
bp --rpc                   # JSONL commands on stdin, events on stdout

bp init                    # check and set up: PATH, models, scheduler, MCP; offers to brew-install missing rg, fd, uv, bun, jq, sd, ast-grep, yq, gh, shellcheck
bp config                  # edit ~/.config/bp/config.toml, validated on save
bp prompt <model>          # edit one model's system prompt in $EDITOR
bp models [filter]         # every provider/model on offer
bp sessions [--all] | search "query" | show <id>
bp export <id> --md
bp export <id> --context <name>   # handoff summary for another agent (<name>.md)
bp stats --since 7d
bp mcp [list | enable <name> | disable <name> | remove <name>]
bp cron add "0 9 * * 1-5" --prompt "…" --cwd ~/proj [--model …] [--continue-session] [--worktree] [--max-cost 0.50] [--max-runs 10] [--timeout 1800]
bp cron list | log [id] [--json] | run <id> [--json] | pause <id> | resume <id> | rm <id>
bp scheduler install | uninstall | status | logs
```

In `-p` mode `/goal …`, `/auto …`, `/init`, `/review`, `/features`, and `/skill-name …` work as in the TUI.

## Execution results

Use `bp -p` for a single submission. With `--json`, read the `run_result` event before `agent_end`. It describes the full run, including child delivery and any verification. Plain text mode keeps the model's answer on stdout and returns the same exit code. RPC clients receive this event before `state.message == "settled"`.

| Exit | Status | Meaning |
|---|---|---|
| 0 | `completed` | Model finished, or an independent judge or supervisor accepted the result |
| 0 | `verified` | The verification command exited zero and any additional condition was met |
| 1 | `error`, `doom_loop` | Execution failed |
| 3 | `max_steps`, `max_turns` | Work stopped at a configured limit |
| 4 | `budget_exceeded`, `budget_unknown` | Cap reached or a capped request could not be priced |
| 5 | `needs_input`, `goal_unmet` | Supervisor needs the user, or judge considers the goal impossible |
| 124 | `timeout` | Run deadline expired or the final allowed verification timed out |
| 130 | `aborted` | Interrupted |

The result includes `session_id`, `client_id`, `cwd`, `reason`, `duration_ms`, `turns`, `steps`, `requests`, `usage`, `cost_usd`, `total_cost_usd`, `unpriced_requests`, `subagents`, `worktrees` and the latest `verification` record. `files` and `files_changed` cover parent file changes recorded by snapshots. Changes in independent checkouts are listed separately. Each saved session records the result outside the model context.

Use `--max-cost` to set a USD limit on the current run or RPC session. The ledger counts model usage reported by the parent, children, supervision, verification judges, summaries, titles, side calls and model-backed web tools. It uses each model's configured prices. Already-sent requests may overshoot. A missing price or usage report stops capped runs. Uncapped runs count those requests as unpriced. Raising a numeric limit or disabling the cap allows new work. A new process or session starts a fresh ledger. External API charges, search service fees and incomplete streams without usage may be absent from the estimate.

## The TUI

A running TUI watches the `bp` binary it was started from. When a new build lands there (`cargo build --release`), it notifies you, and once the session is idle it replaces itself with the new build in the same terminal and resumes the conversation.

### Keys

| Key | Action |
|---|---|
| **Enter** | Send; while a turn runs, *steer* into it (seen before the next request; a streaming answer is cut short) |
| **Tab** | Queue a message for after the turn |
| **Esc** | Interrupt, and send pending steers at once |
| **Shift+←** | Pull the last queued message back for editing |
| **Shift+Tab** | Toggle plan mode (read-only) |
| **Ctrl+V** | Attach the image on the clipboard |
| **PgUp/PgDn**, wheel | Scroll the transcript |
| **j / k**, Ctrl+n / Ctrl+p | Move in lists (`j`/`k` where nothing is typed, `Ctrl+n`/`Ctrl+p` everywhere; `g`/`G` first/last) |
| drag | Select transcript text; releasing copies to clipboard (Option-drag for terminal selection) |
| **/** · **@** · **#** | Command menu · file picker · `.bp/features.md` feature picker |

### Commands

The leading slash is optional: a line starting with a command name opens the menu and highlights the command in bold yellow (Esc keeps the line as plain text). Skills still take a leading slash.

| Command | Description |
|---|---|
| `/model [query]` | Pick or fuzzy-switch a model; `models = ["a/x", "b/y"]` in `config.toml` narrows the picker list |
| `/thinking <off\|low\|medium\|high\|max>` | Thinking effort level (persisted with the session) |
| `/status` | Model, mode, context usage, speed, cache hit rate, estimated cost at list prices |
| `/cache` | Prompt Cache X-Ray: hit rate, savings vs. miss cost, and exact byte-level prefix divergence |
| `/budget [usd\|off]` | View, set, or clear the shared estimated USD budget |
| `/reverse [on\|off\|status\|pack]` | Reverse Mode for authorized targets: before the Startup Gate is locked, files are written only under `.bp/reverse/` or a temp dir and bash runs read-only probes; graded evidence and a 3-strike breaker on dynamic hooking; state in `.bp/reverse/state.json`. `on` mid-session adds the `reverse` tool once (one full re-read); see docs/REVERSE_MODE_SOP.md |
| `/compact` | Summarize the conversation to free context |
| `/export [file]` | Save session as Markdown (`bp-<id>.md` by default); works mid-turn |
| `/undo` · `/redo` | Revert or reapply the last turn's file changes |
| `/plan` · `/build` | Read-only planning mode, and back |
| `/sessions` · `/new` · `/resume [query]` | Switch session within this project or across all projects |
| `/rename [title]` | Name the session (or auto-title from the cached prefix when given no argument) |
| `/mcp` | Toggle MCP servers for this session (Space toggles, Enter applies, Esc cancels) |
| `/tui` | Toggle task list, summary, thinking, diffs, and stats (saved to `config.toml`) |
| `/agents` · `/agent <id> [diff\|msg\|stop]` | List agents, inspect one result or diff, steer or stop a child |
| `/side [question]` | Side conversation on this session's cached context (Cmd+; or Esc switches, Ctrl+C closes; alias `/btw`) |
| `/ask <project> <question>` | Ask another live or closed `bp` session |
| `/goal [--verify "<cmd>"] [--verify-timeout 10m] [--max-turns 6] [condition]\|clear` | Work until deterministic verify command and/or evaluator condition passes |
| `/loop [--quiet\|--persist] [--max N] [--after 5m] [interval\|"cron"] <prompt>` | Repeat a prompt on an interval, cron, or self-paced schedule; `--quiet` runs isolated and stays silent on `NO_CHANGE`; `pause`/`resume`/`run`/`stop` manage loops and session `schedule` jobs |
| `/auto [goal\|stop\|add <note>]` | Supervised multi-turn execution; `add` appends standing instructions |
| `/summary [on\|off]` | Toggle the two-line status summary above the input |
| `/ps` · `/kill <id\|all>` | List or stop background terminals |
| `/init [notes]` | Write or improve the project's `AGENTS.md` |
| `/features [all\|check] [notes]` | Maintain `.bp/features.md` index; `check` reports drift without calling the model |
| `/review [notes]` | Have the oracle review uncommitted changes (read-only) |
| `/oracle <question>` | Ask the stronger oracle model for a second opinion |
| `/memory` | Show the current project's memory index |
| `/skill-name [args]` | Run a discovered skill |
| `/clear` · `/help` · `/quit` | Clear display, show help, exit |

### Writing a message

- **Images**: paste a file path or press `Ctrl+V`; `[Image #1]` is inserted at the cursor. On macOS, local Vision OCR extracts text so non-vision models can still read screenshots. Images are copied into `~/.bp/images` scaled to 1568 px on the long edge; once earlier turns exceed 20 images or 8 MB, they are compacted at the start of the next turn.
- **`@path`**: picks a project file and inserts its path (attached directly in `/side` and `/ask`).
- **`#id`**: attaches the matching section from `.bp/features.md` along with drift status.

## Models and providers

Providers are merged at startup (`config.toml` always wins over auto-discovered entries):

| Source | Behavior | Control |
|---|---|---|
| `~/.config/bp/config.toml` `[provider.<name>]` | Explicit provider configuration | — |
| Environment variables | Auto-registers `anthropic`, `openai`, `openrouter`, `deepseek` when `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `OPENROUTER_API_KEY`, or `DEEPSEEK_API_KEY` is set | Set explicit `[provider.<name>]` to override |
| OpenCode logins (opt-in) | Reads OpenCode `auth.json` / console config when enabled | `opencode_import = true` (default `false`) |
| `bp login opencode <name>` | Another of your OpenCode accounts or workspaces (e.g. work and personal), OAuth device login stored in `~/.bp/accounts.json` (`0600`) | `bp logout <name>` |
| CC Switch entries (opt-in) | Reads CC Switch Codex / named Claude entries when enabled | `ccswitch_import = true` (default `false`), `ccswitch_claude = [...]` |
| magpie (opt-in) | Reads the local magpie gateway's `/v1/models` at each start | `magpie_import = true` (default `false`); `MAGPIE_ADDR` moves the gateway |

**Wire protocols** (`api` field):
- `openai-completions` (default): DeepSeek, Kimi, GLM, Qwen, MiniMax, OpenRouter, Ollama, and compatible gateways with per-family thinking/reasoning quirks.
- `openai-responses`: OpenAI Responses API with encrypted reasoning replay and `prompt_cache_key`.
- `anthropic`: Anthropic Messages API with explicit cache breakpoints on system, last tool, and recent user turns, signed thinking replay, and adaptive/budget thinking.

**Model facts & pricing**: bundled in `crates/bp-llm/models.toml` (longest glob wins) and overridable in `~/.config/bp/models.toml`:

```toml
[[model]]
match = "gpt-5*"
context = 272000

[[price]]
match = "my-model*"
input = 1.0
output = 4.0
cache_read = 0.1
```

`bp prompt <model>` opens `~/.config/bp/prompts/<id>.md` in `$EDITOR` (seeded from the built-in template) so you can customize a model's system prompt without rebuilding. `/model` swaps it for the new model's prompt mid-session; a `--system-file` prompt stays.

## Tools

| Tool | Purpose |
|---|---|
| `read`, `write`, `edit` | File I/O; `edit` uses a 9-step fuzzy matcher |
| `apply_patch` | Codex-style atomic multi-file patch envelope (`*** Begin Patch`) for GPT models |
| `bash`, `bash_output`, `kill_shell` | Shell execution and background commands. Waiting costs no turns: a command still running after 2 minutes (and no `timeout` of its own) moves to the background instead of being killed; `run_in_background` with `until_output` (regex) or `until` (check command) returns once a server is ready; a background command's end, or its readiness found later, wakes the session; a foreground `sleep` of 5 s or more, or a `while`/`until` loop polling with `sleep`, is refused; `keep_alive` keeps a tunnel, proxy or dev server up for the session (restarted when it exits or its `until` health check keeps failing, reused when started again, the session told only when it cannot be brought back or its port is held by another process) |
| `grep`, `glob`, `find_file` | In-process ripgrep and fuzzy file search |
| `check`, `test` | Auto-detected toolchain checks/tests (Rust, Go, TS, Python, Swift, Flutter) filtered to errors |
| `web_search`, `web_fetch` | Provider-side web search and cached HTML-to-Markdown fetch |
| `todowrite`, `question`, `skill` | Task list, structured user questions, and `SKILL.md` loading |
| `task`, `task_result` | Parallel background/foreground subagents |
| `schedule`, `schedule_list`, `schedule_cancel` | Per-session wake-ups |
| `locate_project` | Project lookup via `zoxide` |
| `ask_session` | Query another live or closed `bp` session on this machine read-only over its cached context |
| `mcp` + loaded MCP tools | Lazy on-demand stdio & Streamable HTTP MCP servers |

After edits, files are formatted with the project's formatter (`rustfmt`, `gofmt`, `ruff`, `prettier`/`biome`, `dart`, `swift-format`) and LSP diagnostics are returned inline.

## Parallel work and other sessions

- **Built-in subagents**: `explore` (read-only), `general`, `oracle` (stronger model for reviews/hard decisions), and `fork` (inherits parent's cached request prefix). Up to 8 run concurrently.
- **Custom subagents**: drop `<name>.md` with YAML front matter (`description`, optional `model`, `tools`) into `.bp/agents/` or `~/.config/bp/agents/`:

  ```markdown
  ---
  description: Reviews a diff for bugs and missing tests; read-only
  model: anthropic/claude-opus-4-6
  tools: read-only
  ---
  You review code changes. Report concrete defects with file:line, most
  serious first. Do not edit anything.
  ```

- **`/side` (`/btw`)**: opens a side conversation on the cached prefix while the main turn keeps running (`Cmd+;` / `Ctrl+;` toggles, nothing persisted).
- **`/ask <project> <question>`**: queries another live `bp` session over its Unix socket (or loads the project's latest session on disk read-only).

### Isolated subagents

The `task` tool accepts `isolation: "worktree"`. Set the same field in a custom agent's front matter to change that agent's default. Other children use `shared`. The per-task field takes precedence for a new child. Omit it for an existing `task_id`.

To require isolation for all writable children, use `bp --isolate-agents` or set `isolate_agents = true` in config.toml. This overrides a request for a shared checkout. The built-in `explore` and `oracle` agents and read-only custom roles keep their ordinary behavior.

```json
{"description":"Implement parser","subagent_type":"general","prompt":"Implement the parser and run the unit tests.","isolation":"worktree","run_in_background":true}
```

Each isolated child gets a branch under `bp/agent-*` and a checkout under `~/.bp/worktrees/`, preserving the repository-relative working directory. The checkout starts at Git HEAD, without uncommitted parent changes. A repository with a commit is required. File editors reject paths outside the checkout, including move destinations. Shell commands retain normal host access. A worktree is not a security boundary.

A clean checkout is removed. A child with changes or commits keeps its checkout on completion, cancellation or failure. Resuming a retained child reopens that checkout. Resuming a clean child recreates its checkout at the original base. Fork agents retain the existing restriction against resuming a completed fork.

Use `/agent a1` or `task_result` to get the branch, path, starting commit, changed files and possible overlaps. Overlapping paths warrant review even when Git could merge the changes. `/agent a1 diff` or RPC `agent.diff` shows a bounded preview that includes untracked additions without staging them. Review the child changes, integrate the selected changes into the parent and run verification there. bp never merges a child's branch automatically.

With `bp --worktree --resume <id>`, bp copies the visible conversation to a new session rooted in the new checkout. Its tools stay in the new working directory. The source session keeps its history and undo points.

## Running on its own

- **`/goal <condition>`**: a separate evaluator checks after each turn whether the goal is met, not yet met, or impossible.
- **`/auto [goal]`**: a supervisor running on the session's cached prefix writes the next instruction after every turn (up to `auto_max_turns`, default 100), answers agent questions, and survives restarts via `--resume`. `/auto add <note>` injects standing instructions.
- **`/loop [--quiet] [--persist] [--max N] [--after 5m] [interval|"cron"] <prompt>`**: unified session & persistent scheduler. Supports fixed intervals (`5m`, `1h30m`), 5-field cron (`"*/10 * * * *"`, `@hourly`), or self-paced `NEXT: <1m–1h>` runs. `--quiet` runs in an isolated lightweight context and stays silent on `NO_CHANGE` (no transcript bloat), alerting only when something changes. Active loops checkpoint into the session file for `--resume`, auto-pause on Esc or 3 consecutive errors, and show live countdowns in the status bar. Manage with `/loop pause|resume|run|stop [id]`.
- **`bp cron` & `bp scheduler`**: persistent scheduled prompts in `~/.bp/jobs.json` (`launchd` on macOS, or `bp scheduler run` via systemd/cron on Linux; active sessions also execute their own due `schedule` jobs in-process without needing a daemon). Supports `--worktree` (isolated git worktree per run) and `--max-cost <usd>` (estimated per-run budget).

A live TUI receives a scheduled run on its own runner queue. The scheduler waits for a terminal result. If the connection breaks after dispatch, it records the failure without submitting the same prompt again. Worktree jobs always run in a separate process. `bp cron run <id> --json` emits a single run record and propagates the task exit code. `bp cron log [id] --json` prints one record per line, including the nested result when available. The scheduler deadline defaults to 1,800 seconds per run.

## Context and the prompt cache

- **Degeneration guard**: detects repetitive reasoning/output loops mid-stream and resamples automatically.
- **Compaction**: triggers at 80% of the context window (configurable via `[compaction] threshold`). Summarizes in place on the cached prefix first; falls back to text summarization only on provider overflow.
- **Idle compaction**: in the TUI, compacts sessions ≥200k tokens after 30 idle minutes while the cache is still warm (disabled automatically for models with long-lived caches such as DeepSeek).
- **Cache-miss visibility**: alerts when a request ≥20k tokens gets <50% cache read hit rate with probable cause and extra cost.
- **`BP_DUMP_DIR=<dir>`**: dumps exact outgoing request JSON bodies for diffing cache misses.

## Memory & Sessions

- **Memory**: per-project Markdown facts under `~/.bp/memory/<project>/` indexed in `MEMORY.md` and injected once at session start.
- **Sessions**: JSONL trees under `~/.bp/sessions/<project>/` indexed in SQLite/FTS5 (`~/.bp/index.db`). Interactive sessions listen on private Unix sockets (`0700` dir, `0600` socket, `peer_cred` UID check).

## Lifecycle events

Configure `[hooks]` in `config.toml` or set `BP_LIFECYCLE_COMMAND` (a JSON argv array prefix; the event name is appended). Each invocation receives a JSON payload on stdin (`session_id`, `cwd`, `event`, `state`, `turn_id`, `tool`, `message`, `timestamp`, `t`):

| Event | When |
|---|---|
| `SessionStart`, `SessionEnd` | Session opens / closes (flushed before exit) |
| `UserPromptSubmit` | User message starts a turn |
| `PreToolUse` | Tool runs (rate-limited to every 2 s) |
| `Waiting` | Agent waits on `question` |
| `Stop`, `Error` | Turn ends / fails (`Stop` includes `last_assistant_message` and `tools_used`) |
| `AutoStart`, `AutoCheck`, `AutoStep`, `AutoPause`, `AutoStop` | `/goal` and `/auto` lifecycle transitions |

## Configuration

`~/.config/bp/config.toml` (project `.bp/config.toml` overrides field by field):

| Key | Default | Meaning |
|---|---|---|
| `model` | auto from env | Default `provider/model` |
| `small_model` | session model | Titles, `/goal` checks, fallback compaction |
| `thinking` | per model | `off`, `low`, `medium`, `high`, `max` |
| `auto_max_turns` | `100` | Turn cap for `/auto` |
| `isolate_agents` | `false` | Require independent Git worktrees for writable task agents |
| `search_model` / `oracle_model` | auto-picked | Model for `web_search`/`web_fetch` / `oracle` |
| `memory` | `true` | Per-project persistent memory |
| `mcp_all_on` | `false` | Make all configured MCP servers available in new sessions |
| `max_steps` | unlimited | Step cap per turn |
| `instant_interrupt` | `true` | Steer preempts streaming answer immediately |
| `doom_loop_threshold` | `3` | Identical tool calls before blocking |
| `skills` / `format` / `summary` | `true` | Skill discovery / post-edit formatting / two-line summary |
| `image_ocr` | `true` (macOS) | Send local Vision OCR text with attached images |
| `opencode_import` | `false` | Opt-in import of OpenCode logins (`bp init` offers it when it finds one) |
| `ccswitch_import` | `false` | Opt-in import of CC Switch Codex entries (`bp init` offers it, with the Claude entries) |
| `ccswitch_claude` | `[]` | Named CC Switch Claude entries to import (when `ccswitch_import = true`) |
| `magpie_import` | `false` | Opt-in: magpie's gateway models as `magpie` (chat), `magpie-responses`, `magpie-anthropic`, each on the API magpie passes it through on (`bp init` offers it) |
| `[tui]` | all `true` | `todos`, `thinking`, `diffs`, `stats` |
| `[provider.<name>]` | — | `api`, `base_url`, `api_key` / `api_key_env`, `models`, `headers`, `compat`, `codex_client` (send the Codex CLI's headers on Responses, for a relay that takes only Codex; default off, on for CC Switch's Codex entries) |
| `[mcp.<name>]` | — | `command` or `url`, `env`, `headers`, `enabled`, `lazy`, `description`, `call_timeout_secs` (default 300) |
| `[compaction]` | — | `auto`, `threshold` (`0.8`), `prune` (`false`), `reserved`, `idle_minutes` (`30`), `idle_min_tokens` (`200000`) |
| `[lsp]` | — | `enabled` (`true`), `idle_shutdown_secs` (`600`) |
| `[profile]` | detected | Override `check` and `test` commands |
| `[hooks]` | — | `EventName = ["cmd", "arg"]` |

## Files and environment

| Path | Contents |
|---|---|
| `~/.config/bp/` | `config.toml`, `models.toml`, `prompts/`, `agents/`, `skills/`, `auto-prompt.md` |
| `~/.bp/sessions/`, `index.db` | JSONL session trees and SQLite/FTS5 index |
| `~/.bp/memory/` | Per-project memory |
| `~/.bp/cache/` | Cached model lists |
| `~/.bp/accounts.json` | OAuth tokens from `bp login` (`0600`) |
| `~/.bp/jobs.json`, `jobs.log` | Scheduled jobs and run logs |
| `~/.bp/logs/`, `run/`, `tmp/` | Logs, session sockets, screenshots and background terminal logs |

| Variable | Purpose |
|---|---|
| `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `OPENROUTER_API_KEY`, `DEEPSEEK_API_KEY` | Zero-config provider activation |
| `BP_HOME` / `BP_CONFIG_DIR` | Redirect state (`~/.bp`) / config (`~/.config/bp`) |
| `BP_LOG` | Tracing log filter (default `bp=info,warn`) |
| `BP_DUMP_DIR` | Dump every outgoing request JSON body |
| `BP_DEBUG_KEYS=1` | Log raw terminal key events to `~/.bp/logs/keys.log` |
| `BP_LIFECYCLE_COMMAND` | JSON argv prefix for external lifecycle hooks |
| `VISUAL`, `EDITOR` | Editor for `bp config` and `bp prompt` |

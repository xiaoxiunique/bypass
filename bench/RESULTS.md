# Bench results

## 2026-12-10: bp against each vendor's own agent, on the same model

bp `04e9818` (the agent itself; later commits change setup and provider import, not a run); Apple M4, 16 GB, macOS 26.1. The CLI tools the prompt names (rg, fd, uv, bun, jq, sd, ast-grep, yq, gh, shellcheck) were installed, for every agent alike.

### Method

- **Tasks**: the 17 original tasks (Python, Rust, TypeScript, Go, Swift, Flutter) and 5 harder ones that need reading several files and are checked by hidden tests the agent never sees (`py-dst-report`, `py-lru-ttl`, `rs-config-layers`, `go-worker-pool`, `ts-event-bus`). `bench/reference.sh` proves every task solvable and every verifier sound.
- **Same model in each pair**: bp and Claude Code on Claude Sonnet 5.5, bp and Codex on GPT 6.1 Sol, bp and OpenCode on DeepSeek v4.1 Flash. bp, Claude Code and Codex went through the same local gateway; bp and OpenCode through the same OpenCode Go endpoint. Each agent ran at its own default effort.
- **Clean profiles**: every agent ran from a profile built for the run (`bench/run.py`, `profiles`) with only the auth and provider it needs: none of the author's instructions (`CLAUDE.md`, `AGENTS.md`, `GEMINI.md`), plugins, hooks, skills or MCP servers, which add thousands of tokens to every request.
- **Runs**: 3 per task and agent, the pair's runs interleaved, 4 at a time. Every run gets a fresh git copy of the task.
- **Measured**: pass is the task's `verify.sh`. Time is wall clock. Tokens come from each agent's JSON events: input counts every input token, cached or not; uncached is input minus cache reads (so cache writes count as uncached); output includes reasoning, counted once (bp's and Codex's reasoning counts are part of their output count; OpenCode's and agy's are not). Memory is the peak RSS, sampled every 200 ms, of the agent's own processes (those running files from its install directory); the task's toolchain (cargo, flutter, …) is not counted. bp starts language servers for diagnostics, which the others do not: they are measured apart, below.
- Medians over the runs; `bench/summary.py` prints the per-agent tables from `bench/results/*.json`.

### Claude Sonnet 5.5

| agent | pass | median time / task | input tokens / task | uncached input / task | output tokens / task | agent memory (RSS) |
|---|---:|---:|---:|---:|---:|---:|
| *17 original tasks* | | | | | | |
| bp | 51 / 51 | **14.8 s** | **38k** | **4.0k** | **0.56k** | **17 MB** |
| Claude Code 2.1.310 | 51 / 51 | 19.4 s | 54k | 7.5k | 0.81k | 206 MB |
| *5 harder tasks* | | | | | | |
| bp | 15 / 15 | **31.6 s** | **57k** | **7.0k** | 2.94k | **17 MB** |
| Claude Code 2.1.310 | 15 / 15 | 33.6 s | 72k | 9.5k | **2.93k** | 224 MB |

### GPT 6.1 Sol

| agent | pass | median time / task | input tokens / task | uncached input / task | output tokens / task | agent memory (RSS) |
|---|---:|---:|---:|---:|---:|---:|
| *17 original tasks* | | | | | | |
| bp | 51 / 51 | **31.5 s** | **38k** | **2.9k** | 0.41k | **17 MB** |
| Codex 0.156.1 | 51 / 51 | 34.5 s | 60k | 4.5k | **0.40k** | 140 MB |
| *5 harder tasks* | | | | | | |
| bp | 15 / 15 | **64.5 s** | **44k** | **3.8k** | **2.39k** | **18 MB** |
| Codex 0.156.1 | 15 / 15 | 68.2 s | 65k | 6.1k | 2.48k | 141 MB |

### DeepSeek v4.1 Flash

| agent | pass | median time / task | input tokens / task | uncached input / task | output tokens / task | agent memory (RSS) |
|---|---:|---:|---:|---:|---:|---:|
| *17 original tasks* | | | | | | |
| bp | 51 / 51 | **14.7 s** | **36k** | **9.4k** | **0.53k** | **21 MB** |
| OpenCode 1.19.4 | 51 / 51 | 20.7 s | 60k | 11.5k | 0.57k | 623 MB |
| *5 harder tasks* | | | | | | |
| bp | 15 / 15 | **50.4 s** | **63k** | **12.1k** | **4.72k** | **21 MB** |
| OpenCode 1.19.4 | 15 / 15 | 60.5 s | 97k | 16.4k | 4.94k | 640 MB |

bp's language servers, peak RSS on top of the above, in the runs that started one: Rust (rust-analyzer) median 490 MB, Flutter (Dart) 227 MB, Swift (sourcekit-lsp) 44 MB; Python, Go and TypeScript started none here.

### Before any work: install size, startup, idle memory

`bench/resources.py`, nothing sent to a model. Startup is `--version`, median of 10. Idle memory is the agent's RSS 8 s after starting its interactive UI in an empty git repository, median of 3.

| agent | install size | startup | idle memory |
|---|---:|---:|---:|
| bp 0.1.0 | **18 MB** | **4 ms** | **13 MB** |
| Claude Code 2.1.310 | 261 MB | 9 ms | 138 MB |
| Codex 0.156.1 | 312 MB | 34 ms | 77 MB |
| agy 1.5.27 | 254 MB | 62 ms | 185 MB |
| OpenCode 1.19.4 | 173 MB | 204 ms | 516 MB |

### agy

agy (Antigravity CLI 1.5.27) ran on Claude Sonnet 5.5 too, but only in an earlier round with an older bp: its quota for third-party models ran out in the third run. Of its 53 valid runs it passed 51 (both failures: `rs-config-layers` let unrelated environment variables into the config), median 20.8 s a task, 61k input and 0.91k output tokens, 208 MB. Claude Code in the same round: 66 of 66, 20.2 s, 54k, 0.88k, 213 MB.

### Where bp does not win

- **Output tokens, two rows**: on Claude's harder tasks 2.94k against Claude Code's 2.93k, and on GPT's original tasks 0.41k against Codex's 0.40k; ties, in effect, but not wins.
- Every agent passed every task it ran, agy apart: this set does not separate them on correctness.

### What changed since 2026-12-09

The runner counted bp's and Codex's reasoning tokens twice (their output count already holds them), so the 12-09 output column overstates both. bp itself: paths relative to the working directory (every read and edit wrote the full temporary path), the TypeScript check no longer runs the unrelated `tsc` package, search goes to `rg` when it is installed, and the verify rule checks what the task asks and stops there.

## 2026-12-09: bp against each vendor's own agent, on the same model (superseded)

Superseded by the round above; its output-token column counts bp's and Codex's reasoning twice.

bp `2115b29` (Claude and GPT) and `fcf2559` (DeepSeek); Apple M4, 16 GB, macOS 26.1.

### Method

- **Tasks**: the 17 original tasks (Python, Rust, TypeScript, Go, Swift, Flutter) and 5 harder ones that need reading several files and are checked by hidden tests the agent never sees (`py-dst-report`, `py-lru-ttl`, `rs-config-layers`, `go-worker-pool`, `ts-event-bus`). `bench/reference.sh` proves every task solvable and every verifier sound.
- **Same model in each pair**: bp and Claude Code on Claude Sonnet 5.5, bp and Codex on GPT 6.1 Sol, bp and OpenCode on DeepSeek v4.1 Flash. bp, Claude Code and Codex went through the same local gateway; bp and OpenCode through the same OpenCode Go endpoint. Each agent ran at its own default effort.
- **Clean profiles**: every agent ran from a profile built for the run (`bench/run.py`, `profiles`) with only the auth and provider it needs: none of the author's instructions (`CLAUDE.md`, `AGENTS.md`, `GEMINI.md`), plugins, hooks, skills or MCP servers, which add thousands of tokens to every request.
- **Runs**: 3 per task and agent, the pair's runs interleaved, 4 at a time. Every run gets a fresh git copy of the task.
- **Measured**: pass is the task's `verify.sh`. Time is wall clock. Tokens come from each agent's JSON events: input counts every input token, cached or not; uncached is input minus cache reads (so cache writes count as uncached); output includes reasoning. Memory is the peak RSS, sampled every 200 ms, of the agent's own processes (those running files from its install directory); the task's toolchain (cargo, flutter, …) is not counted. bp starts language servers for diagnostics, which the others do not: they are measured apart, below.
- Medians over the runs; `bench/summary.py` prints the per-agent tables from `bench/results/*.json`.

### Claude Sonnet 5.5

| agent | pass | median time / task | input tokens / task | uncached input / task | output tokens / task | agent memory (RSS) |
|---|---:|---:|---:|---:|---:|---:|
| *17 original tasks* | | | | | | |
| bp | 51 / 51 | **15.0 s** | **38k** | **3.9k** | **0.81k** | **17 MB** |
| Claude Code 2.1.310 | 51 / 51 | 18.4 s | 54k | 7.5k | 0.84k | 206 MB |
| *5 harder tasks* | | | | | | |
| bp | 15 / 15 | **35.1 s** | **57k** | **6.6k** | 3.70k | **17 MB** |
| Claude Code 2.1.310 | 15 / 15 | 35.8 s | 74k | 9.7k | **3.14k** | 220 MB |

### GPT 6.1 Sol

| agent | pass | median time / task | input tokens / task | uncached input / task | output tokens / task | agent memory (RSS) |
|---|---:|---:|---:|---:|---:|---:|
| *17 original tasks* | | | | | | |
| bp | 51 / 51 | 30.0 s | **38k** | **3.8k** | 0.53k | **17 MB** |
| Codex 0.156.1 | 51 / 51 | **29.9 s** | 60k | 4.6k | **0.44k** | 140 MB |
| *5 harder tasks* | | | | | | |
| bp | 15 / 15 | 70.3 s | **44k** | 6.8k | 2.76k | **17 MB** |
| Codex 0.156.1 | 15 / 15 | **68.8 s** | 77k | **6.4k** | **2.52k** | 140 MB |

### DeepSeek v4.1 Flash

| agent | pass | median time / task | input tokens / task | uncached input / task | output tokens / task | agent memory (RSS) |
|---|---:|---:|---:|---:|---:|---:|
| *17 original tasks* | | | | | | |
| bp | 51 / 51 | **22.1 s** | **43k** | **9.2k** | 0.96k | **21 MB** |
| OpenCode 1.19.4 | 51 / 51 | 24.2 s | 61k | 11.5k | **0.63k** | 622 MB |
| *5 harder tasks* | | | | | | |
| bp | 15 / 15 | **50.9 s** | **53k** | **11.1k** | 5.51k | **21 MB** |
| OpenCode 1.19.4 | 15 / 15 | 65.2 s | 79k | 17.2k | **4.84k** | 620 MB |

bp's language servers, peak RSS on top of the above, in the runs that started one: Rust (rust-analyzer) median 479 MB, Flutter (Dart) 243 MB, Swift (sourcekit-lsp) 51 MB; Python, Go and TypeScript started none here.

### Before any work: install size, startup, idle memory

`bench/resources.py`, nothing sent to a model. Startup is `--version`, median of 10. Idle memory is the agent's RSS 8 s after starting its interactive UI in an empty git repository, median of 3.

| agent | install size | startup | idle memory |
|---|---:|---:|---:|
| bp 0.1.0 | **18 MB** | **4 ms** | **13 MB** |
| Claude Code 2.1.310 | 261 MB | 9 ms | 141 MB |
| Codex 0.156.1 | 312 MB | 39 ms | 122 MB |
| agy 1.5.27 | 254 MB | 94 ms | 121 MB |
| OpenCode 1.19.4 | 173 MB | 232 ms | 529 MB |

### agy

agy (Antigravity CLI 1.5.27) ran on Claude Sonnet 5.5 too, but only in an earlier round with an older bp: its quota for third-party models ran out in the third run. Of its 53 valid runs it passed 51 (both failures: `rs-config-layers` let unrelated environment variables into the config), median 20.8 s a task, 61k input and 0.91k output tokens, 208 MB. Claude Code in the same round: 66 of 66, 20.2 s, 54k, 0.88k, 213 MB.

### Where bp does not win

- **Output tokens**: bp writes more in five of the six rows, its reports and checks being longer (+10% to +52%). Only on Claude's original tasks does it write less.
- **GPT 6.1 Sol time**: within 2% of Codex (30.0 s against 29.9 s, 70.3 s against 68.8 s), and Codex uses 0.4k fewer uncached tokens on the harder tasks.
- Every agent passed every task it ran, agy apart: this set does not separate them on correctness.

## 2026-10-11 — deepseek-v4.1-flash (superseded)

17 tasks (Python 4, Rust 3, TypeScript 3, Go 3, Swift 2, Flutter 2) × 3 runs. Superseded by the round above: OpenCode ran with the author's own configuration (MCP servers, instructions), which inflated its tokens, and memory was phys_footprint, not RSS.

| agent | pass | median time | peak memory | tokens per task (input incl. cache) |
|---|---|---|---|---|
| **bp** | **51 / 51** | **23.9 s** | **6.7 MB** | ~55k |
| OpenCode 1.18.35 (first 10 tasks) | 30 / 30 | 79.8 s | 690 MB | ~339k |
| OpenCode 1.18.35 (7 Go/Swift/Flutter tasks) | 21 / 21 | 51.5 s | 593 MB | ~339k |

bp by language: Python 12/12 (20 s), Rust 9/9 (37 s), TypeScript 9/9
(25 s), Go 9/9 (17 s), Swift 6/6 (26 s), Flutter 6/6 (34 s) — median
time per task in parentheses.

## 2026-10-11 — deepseek-v4-pro-0813 (another model)

| agent | pass | median time | peak memory |
|---|---|---|---|
| bp | 17 / 17 | 32.1 s | 6.9 MB |

## Notes

- Both agents pass every task, so this set does not separate them on
  correctness; it does on time, memory and tokens. Harder tasks are
  needed to compare "smartness".
- Earlier runs are void: `opencode run` takes its root from `$PWD`, and
  an inherited PWD let it edit the task sources; rebuilding bp mid-run
  made runs exit 127. Both are fixed in `run.py`.

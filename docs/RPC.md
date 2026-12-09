# JSONL RPC Protocol (`bp --rpc`)

`bp --rpc` turns `bp` into a model-agnostic headless coding agent runtime (under 20 MB of RAM) controlled over newline-delimited JSON on stdin/stdout. Any external host (IDE plugin, CI bot, terminal multiplexer, Slack/Discord bot, or custom orchestrator) can embed `bp` without SDK lock-in.

## Startup

Launch with optional flags (`--cwd`, `--model`, `--resume`, `--max-cost`, `--worktree`):

```sh
bp --rpc --cwd /path/to/repo --max-cost 2.0
```

The very first line emitted on stdout is always `session_info`, giving the host the `session_id` needed to `--resume` after a crash or restart:

```json
{"type":"session_info","session_id":"0194..."}
```

## Commands (stdin → `bp`)

Send one JSON object per line. Every command carries an optional `id` echoed in the matching `response` line.

| `type` | Fields | Behavior |
|---|---|---|
| `prompt` | `message` (string), `images` (optional `[[path, mime], ...]`) | Starts a turn if idle; atomically **steers** into the running turn if busy (`steered: true/false`). |
| `steer` | `message` | Steers into an active turn (fails with `NoActiveTurn` if idle). |
| `queue` | `message` | Queues a message to run as its own turn after the current turn ends. |
| `queue_list` | — | Returns pending `steers`, `rejected`, and `queued` items. |
| `queue_remove` | `client_id` | Removes one pending item by `client_id`. |
| `abort` | — | Interrupts the active turn and any running tool/question. |
| `answer` | `question_id`, `answers` (`string[][]`) | Answers a pending `question` tool call. |
| `dismiss` | `question_id` | Dismisses a pending `question` tool call without answering. |
| `set_model` | `model` (`"<provider>/<model>"`) | Switches the session's model. |
| `get_model` | — | Returns current `model` and effective `thinking` level. |
| `set_thinking` | `level` (`off\|low\|medium\|high\|max`) | Sets thinking effort. |
| `compact` | — | Runs in-place cached compaction. |
| `undo` / `redo` | — | Reverts or reapplies the last turn's file changes. |
| `get_state` | — | Returns `session_id`, `running`, `state`, `model`, `messages`, `cwd`. |

### Response Envelope (stdout)

```json
{"type":"response","id":1,"command":"prompt","success":true,"data":{"client_id":"..."}}
```

On error:

```json
{"type":"response","id":2,"command":"answer","success":false,"error":"no pending question q1"}
```

## Events (stdout)

Every `AgentEvent` is streamed as a JSON line interleaved cleanly by a single stdout writer:

- `turn_start` / `turn_end` — turn lifecycle, token `usage`, step count, `duration_ms`.
- `message_start` / `message_update` (`delta.kind`: `text`, `thinking`, `tool_call`) / `message_end`.
- `tool_execution_start` / `tool_execution_end` — tool name, arguments, output, `is_error`, `duration_ms`.
- `question` (`id`, `questions`) / `question_answered` — host responds via `answer` or `dismiss`.
- `state` (`running`, `waiting`, `idle`, `failed`) — `{"type":"state","state":"idle","message":"settled"}` signals the turn and all pending work are completely done.
- `compaction_start` / `compaction_end` — token counts before/after and summary.
- `notice` / `error` — cache-miss alerts, budget cap notices, errors.

## Shutdown

Closing stdin cleanly exits `bp --rpc`: any pending `question` is dismissed and aborted so shutdown never deadlocks, and all background terminals, subagents, MCP servers, and LSP servers are shut down before exit.

## Examples

- Python (zero dependencies): [examples/rpc/python_client.py](../examples/rpc/python_client.py)
- TypeScript / Bun / Node (zero dependencies): [examples/rpc/ts_client.ts](../examples/rpc/ts_client.ts)

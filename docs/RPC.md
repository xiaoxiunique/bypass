# JSONL RPC protocol v2

Start a local worker with `bp --rpc --cwd /path/to/repo --max-cost 2.0`. The host controls one active session over stdin and stdout. Pass `--resume <id>` to reopen a saved conversation, or `--worktree` to run in a fresh Git checkout.

## Connecting

Keep stdin open. Read stdout continuously, one JSON object per line. The first event is `session_info`. It includes the session id, working directory, model, protocol version, supported command names and a stream id. New fields are additive. Clients should ignore unknown fields and events.

The first line has this shape, with the command list shortened here.

```json
{"type":"session_info","protocol_version":2,"session_id":"0194...","stream_id":"0195...","seq":1,"cwd":"/repo","model":"provider/model","commands":["prompt","get_state"]}
```

Give each request a distinct `id`. Responses echo it. Event ids such as a tool call id are independent. These commands can be sent one at a time.

```jsonl
{"id":1,"type":"capabilities"}
{"id":2,"type":"budget.set","limit_usd":2.5}
{"id":3,"type":"goal.start","verify":"cargo test","verify_timeout_secs":600,"max_turns":6,"timeout_secs":1800,"client_id":"fix-tests"}
{"id":4,"type":"state.snapshot"}
```

A successful response to a prompt or goal acknowledges submission. Wait for `run_result` to learn the outcome and `state` with `message:"settled"` before switching sessions. A single submission can produce multiple `turn_end` and intermediate idle events.

```jsonl
{"type":"response","id":3,"command":"goal.start","success":true,"data":{"client_id":"fix-tests","steered":false}}
{"type":"response","id":5,"command":"answer","success":false,"error":"no pending question q1"}
```

## Commands

### Messages and questions

| Type | Fields and behavior |
|---|---|
| `prompt`, `turn.start` | Send `message`, optionally `client_id`, `images` and positive integer `timeout_secs`. Starts work when idle. During an active model turn it steers, returning `steered:true` if accepted. A steer does not change the run deadline. Between turns, requests that cannot steer are handled after the current operation. |
| `steer` | Same message fields. Fails with `NoActiveTurn` when idle. |
| `queue`, `follow_up` | Same message fields. Enqueue a separate turn. When idle, the queue waits for the next prompt. |
| `queue_list` | Return `steers`, `rejected`, `queued`. |
| `queue_remove` | Remove the item named by `client_id`. |
| `queue_pop_last` | Pull back the newest queued or rejected item. |
| `abort`, `turn.cancel` | Cancel the active run, including the verifier and outstanding children. An interrupted pursuit can be rechecked with `goal.resume`. |
| `answer` | Supply `question_id` and `answers` as an array of arrays of labels. |
| `dismiss` | Dismiss `question_id`. |

Images can be paths, pairs of path and explicit image MIME type, or a mixture. Paths must exist on the worker's host.

```json
{"id":6,"type":"prompt","message":"Compare these screens","images":["/tmp/a.jpg",["/tmp/b","image/png"]]}
```

A prompt is plain model input. Use a typed goal command to start automated verification. Verification executes a shell command with the worker's permissions. Accept RPC commands only from trusted clients.

### State, sessions and configuration

| Type | Fields and behavior |
|---|---|
| `capabilities` | Return `protocol_version` and the supported `commands`. |
| `get_state` | Return session and stream ids, `latest_seq`, working directory, model, thinking, `state`, `running`, message count (`messages` and `message_count`), goal and budget. |
| `state.snapshot` | Include the latest published context as `history`, pending inputs, open questions, subagents, recovered inputs and the last run result. In-flight text deltas may not yet be in history. |
| `events.replay` | Send `stream_id` and `after_seq` to request later events. See recovery below. |
| `get_messages` | Get the agent's current message array between operations. |
| `session.list` | List saved conversations in the project. `all:true` includes other projects. `limit` defaults to 50, maximum 500. |
| `session.fork` | Copy the active conversation into a new saved session, optionally setting `title`. Returns `session_id` and `forked_from`. The active session stays selected. The new session has its own history, without pending actions, undo records or goals. |
| `session.resume` | Switch to a saved `session_id` or unique prefix while idle. Switching emits a new `session_info` and starts a fresh budget and stream. `--worktree` pins the checkout. `--no-session` disables saving and switching. |
| `get_model`, `set_model` | Read the current model and effective thinking, or supply `model` as `provider/model`. |
| `set_thinking` | Supply `level` as `off`, `low`, `medium`, `high` or `max`. |
| `compact`, `session.compact` | Summarize in place. Returns `tokens_before`, `tokens_after`, or an error for a short conversation. |

### Autonomous tasks and children

| Type | Fields and behavior |
|---|---|
| `goal.start` | Send a `condition` and/or `verify` command. Set `mode:"auto"` with a condition for supervision, including answering questions unless the client answers first. Optional `max_turns`, `verify_timeout_secs` (default 180), `timeout_secs` (overall), `client_id`. Verification is available in goal mode. |
| `goal.status` | Read the current condition, checks, limits, turn count and paused state. |
| `goal.stop` | Cancel and discard the active or paused goal. |
| `goal.resume` | Recheck a paused or restored goal before starting more work. Optional `timeout_secs`. Reopening a session does not automatically run a saved shell command. |
| `budget.get`, `budget.set` | Get the shared estimate or supply a positive `limit_usd`, or `null` to turn the cap off. |
| `agent.list` | Current session's children, including live status, activity, child session ids and worktree metadata. |
| `agent.steer` | Send `message` to a running `agent_id`. |
| `agent.stop` | Stop a queued or running `agent_id`. |
| `agent.result` | Inspect `agent_id` without consuming the parent's notification. Returns `agent` and `result`. |
| `agent.diff` | Preview a finished isolated `agent_id` against its starting commit, including new non-ignored files. Returns `diff`, `truncated`, `worktree`. Limited to 512 KiB and 100 untracked files. Leaves both indexes alone. |

### Reviewing changes

| Type | Fields and behavior |
|---|---|
| `diff.list` | Return snapshot-backed changes since compaction, oldest first. Each has `index`, `before`, `after`, and root-relative `files`. |
| `diff.show` | Show a unified patch for `index` (default latest). |
| `diff.restore` | Supply `files` from the latest change. Optionally pass its `index` and `after` tree id to reject stale requests. Keeps the conversation and refuses to overwrite later edits. |
| `undo`, `redo` | Revert or reapply the latest change together with its conversation. Return the affected files. |

Session switches and new goals require an idle session. Exclusive commands such as compaction and file restoration wait for current work. A forked conversation shares files with its source. To isolate files, start a worktree.

## Events and recovery

- `turn_start` and `turn_end` identify the model turn. `message_update` carries text, thinking or tool call deltas.
- `tool_execution_start`, `tool_execution_update` and `tool_execution_end` carry tool calls and their results. `question` and `question_answered` identify requests for user input.
- `subagent` carries the current `agent` view. `auto` carries the supervisor phase. Compaction, retries, notices and errors also stream as events.
- `run_result` includes status, exit code, reason, verification evidence, cost, usage, snapshot paths and child worktrees. See [execution results](USAGE.md#execution-results). The RPC process can serve more requests after a failed run.

Events have increasing `seq` values within their stream. Responses have no sequence number. Keep the latest applied sequence with the stream id. The replay buffer holds up to 1,024 events and 4 MiB of serialized payloads per stream. A replay response includes `oldest_seq`, `latest_seq`, `gap`, and `events`. Replayed events retain their original sequence numbers.

```json
{"id":7,"type":"events.replay","stream_id":"0195...","after_seq":27}
```

On `events_lost`, `gap:true`, restart or a stream id change, fetch `state.snapshot` and use its new cursor. For a process restart, first run `bp --rpc --resume <session_id>`. Saved history and the latest run record survive. The replay window and live child handles are process-local. Review `recovered_inputs` before resending outstanding work.

Close stdin to finish accepted work and shut down. A pending question is cancelled on EOF. Send `turn.cancel` first for immediate interruption. The per-session Unix socket is a smaller TUI control interface. Its external prompts queue while busy.

## Clients

The [Python](../examples/rpc/python_client.py) and [TypeScript](../examples/rpc/ts_client.ts) examples stream output and propagate the task's exit code.

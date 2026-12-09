# Features

## cli-entry
The `bp` command line: picks TUI, `-p`, `--rpc` or a subcommand (`models`, `sessions`, `export`, `stats`, `mcp`, `cron`, `scheduler`, `init`, `config`, `login`).
- files: crates/bp-cli/src/main.rs
- entry: `main` (crates/bp-cli/src/main.rs:310), `Cli` (crates/bp-cli/src/main.rs:171), `Cmd` (crates/bp-cli/src/main.rs:26), `run` (crates/bp-cli/src/main.rs:456), `subcommand` (crates/bp-cli/src/main.rs:358), `run_cmd` (crates/bp-cli/src/main.rs:258), `init_logging` (crates/bp-cli/src/main.rs:289)
- tests: none
- notes: argv0 `timeout` runs the shim before clap. A new `Cmd` variant must be handled in both `subcommand` and `run_cmd` (the latter has `unreachable!` arms). Logs in `~/.bp/logs/bp-<date>.log`, filtered by `BP_LOG`.

## agent-setup
Builds the agent the same way for every mode: model, thinking, session (new/continue/resume), system prompt, tools, hooks, MCP, LSP, proxy pool, snapshots.
- files: crates/bp-cli/src/setup.rs
- entry: `build` (crates/bp-cli/src/setup.rs:118), `SetupOptions` (crates/bp-cli/src/setup.rs:17), `Built` (crates/bp-cli/src/setup.rs:36), `resume_path` (crates/bp-cli/src/setup.rs:92), `DateNote` (crates/bp-cli/src/setup.rs:72)
- tests: none
- notes: A resumed session reuses its stored system prompt byte for byte; a day change is a `DateNote` at the request tail, not a prompt edit. `read_only` (closed `/ask`) writes nothing and starts no MCP, hooks or snapshots.

## subagents
Child agents for the `task` tool (explore, general, fork, oracle), each in its own `task:<parent>` session.
- files: crates/bp-cli/src/child.rs, crates/bp-tools/src/agents.rs, crates/bp-tools/src/fleet.rs, crates/bp-tools/desc/task.txt, crates/bp-tools/prompts/explore.txt
- entry: `Children` (crates/bp-cli/src/child.rs:21), `Children::run` (crates/bp-cli/src/child.rs:174), `Children::tools_for` (crates/bp-cli/src/child.rs:115), `pick_oracle` (crates/bp-cli/src/child.rs:52), `TaskTool` (crates/bp-tools/src/agents.rs:117), `TaskResultTool` (crates/bp-tools/src/agents.rs:196), `Fleet` (crates/bp-tools/src/fleet.rs:109), `Fleet::launch` (crates/bp-tools/src/fleet.rs:185), `Fleet::dispatch` (crates/bp-tools/src/fleet.rs:420)
- tests: crates/bp-cli/src/child.rs (`child_tools_follow_the_model_used_for_the_child`), crates/bp-tools/src/fleet.rs (`a_batch_is_reported_once_when_all_are_done`, `the_gate_queues_and_stop_reports_honestly`)
- notes: A fork starts from the parent's `parent_sent` and cannot be resumed. Up to 8 run at once; children cannot start children (keeps the gate deadlock-free). Launches within 3 s form a batch, reported when all finish. `TaskTool`'s description comes from `kinds()` and is part of the cached prefix. Children cap at 60 steps.

## print-mode
`bp -p "prompt" [--json]`: one prompt headless, printing the answer or every event as JSON lines.
- files: crates/bp-cli/src/main.rs
- entry: `print_mode` (crates/bp-cli/src/main.rs:519)
- tests: none
- notes: Expands `/init`, `/review`, `/features`, skills; `/goal` and `/auto` drive `goal::pursue`. `sched::run_job` parses the `--json` output. Exit codes: 0 stop/max steps, 130 aborted, 1 otherwise.

## rpc-mode
`bp --rpc`: JSONL commands on stdin (prompt, steer, queue…, abort, get_state, set_model…), responses and events on stdout.
- files: crates/bp-cli/src/rpc.rs
- entry: `serve` (crates/bp-cli/src/rpc.rs:126), `handle_cmd` (crates/bp-cli/src/rpc.rs:49), `agent_call` (crates/bp-cli/src/rpc.rs:104)
- tests: crates/bp-cli/src/rpc.rs (`prompt_then_steer_over_rpc`, `steer_when_idle_is_rejected_and_queue_list_works`)
- notes: `handle_cmd` is shared with the session socket, so it may only use the `Handle` (works mid-turn). A `prompt` mid-turn steers here but queues over the socket.

## session-socket
Every interactive session listens on `~/.bp/run/<id>.sock`; the scheduler, `/ask` and local tools reach open sessions through it.
- files: crates/bp-cli/src/socket.rs, crates/bp-cli/src/rpc.rs
- entry: `serve` (crates/bp-cli/src/socket.rs:55), `peer_cmd` (crates/bp-cli/src/socket.rs:129), `path_for` (crates/bp-cli/src/socket.rs:18), `peers` (crates/bp-cli/src/socket.rs:189), `send_path` (crates/bp-cli/src/socket.rs:219)
- tests: crates/bp-cli/src/socket.rs (`long_state_dirs_get_a_short_socket_path`, `prompt_over_the_socket_reaches_an_idle_session`)
- notes: An outside prompt never interrupts: queued mid-turn, started when idle. Paths over 100 bytes fall back to a hashed `/tmp/bp-<uid>/…sock`. Also answers `info`, `files` and `ask`.

## ask-sessions
`/ask <project> <question>`: another bp session, live or closed, answers on its own cached context without being changed.
- files: crates/bp-cli/src/side.rs, crates/bp-cli/src/tui/app.rs, crates/bp-cli/src/socket.rs
- entry: `App::ask_peer` (crates/bp-cli/src/tui/app.rs:2434), `App::drain_side` (crates/bp-cli/src/tui/app.rs:2514), `ask` (crates/bp-cli/src/side.rs:35), `ask_closed` (crates/bp-cli/src/side.rs:207), `closed_sessions` (crates/bp-cli/src/side.rs:156), `resolve` (crates/bp-cli/src/side.rs:112)
- tests: crates/bp-cli/src/side.rs (`a_shared_name_gets_handles_and_is_never_guessed`)
- notes: Re-sends the target's `Handle.sent` + `SIDE_BOUNDARY` + question (byte-stable prefix); tool calls answered "Not run". Shared names are never guessed (`name@<id tail>`). The answer is an `Item::Side`, never part of the conversation. side.rs's `//!` header still says `/side` uses this path; it no longer does.

## side-chat
`/side [question]` (`/btw`): a side conversation on this session's context with its tools; Cmd+; switches views, Ctrl+C closes.
- files: crates/bp-cli/src/tui/side_chat.rs, crates/bp-cli/src/child.rs, crates/bp-cli/src/tui/app.rs
- entry: `SideChat` (crates/bp-cli/src/tui/side_chat.rs:17), `SideChat::start` (crates/bp-cli/src/tui/side_chat.rs:34), `SideChat::drain` (crates/bp-cli/src/tui/side_chat.rs:99), `Children::side_agent` (crates/bp-cli/src/child.rs:69), `App::side_command` (crates/bp-cli/src/tui/app.rs:2187), `App::on_side_key` (crates/bp-cli/src/tui/app.rs:2377), `side_toggle_modifier` (crates/bp-cli/src/tui/app.rs:3532)
- tests: none
- notes: Needs one main request first (`parent_sent`); reuses the parent's model, prompt, tools and cache key. No session file, never compacts. The toggle also takes Alt+; (what rmux sends for Cmd+;) and Ctrl+/.

## tui-runtime
The TUI process: terminal setup (raw mode, alt screen, mouse, paste, keyboard flags), event/draw loop, the agent's job queue, resume replay and in-place session switches.
- files: crates/bp-cli/src/tui/mod.rs
- entry: `run` (crates/bp-cli/src/tui/mod.rs:155), `run_session` (crates/bp-cli/src/tui/mod.rs:173), `runner` (crates/bp-cli/src/tui/mod.rs:55), `restore_terminal` (crates/bp-cli/src/tui/mod.rs:35), `replay` (crates/bp-cli/src/tui/mod.rs:543)
- tests: none
- notes: Only `runner` owns the `Agent`; the UI, socket and subagents talk to it through `Job`s. Frames use synchronized output. A resume restores undelivered pending input, an open question and an unfinished `/goal`/`/auto`.

## tui-input
The input box and its keys: Enter steers, Tab queues, Esc interrupts, Shift+← pulls back, Shift+Tab plan mode, history and Emacs editing.
- files: crates/bp-cli/src/tui/input.rs, crates/bp-cli/src/tui/app.rs
- entry: `Input` (crates/bp-cli/src/tui/input.rs:6), `App::on_key` (crates/bp-cli/src/tui/app.rs:1620), `App::key` (crates/bp-cli/src/tui/app.rs:1662), `App::submit` (crates/bp-cli/src/tui/app.rs:1278), `App::interrupt` (crates/bp-cli/src/tui/app.rs:1542), `App::pull_back` (crates/bp-cli/src/tui/app.rs:3198), `debug_key` (crates/bp-cli/src/tui/app.rs:3505)
- tests: crates/bp-cli/src/tui/input.rs (`editing_and_history`), crates/bp-cli/src/tui/app.rs (`ctrl_end_jumps_to_the_latest_and_plain_end_stays_the_inputs`)
- notes: `on_key` order: question, picker, `/mcp`, `/tui`, summary history, side, bare command, menu, input. `submit` order: `/init`/`/review`/`/features` expansion, `/oracle`, commands, bare `model …`, skills, `#feature`, OCR. Chars with Cmd/Alt are not inserted. `BP_DEBUG_KEYS=1` logs keys to `~/.bp/logs/keys.log`.

## slash-commands
The `/` menu and dispatch (slash optional, values offered after a name), plus the simple commands `/plan`, `/build`, `/undo`, `/redo`, `/compact`, `/memory`, `/clear`, `/help`, `/quit`.
- files: crates/bp-cli/src/tui/app.rs, crates/bp-cli/src/tui/view.rs
- entry: `COMMANDS` (crates/bp-cli/src/tui/app.rs:3605), `App::command` (crates/bp-cli/src/tui/app.rs:1386), `App::menu` (crates/bp-cli/src/tui/app.rs:1753), `App::on_menu_key` (crates/bp-cli/src/tui/app.rs:1821), `App::bare_command` (crates/bp-cli/src/tui/app.rs:1900), `command_form` (crates/bp-cli/src/tui/app.rs:3561), `arg_choices` (crates/bp-cli/src/tui/app.rs:3573), `menu_lines` (crates/bp-cli/src/tui/view.rs:1052)
- tests: crates/bp-cli/src/tui/app.rs (`commands_are_offered_without_the_slash_and_run_only_when_whole`), crates/bp-cli/src/tui/view.rs (`enter_is_shown_when_it_runs_a_command`)
- notes: A new command goes in `COMMANDS`, `KNOWN` (crates/bp-cli/src/tui/app.rs:3376) and maybe `busy_ok` in `command`. Commands that expand to messages (`/init`, `/review`, `/features`, `/oracle`) steer mid-turn instead of being blocked. `<arg>` is required before Enter runs, `[arg]` optional.

## file-picker
`@path`: a pop-up of project files that inserts the path; in `/side` and `/ask` the file goes along.
- files: crates/bp-cli/src/side.rs, crates/bp-cli/src/tui/app.rs
- entry: `list_files` (crates/bp-cli/src/side.rs:282), `match_files` (crates/bp-cli/src/side.rs:297), `attach_files` (crates/bp-cli/src/side.rs:253), `App::completion_menu` (crates/bp-cli/src/tui/app.rs:2532), `App::refresh_completions` (crates/bp-cli/src/tui/app.rs:2668), `App::complete` (crates/bp-cli/src/tui/app.rs:3171)
- tests: crates/bp-cli/src/side.rs (`mentioned_files_are_attached_and_outside_ones_are_not`, `the_picker_matches_in_order_and_prefers_file_names`)
- notes: In the main conversation `@path` is text only. Attachments cap at 60 KB a file, 200 KB total, inside the project only. Lists are cached per source ("" or a peer's session id) and loaded in the background.

## feature-index
`/features [notes]` has the agent write `.bp/features.md`; `#id` opens a menu of features and sends that feature's entry with the message.
- files: crates/bp-cli/src/features.rs, crates/bp-cli/src/tui/app.rs, crates/bp-cli/src/tui/view.rs
- entry: `expand` (crates/bp-cli/src/features.rs:28), `load` (crates/bp-cli/src/features.rs:56), `parse` (crates/bp-cli/src/features.rs:62), `matching` (crates/bp-cli/src/features.rs:100), `attach` (crates/bp-cli/src/features.rs:113), `App::completion_menu` (crates/bp-cli/src/tui/app.rs:2532)
- tests: crates/bp-cli/src/features.rs (`the_index_parses_into_sections_and_flags_missing_files`, `a_mentioned_feature_goes_along_and_other_hashes_do_not`)
- notes: Ids are `## <id>` headings without spaces; the first line not starting `- ` is the description; only `- files:` paths are checked for staleness (no globs). The entry is appended after `FEATURE_MARK`, which view.rs hides. Re-read when the file's mtime changes.

## init
`bp init` checks the machine (PATH, config, default model, scheduler, amux MCP); `bp config` edits and validates the config; `/init [notes]` has the agent write AGENTS.md.
- files: crates/bp-cli/src/init.rs
- entry: `run` (crates/bp-cli/src/init.rs:19), `edit_config` (crates/bp-cli/src/init.rs:124), `expand` (crates/bp-cli/src/init.rs:186)
- tests: crates/bp-cli/src/init.rs (`slash_init_expands_with_notes`)
- notes: `bp init` installs the scheduler and imports amux's MCP servers only when none are configured. The `<command-name>` wrapper is what view.rs shows in place of the prompt.

## review-oracle
`/review [notes]`: the oracle reviews the uncommitted changes, nothing edited. `/oracle <question>`: the agent asks the oracle and reports.
- files: crates/bp-cli/src/review.rs, crates/bp-cli/src/tui/app.rs, crates/bp-cli/src/child.rs
- entry: `expand` (crates/bp-cli/src/review.rs:15), `oracle_expand` (crates/bp-cli/src/tui/app.rs:3550), `pick_oracle` (crates/bp-cli/src/child.rs:52)
- tests: crates/bp-cli/src/review.rs (`slash_review_expands_with_notes`)
- notes: Both are plain messages telling the agent to call `task` with `oracle`; they need `pick_oracle` to find a model. `/oracle` is not expanded in `-p`.

## goal-auto
`/goal <condition|clear>`: a judge checks after each turn whether the condition holds. `/auto [goal|stop|add <note>]`: a supervisor writes the next step and answers the agent's questions.
- files: crates/bp-cli/src/goal.rs, crates/bp-cli/src/tui/app.rs, crates/bp-cli/src/tui/mod.rs
- entry: `pursue` (crates/bp-cli/src/goal.rs:218), `Goal` (crates/bp-cli/src/goal.rs:59), `Goal::restored` (crates/bp-cli/src/goal.rs:132), `evaluate` (crates/bp-cli/src/goal.rs:504), `supervise_with` (crates/bp-cli/src/goal.rs:384), `answer_questions` (crates/bp-cli/src/goal.rs:442), `App::goal_command` (crates/bp-cli/src/tui/app.rs:1932), `App::auto_command` (crates/bp-cli/src/tui/app.rs:1990)
- tests: crates/bp-cli/src/goal.rs (`pursuit_restores_only_unfinished_branch_state`, `verdicts_parse_from_noisy_replies`), crates/bp-cli/src/tui/app.rs (`a_paused_auto_lets_commands_through`)
- notes: State is saved as `pursuit` custom entries and resumes. Esc pauses, an error stops. Supervisor prompts start with `[auto] `. Limits: 100 turns for `/goal`, `auto_max_turns` for `/auto`. While driving, most commands are blocked as during a turn.

## loop
`/loop [interval] <prompt>`: repeat a prompt, `/review`, `/oracle` or a skill every interval or at a pace the agent picks; `/loop` lists, `/loop stop [n]` ends.
- files: crates/bp-cli/src/tui/loops.rs, crates/bp-cli/src/tui/app.rs
- entry: `Loop` (crates/bp-cli/src/tui/loops.rs:23), `parse` (crates/bp-cli/src/tui/loops.rs:68), `parse_next` (crates/bp-cli/src/tui/loops.rs:79), `App::loop_command` (crates/bp-cli/src/tui/app.rs:2213), `App::loop_tick` (crates/bp-cli/src/tui/app.rs:2288), `App::loop_turn_ended` (crates/bp-cli/src/tui/app.rs:2321)
- tests: crates/bp-cli/src/tui/loops.rs (`intervals_and_prompts_are_read`), crates/bp-cli/src/tui/app.rs (`loops_run_at_once_then_on_their_pace`)
- notes: In TUI memory only (lost on exit), expire after 7 days, at most once a minute. Self-paced loops read a `NEXT:` line from the answer.

## cron-scheduler
`bp cron …` and `bp scheduler …`: a launchd daemon runs jobs as `bp -p --json` children or hands them to an open session's socket.
- files: crates/bp-cli/src/sched.rs, crates/bp-cli/src/main.rs, crates/bp-core/src/jobs.rs
- entry: `daemon` (crates/bp-cli/src/sched.rs:102), `run_job` (crates/bp-cli/src/sched.rs:31), `take_due` (crates/bp-cli/src/sched.rs:133), `add` (crates/bp-cli/src/sched.rs:276), `install` (crates/bp-cli/src/sched.rs:214), `ensure` (crates/bp-cli/src/sched.rs:244), `CronCmd` (crates/bp-cli/src/main.rs:106), `Job` (crates/bp-core/src/jobs.rs:29), `update` (crates/bp-core/src/jobs.rs:176), `add_model_job` (crates/bp-core/src/jobs.rs:219)
- tests: crates/bp-cli/src/sched.rs (`plist_has_the_daemon_and_path`, `max_runs_is_an_execution_cap`), crates/bp-core/src/jobs.rs (`next_runs_respect_limits`, `model_jobs_are_capped_per_session`)
- notes: Jobs live in `~/.bp/jobs.json` (locked, tmp+rename), runs in `jobs.log`. At most 2 jobs at once; an overlapping run is "skipped". A `session:<id>` job goes to the open session's socket first, else `--resume`. The plist's PATH comes from a `zsh -lc` login shell.

## schedule-tool
`schedule`, `schedule_list`, `schedule_cancel`: the model sets itself a later wake-up in this session.
- files: crates/bp-tools/src/schedule.rs, crates/bp-core/src/jobs.rs
- entry: `ScheduleTool` (crates/bp-tools/src/schedule.rs:22), `ScheduleListTool` (crates/bp-tools/src/schedule.rs:94), `ScheduleCancelTool` (crates/bp-tools/src/schedule.rs:123), `set_scheduler_check` (crates/bp-tools/src/schedule.rs:18)
- tests: crates/bp-tools/src/schedule.rs (`schedule_list_cancel`)
- notes: The description hardcodes `jobs.rs`'s limits (5 per session, 1 min apart, 7 days); change them together. bp-cli main installs the scheduler check.

## sessions
`/sessions`, `/new`, `/resume [query]` in the TUI; `bp -c`/`--resume`; `bp sessions …`, `bp export`, `bp stats`, `bp index rebuild`.
- files: crates/bp-cli/src/sessions.rs, crates/bp-cli/src/tui/app.rs, crates/bp-cli/src/setup.rs
- entry: `App::open_picker` (crates/bp-cli/src/tui/app.rs:3068), `App::pick_rows` (crates/bp-cli/src/tui/app.rs:3105), `Picker` (crates/bp-cli/src/tui/app.rs:3395), `cmd_sessions_list` (crates/bp-cli/src/sessions.rs:46), `cmd_export` (crates/bp-cli/src/sessions.rs:121), `cmd_stats` (crates/bp-cli/src/sessions.rs:278), `resume_path` (crates/bp-cli/src/setup.rs:92)
- tests: crates/bp-cli/src/sessions.rs (`a_session_is_exported_as_the_summary_its_compaction_would_write`)
- notes: A switch sets `App.switch` and quits; `tui::run` loops with the new resume target. One `Picker` serves sessions, models and `/agents`. `--resume` takes a path, an id prefix or a title keyword; several keyword hits are refused.

## model-switch
`/model [query]` (or bare `model go1 v4.1`), `/thinking <level>`, and `bp models [filter]`.
- files: crates/bp-cli/src/tui/app.rs, crates/bp-cli/src/tui/mod.rs
- entry: `App::model_by_query` (crates/bp-cli/src/tui/app.rs:2993), `App::open_models` (crates/bp-cli/src/tui/app.rs:3018), `model_hits` (crates/bp-cli/src/tui/app.rs:3428), `bare_model_query` (crates/bp-cli/src/tui/app.rs:3420)
- tests: crates/bp-cli/src/tui/app.rs (`a_model_query_matches_words_as_subsequences`)
- notes: Every query word must be a subsequence of the id. A bare `model …` matching nothing is sent as a message. The switch runs in `runner` (`Job::SetModel`).

## summary-line
`/summary [on|off]`: two lines above the input on what the agent is doing; click for the history.
- files: crates/bp-cli/src/summary.rs, crates/bp-cli/src/tui/view.rs, crates/bp-cli/src/tui/app.rs
- entry: `spawn` (crates/bp-cli/src/summary.rs:82), `Summary` (crates/bp-cli/src/summary.rs:28), `summary_lines` (crates/bp-cli/src/tui/view.rs:1518), `App::on_summary_key` (crates/bp-cli/src/tui/app.rs:3301)
- tests: crates/bp-cli/src/summary.rs (`answers_are_cut_to_two_clean_lines`), crates/bp-cli/src/tui/view.rs (`summary_history_shows_ten_and_scrolls`)
- notes: Re-sends `Handle.sent` plus one question (cache-read priced); at turn end or every 20 s mid-turn. Kept as `summary` entries (last 200) and served to `/ask` peers.

## image-paste-ocr
Ctrl+V or a pasted path attaches `[Image #n]`; on macOS the image's text (Vision OCR) goes along.
- files: crates/bp-cli/src/tui/app.rs, crates/bp-cli/src/tui/view.rs, crates/bp-tools/src/images.rs
- entry: `App::on_paste` (crates/bp-cli/src/tui/app.rs:3321), `App::attach` (crates/bp-cli/src/tui/app.rs:3332), `App::with_ocr` (crates/bp-cli/src/tui/app.rs:3348), `clipboard_image` (crates/bp-cli/src/tui/app.rs:400), `ocr` (crates/bp-cli/src/tui/app.rs:381), `FrozenImages` (crates/bp-tools/src/images.rs:74), `freeze` (crates/bp-tools/src/images.rs:26)
- tests: crates/bp-cli/src/tui/app.rs (`pasted_image_paths_are_recognized`), crates/bp-tools/src/images.rs (`a_pasted_image_is_frozen_before_it_joins_the_history`)
- notes: An image goes only while its mark is in the text. `with_ocr` blocks up to 2 s. Images are frozen by content hash into `$BP_HOME/images`, scaled to 1568 px, so history bytes never change.

## tui-settings
`/tui`: on/off rows (task list, summary, thinking, edit diffs, speed, memory), Space to switch, Enter to save to config.toml.
- files: crates/bp-cli/src/tui/settings.rs, crates/bp-cli/src/tui/app.rs, crates/bp-cli/src/tui/view.rs
- entry: `Prefs` (crates/bp-cli/src/tui/settings.rs:9), `ROWS` (crates/bp-cli/src/tui/settings.rs:48), `save` (crates/bp-cli/src/tui/settings.rs:57), `App::on_settings_key` (crates/bp-cli/src/tui/app.rs:2878)
- tests: crates/bp-cli/src/tui/settings.rs (`a_setting_is_written_into_tui_and_the_rest_is_kept`)
- notes: `summary` is a top-level key, the rest under `[tui]`; edited in place with toml_edit.

## mcp
`bp mcp …` edits `[mcp.*]`; the `/mcp` panel switches servers for this session; the client speaks stdio and streamable HTTP, tools only, loaded lazily.
- files: crates/bp-tools/src/mcp.rs, crates/bp-cli/src/mcp_cmd.rs, crates/bp-cli/src/tui/app.rs, crates/bp-cli/src/setup.rs
- entry: `Mcp` (crates/bp-tools/src/mcp.rs:221), `Mcp::start` (crates/bp-tools/src/mcp.rs:289), `Mcp::load` (crates/bp-tools/src/mcp.rs:595), `McpLoadTool` (crates/bp-tools/src/mcp.rs:639), `McpHook` (crates/bp-tools/src/mcp.rs:703), `import_amux` (crates/bp-cli/src/mcp_cmd.rs:65), `App::on_mcp_key` (crates/bp-cli/src/tui/app.rs:2813)
- tests: crates/bp-tools/src/mcp.rs (`a_server_is_offered_only_after_the_mcp_tool_loads_it`, `stdio_server_lists_and_calls_tools_and_survives_a_crash`)
- notes: Tools are named `<server>__<tool>`. Loading a server appends its instructions to the system prompt (one cache miss). `import-amux` runs servers as `amux mcp-stdio <name>`. Not attached in read-only sessions.

## login
`bp login opencode <name>` signs in an OpenCode Go account by device link; `bp login` lists, `bp logout <name>` forgets.
- files: crates/bp-cli/src/login.rs, crates/bp-core/src/opencode_accounts.rs
- entry: `run` (crates/bp-cli/src/login.rs:8), `list` (crates/bp-cli/src/login.rs:73), `logout` (crates/bp-cli/src/login.rs:87), `start` (crates/bp-core/src/opencode_accounts.rs:135), `wait` (crates/bp-core/src/opencode_accounts.rs:174)
- tests: crates/bp-core/src/opencode_accounts.rs (`an_account_becomes_a_go_provider_under_its_name`)
- notes: The name becomes the provider name (`<name>/…`, `<name>-free`); refused if a non-account provider has it.

## shims
`~/.bp/shims/timeout`: a symlink to bp put first on PATH for bp's shells when the system has no GNU `timeout`.
- files: crates/bp-cli/src/shims.rs
- entry: `ensure` (crates/bp-cli/src/shims.rs:12), `timeout_main` (crates/bp-cli/src/shims.rs:29), `parse_duration` (crates/bp-cli/src/shims.rs:119)
- tests: crates/bp-cli/src/shims.rs (`durations`, `times_out_with_124`)
- notes: Dispatched by argv0 in `main`; the link is removed once a system `timeout` exists.

## transcript-view
The transcript: user bubbles, streamed answers, thinking, tool lines and previews, edit diffs, compaction cards, welcome card.
- files: crates/bp-cli/src/tui/view.rs, crates/bp-cli/src/tui/app.rs
- entry: `draw` (crates/bp-cli/src/tui/view.rs:1292), `item_lines` (crates/bp-cli/src/tui/view.rs:58), `Cache` (crates/bp-cli/src/tui/view.rs:788), `file_tool_lines` (crates/bp-cli/src/tui/view.rs:596), `diff_lines` (crates/bp-cli/src/tui/view.rs:687), `App::on_event` (crates/bp-cli/src/tui/app.rs:930), `Item` (crates/bp-cli/src/tui/app.rs:35)
- tests: crates/bp-cli/src/tui/view.rs (`previews_hide_wrappers`, `wraps_at_spaces_and_inside_long_words`), crates/bp-cli/src/tui/app.rs (`compaction_drops_transcript_before_the_kept_tail`)
- notes: Wrapped lines are cached by entry id and `version`; every change to an item must bump `version`. Streamed text is revealed a little each 16 ms frame. Messages starting `<command-name>`, `[auto] `, `[mcp] ` and appended OCR/feature blocks are drawn specially.

## markdown-highlight
Answers render as Markdown (headings, lists, quotes, links, tables, code); code gets light per-line syntax colour.
- files: crates/bp-cli/src/tui/markdown.rs, crates/bp-cli/src/tui/highlight.rs
- entry: `render` (crates/bp-cli/src/tui/markdown.rs:50), `Renderer` (crates/bp-cli/src/tui/markdown.rs:32), `wrap_spans` (crates/bp-cli/src/tui/markdown.rs:368), `line` (crates/bp-cli/src/tui/highlight.rs:74)
- tests: crates/bp-cli/src/tui/markdown.rs (`tables_get_borders_and_fit`, `unclosed_markup_while_streaming_is_text`), crates/bp-cli/src/tui/highlight.rs (`rust_line`)
- notes: The highlighter is line-at-a-time on purpose (no engine), so multi-line strings and comments are not followed.

## status-line
The bottom line (model, thinking, context, speed, background count, account, memory) and `/status` (speed, cache use with miss reasons, cost).
- files: crates/bp-cli/src/tui/view.rs, crates/bp-cli/src/tui/app.rs, crates/bp-cli/src/tui/mod.rs
- entry: `status` (crates/bp-cli/src/tui/view.rs:1819), `short_model` (crates/bp-cli/src/tui/view.rs:1807), `CacheWatch` (crates/bp-cli/src/tui/app.rs:426), `Spend` (crates/bp-cli/src/tui/app.rs:529), `Speed` (crates/bp-cli/src/tui/app.rs:568), `past_spend` (crates/bp-cli/src/tui/mod.rs:516)
- tests: crates/bp-cli/src/tui/view.rs (`the_status_line_shortens_the_model`), crates/bp-cli/src/tui/app.rs (`cache_misses_are_pointed_out_with_their_reason`)
- notes: `CacheWatch` compares prefix fingerprints between requests and flags big misses. Cost is rebuilt from the session file on resume.

## work-panels
Panels above the input (task list, running subagents, activity line) and `/ps`, `/kill`, `/agents`, `/agent <id> <message|stop>`.
- files: crates/bp-cli/src/tui/view.rs, crates/bp-cli/src/tui/app.rs, crates/bp-tools/src/agents.rs
- entry: `todo_lines` (crates/bp-cli/src/tui/view.rs:1609), `fleet_lines` (crates/bp-cli/src/tui/view.rs:1677), `activity_line` (crates/bp-cli/src/tui/view.rs:1730), `pending_lines` (crates/bp-cli/src/tui/view.rs:1107), `parse_todos` (crates/bp-cli/src/tui/app.rs:652), `App::ps` (crates/bp-cli/src/tui/app.rs:2127), `App::agent_command` (crates/bp-cli/src/tui/app.rs:2974), `TodoTool` (crates/bp-tools/src/agents.rs:36)
- tests: crates/bp-cli/src/tui/view.rs (`the_task_list_shows_progress_and_folds_done_ones`), crates/bp-tools/src/agents.rs (`todos_replace_and_count`)
- notes: The task list is rebuilt from `todowrite` results; finished lists and agents clear on the next submit.

## agent-questions
The `question` tool as an in-TUI chooser (options, multi-select, own answer); in `/auto` the supervisor may answer first.
- files: crates/bp-cli/src/tui/app.rs, crates/bp-cli/src/tui/view.rs, crates/bp-tools/src/agents.rs
- entry: `Ask` (crates/bp-cli/src/tui/app.rs:118), `App::on_ask_key` (crates/bp-cli/src/tui/app.rs:1569), `ask_lines` (crates/bp-cli/src/tui/view.rs:1161), `QuestionTool` (crates/bp-tools/src/agents.rs:259), `Questions` (crates/bp-tools/src/agents.rs:236)
- tests: crates/bp-tools/src/agents.rs (`question_round_trip`, `dismissed_question_returns_to_the_agent`)
- notes: Offered only when a UI is attached (not `-p`/`--rpc`). While open, every key goes to it.

## mouse-selection-copy
Dragging over the transcript selects; letting go copies via OSC 52. Option-drag is the terminal's own selection.
- files: crates/bp-cli/src/tui/select.rs, crates/bp-cli/src/tui/app.rs
- entry: `App::on_mouse` (crates/bp-cli/src/tui/app.rs:3222), `text_of` (crates/bp-cli/src/tui/select.rs:37), `highlight` (crates/bp-cli/src/tui/select.rs:50), `copy` (crates/bp-cli/src/tui/select.rs:84)
- tests: crates/bp-cli/src/tui/select.rs (`the_text_between_two_cells_by_display_width`, `base64_matches_the_standard`)
- notes: Works on `screen_rows`/`transcript_area` as last drawn, so `draw` must keep them current.

## agent-loop
One user turn: stream the answer, run tools, retry failures with backoff, loop until stop, Esc or a hook ends it; titles new sessions.
- files: crates/bp-core/src/agent.rs, crates/bp-core/src/agent_tests.rs
- entry: `Agent` (crates/bp-core/src/agent.rs:273), `Agent::new` (crates/bp-core/src/agent.rs:354), `Agent::run_turn` (crates/bp-core/src/agent.rs:769), `Agent::sample` (crates/bp-core/src/agent.rs:1080), `RetryPolicy` (crates/bp-core/src/agent.rs:18), `Handle` (crates/bp-core/src/agent.rs:142), `Agent::set_model` (crates/bp-core/src/agent.rs:413)
- tests: crates/bp-core/src/agent_tests.rs (`plain_turn`, `retries_server_errors_then_succeeds`, `abort_stops_a_running_tool`)
- notes: Mechanism only: policy goes in a `Hooks` impl, never a branch here. A failed session write cancels the turn and refuses later ones. Tool calls in a `Length`-stopped answer are failed, not run.

## prompt-cache
Keeps the exact last request so side calls (`/side`, `/ask`, summary, `/auto`, forks, compaction) resend the same prefix from the provider's cache.
- files: crates/bp-core/src/agent.rs, crates/bp-core/src/session.rs
- entry: `Sent` (crates/bp-core/src/agent.rs:99), `SentSlot` (crates/bp-core/src/agent.rs:137), `Agent::publish_sent` (crates/bp-core/src/agent.rs:1050), `prefix_fingerprint` (crates/bp-core/src/agent.rs:119), `last_prefix` (crates/bp-core/src/session.rs:265)
- tests: crates/bp-core/src/agent_tests.rs (`threshold_compaction_summarizes_and_keeps_a_tail`)
- notes: The design centre: anything changing system prompt, tool specs or history bytes costs a full miss. The fingerprint (FNV over system + tools) is logged as a `prefix` entry when it changes; cache-miss explanations depend on it.

## hooks
How policy plugs into the loop: edit messages and requests, gate or post-process tool calls, end turns, watch every event.
- files: crates/bp-core/src/hooks.rs, crates/bp-core/src/agent.rs, crates/bp-tools/src/lib.rs
- entry: `Hooks` (crates/bp-core/src/hooks.rs:52), `TurnRequest` (crates/bp-core/src/hooks.rs:10), `ToolGate` (crates/bp-core/src/hooks.rs:32), `TurnDecision` (crates/bp-core/src/hooks.rs:39), `builtins` (crates/bp-tools/src/lib.rs:70)
- tests: none in bp-core (concrete hooks are tested in bp-tools)
- notes: Run in registration order: FrozenImages, Mode, Truncation, DoomLoop, Repair, MaxSteps, Trace (MCP added in setup.rs). `transform_context` edits only the sent copy; `TurnRequest.tail` rides one request only.

## tools-runtime
The tool trait and registry: argument validation, parallel read-only calls, panic isolation, unknown-tool and bad-JSON repair.
- files: crates/bp-core/src/tool.rs, crates/bp-core/src/agent.rs, crates/bp-tools/src/lib.rs
- entry: `Tool` (crates/bp-core/src/tool.rs:60), `ToolRegistry` (crates/bp-core/src/tool.rs:79), `ToolRegistry::specs` (crates/bp-core/src/tool.rs:124), `validate_args` (crates/bp-core/src/tool.rs:167), `Agent::run_tools` (crates/bp-core/src/agent.rs:1516), `Agent::repair_calls` (crates/bp-core/src/agent.rs:1277), `BuiltinOptions` (crates/bp-tools/src/lib.rs:40)
- tests: crates/bp-core/src/tool.rs (`validation_reports_missing_and_mistyped`), crates/bp-core/src/agent_tests.rs (`a_panicking_tool_fails_its_call_not_the_turn`)
- notes: Specs are sorted (BTreeMap) and must stay byte-stable. `parallel_safe()` also means "needs no undo snapshot". Which tools exist is conditional (apply_patch vs edit/write, locate_project needs zoxide, question needs a UI).

## pending-input
Input while a turn runs: Enter steers (may cut the stream), Tab queues the next turn; pending items survive a resume.
- files: crates/bp-core/src/inbox.rs, crates/bp-core/src/agent.rs, crates/bp-core/src/session.rs
- entry: `Inbox` (crates/bp-core/src/inbox.rs:43), `PendingInput` (crates/bp-core/src/inbox.rs:15), `Inbox::steer` (crates/bp-core/src/inbox.rs:75), `Inbox::queue` (crates/bp-core/src/inbox.rs:93), `Inbox::next_turn_input` (crates/bp-core/src/inbox.rs:117), `watch_steers` (crates/bp-core/src/agent.rs:1668), `undelivered_pending` (crates/bp-core/src/session.rs:403)
- tests: crates/bp-core/src/inbox.rs (`a_steer_left_after_the_turn_ends_starts_the_next_one`), crates/bp-core/src/agent_tests.rs (`steer_preempts_a_streaming_answer`, `queued_input_runs_as_the_next_turn`)
- notes: Follows Codex. A late steer becomes the next turn's input ahead of the queue. Tools still finish when steered unless they only wait. `merge` renumbers `[Image #n]`.

## sessions-storage
Sessions as append-only JSONL trees under `~/.bp/sessions/<cwd>/`: resume, orphan tool-call repair, branching on undo, lookup by id.
- files: crates/bp-core/src/session.rs
- entry: `SessionFile` (crates/bp-core/src/session.rs:130), `SessionFile::append` (crates/bp-core/src/session.rs:186), `EntryBody` (crates/bp-core/src/session.rs:38), `read` (crates/bp-core/src/session.rs:219), `branch` (crates/bp-core/src/session.rs:280), `build_context_with_ids` (crates/bp-core/src/session.rs:303), `encode_cwd` (crates/bp-core/src/session.rs:112), `find_by_id` (crates/bp-core/src/session.rs:460)
- tests: crates/bp-core/src/session.rs (`append_read_and_branch`, `second_writer_is_refused`, `recovery_answers_orphan_calls_and_finds_lost_pending`)
- notes: An exclusive lock stops a second writer. A torn last line is skipped. Only `Message` and `Compaction` reach the model; Custom entries carry resume state. `tests_env::home` is public for other crates' tests.

## session-index
A rebuildable SQLite/FTS5 cache over session files: listing, full-text search (trigram, LIKE for 1–2 chars), stats, prune, archive.
- files: crates/bp-core/src/index.rs
- entry: `sync` (crates/bp-core/src/index.rs:213), `rebuild` (crates/bp-core/src/index.rs:275), `index_file` (crates/bp-core/src/index.rs:104), `list` (crates/bp-core/src/index.rs:364), `search` (crates/bp-core/src/index.rs:461), `find_by_keyword` (crates/bp-core/src/index.rs:635)
- tests: crates/bp-core/src/index.rs (`incremental_sync_only_reindexes_changed_files`, `fts_search_chinese_trigram`)
- notes: JSONL is the source of truth; `sync` re-indexes by mtime. The archived flag also lives in `~/.bp/archived-sessions.json` to survive a rebuild. New searchable fields need handling in `index_file`.

## compaction
Keeps context in the window: summarizes all but a recent tail at a threshold, on provider overflow, on image budget, or `/compact`; optional prune.
- files: crates/bp-core/src/compact.rs, crates/bp-core/src/agent.rs, crates/bp-core/src/session.rs
- entry: `Agent::compact` (crates/bp-core/src/agent.rs:565), `Agent::summary_in_place` (crates/bp-core/src/agent.rs:675), `Policy` (crates/bp-core/src/compact.rs:68), `trigger` (crates/bp-core/src/compact.rs:99), `tail_start` (crates/bp-core/src/compact.rs:269), `summarize_text` (crates/bp-core/src/compact.rs:224), `compaction_message` (crates/bp-core/src/session.rs:428)
- tests: crates/bp-core/src/compact.rs (`tail_never_starts_on_a_tool_result`), crates/bp-core/src/agent_tests.rs (`threshold_compaction_summarizes_and_keeps_a_tail`, `provider_overflow_compacts_and_retries_once`)
- notes: First tries an in-place summary on the session's own cached request, then falls back to text with `small_model`. `summary_of` parses `compaction_message`'s wording; change them together. The tail never starts on a tool result.

## undo-snapshots
`/undo` and `/redo`: the work tree is recorded in a shadow git dir before a turn's first change; undo restores files and rewinds the conversation.
- files: crates/bp-core/src/snapshot.rs, crates/bp-core/src/agent.rs, crates/bp-core/src/session.rs
- entry: `Snapshots` (crates/bp-core/src/snapshot.rs:16), `Snapshots::track` (crates/bp-core/src/snapshot.rs:65), `Snapshots::restore` (crates/bp-core/src/snapshot.rs:81), `Agent::undo` (crates/bp-core/src/agent.rs:1442), `Agent::redo` (crates/bp-core/src/agent.rs:1478), `undo_points` (crates/bp-core/src/session.rs:378)
- tests: crates/bp-core/src/snapshot.rs (`track_change_restore`), crates/bp-core/src/agent_tests.rs (`undo_survives_a_resume`)
- notes: Never touches the project's `.git`. Snapshots only before non-`parallel_safe` calls. Undo points are rebuilt only after the last compaction.

## config
Merges `~/.config/bp/config.toml` with the nearest `.bp/config.toml`, folds in imported providers, resolves `provider/model` with limits.
- files: crates/bp-core/src/config.rs
- entry: `Config` (crates/bp-core/src/config.rs:126), `Config::load` (crates/bp-core/src/config.rs:238), `Config::merge` (crates/bp-core/src/config.rs:325), `Config::resolve_model` (crates/bp-core/src/config.rs:412), `config_dir` (crates/bp-core/src/config.rs:206), `state_dir` (crates/bp-core/src/config.rs:214)
- tests: crates/bp-core/src/config.rs (`a_project_config_overrides_the_auto_budget`, `resolves_the_default_model`)
- notes: A new scalar field must also go in `merge`'s `take!` list or project configs ignore it. config.toml always wins over imports. `BP_CONFIG_DIR`/`BP_HOME` redirect.

## provider-import
Offers providers logged in elsewhere without copying keys: OpenCode `auth.json` + models.dev, the OpenCode console, bp's own accounts, CC Switch.
- files: crates/bp-core/src/opencode.rs, crates/bp-core/src/opencode_accounts.rs, crates/bp-core/src/ccswitch.rs
- entry: `providers` (crates/bp-core/src/opencode.rs:61), `ensure_console_cache` (crates/bp-core/src/opencode.rs:156), `ensure` (crates/bp-core/src/opencode_accounts.rs:257), `providers` (crates/bp-core/src/ccswitch.rs:130)
- tests: crates/bp-core/src/opencode.rs (`keys_meet_the_catalog_and_only_chat_models_stay`), crates/bp-core/src/ccswitch.rs (`codex_entries_parse`)
- notes: bp never refreshes OpenCode's own console token (would sign it out). bp's accounts in `~/.bp/accounts.json` renew within 3 days of expiry. CC Switch Claude entries come in only if named in `ccswitch_claude`.

## memory
Per-project memory: one Markdown file per fact under `~/.bp/memory/<project>/`, with a `MEMORY.md` index in the system prompt.
- files: crates/bp-core/src/memory.rs
- entry: `dir_for` (crates/bp-core/src/memory.rs:13), `index` (crates/bp-core/src/memory.rs:27), `prompt_section` (crates/bp-core/src/memory.rs:32)
- tests: crates/bp-core/src/memory.rs (`the_index_goes_into_the_section`)
- notes: Read once at session start (stable prefix); mid-session edits do not change the prompt. Appended in bp-cli setup.rs.

## system-prompt
Builds the system prompt once: model-family base prompt, `<env>`, bp's tools/platform notes, AGENTS.md/CLAUDE.md files, survey, skills, MCP instructions.
- files: crates/bp-core/src/prompt.rs, prompts/default.md, prompts/anthropic.md, prompts/gpt.md, prompts/codex.md, prompts/gemini.md, prompts/kimi.md, prompts/beast.md
- entry: `build` (crates/bp-core/src/prompt.rs:47), `base_prompt` (crates/bp-core/src/prompt.rs:18), `environment` (crates/bp-core/src/prompt.rs:72), `tools_block` (crates/bp-core/src/prompt.rs:93), `instruction_files` (crates/bp-core/src/prompt.rs:117)
- tests: crates/bp-core/src/prompt.rs (`env_block_matches_opencode_shape`, `project_instructions_take_the_first_name_found_at_every_level`)
- notes: Prompts are `include_str!`'d (rebuild after edits). Saved as a `system` entry and reused byte for byte on resume. Any change here is a full cache miss.

## loop-guard
Detects a model stuck repeating a phrase in its reasoning or text, cuts the stream and re-samples with growing backoff.
- files: crates/bp-core/src/loop_guard.rs, crates/bp-core/src/agent.rs
- entry: `Degeneration` (crates/bp-core/src/loop_guard.rs:25), `degenerate` (crates/bp-core/src/loop_guard.rs:65), `MAX_LOOP_TRIES` (crates/bp-core/src/agent.rs:325)
- tests: crates/bp-core/src/loop_guard.rs (`the_chinese_loop_shape_is_caught`), crates/bp-core/src/agent_tests.rs (`a_reasoning_loop_is_cut_and_re_sampled`)
- notes: Not the tool-call doom-loop guard (that is `tool-guards`). Per character, so CJK works.

## lifecycle-hooks
Runs external commands on lifecycle events (SessionStart, PreToolUse, Waiting, Stop, …) with JSON on stdin; how amux tracks bp.
- files: crates/bp-core/src/lifecycle.rs
- entry: `Lifecycle` (crates/bp-core/src/lifecycle.rs:24), `Lifecycle::fire` (crates/bp-core/src/lifecycle.rs:62), `Lifecycle::on_event` (crates/bp-core/src/lifecycle.rs:118), `prefix_from_env` (crates/bp-core/src/lifecycle.rs:158)
- tests: crates/bp-core/src/lifecycle.rs (`payload_reaches_the_command_on_stdin`)
- notes: `BP_LIFECYCLE_COMMAND` (set by amux) gets the event appended; `[hooks]` overrides per event. One call at a time, 2 s timeout, off the loop's path; PreToolUse throttled to every 2 s.

## testkit
A scripted SSE chat-completions mock so tests never touch the network.
- files: crates/bp-core/src/testkit.rs, crates/bp-core/src/agent_tests.rs
- entry: `Mock` (crates/bp-core/src/testkit.rs:28), `Mock::push` (crates/bp-core/src/testkit.rs:36), `Script` (crates/bp-core/src/testkit.rs:23), `text` (crates/bp-core/src/testkit.rs:127), `call` (crates/bp-core/src/testkit.rs:167)
- tests: used by crates/bp-core/src/agent_tests.rs
- notes: A plain `pub mod` so other crates' tests can use it; pair with `session::tests_env::home`.

## core-types
Shared wire and state types: messages and parts, usage, stop/turn-end reasons, `AgentEvent`.
- files: crates/bp-types/src/lib.rs
- entry: `Message` (crates/bp-types/src/lib.rs:102), `Part` (crates/bp-types/src/lib.rs:16), `Usage` (crates/bp-types/src/lib.rs:55), `AgentEvent` (crates/bp-types/src/lib.rs:223), `PendingItem` (crates/bp-types/src/lib.rs:298)
- tests: crates/bp-types/src/lib.rs (`message_round_trips_without_default_fields`)
- notes: Serialized straight into session JSONL: renames or removals break old sessions.

## llm-dispatch
Sends one model request over the provider's protocol, with OpenCode session headers and request dumps.
- files: crates/bp-llm/src/lib.rs, crates/bp-llm/src/chat_compat.rs
- entry: `stream` (crates/bp-llm/src/lib.rs:172), `opencode_session_headers` (crates/bp-llm/src/lib.rs:56), `dump` (crates/bp-llm/src/lib.rs:153), `Request` (crates/bp-llm/src/chat_compat.rs:69), `LlmError` (crates/bp-llm/src/chat_compat.rs:166)
- tests: crates/bp-llm/src/lib.rs (`the_session_header_id_is_the_shape_opencode_demands`)
- notes: The protocol is picked by `provider.api`. The `ses_` id must stay fixed per session (affinity and cache). `BP_DUMP_DIR` writes bodies as sent. Shared types live in chat_compat.rs.

## chat-completions-protocol
OpenAI Chat Completions streaming (DeepSeek, Kimi, GLM, Qwen, OpenRouter, Ollama, gateways), reasoning echo and stall detection.
- files: crates/bp-llm/src/chat_compat.rs
- entry: `build_body` (crates/bp-llm/src/chat_compat.rs:244), `stream` (crates/bp-llm/src/chat_compat.rs:953), `convert_messages` (crates/bp-llm/src/chat_compat.rs:450), `apply_thinking` (crates/bp-llm/src/chat_compat.rs:320), `Assembler` (crates/bp-llm/src/chat_compat.rs:684)
- tests: crates/bp-llm/src/chat_compat.rs (`body_for_deepseek_echoes_reasoning_and_uses_max_tokens`, `a_stream_of_keep_alives_is_a_stall`)
- notes: Only this protocol has the 90 s content-stall guard. Another model's reasoning is replayed as text.

## responses-protocol
OpenAI Responses as Codex speaks it (GPT, ChatGPT/Codex relays), encrypted reasoning handed back.
- files: crates/bp-llm/src/responses.rs
- entry: `build_body` (crates/bp-llm/src/responses.rs:34), `stream` (crates/bp-llm/src/responses.rs:536), `convert_messages` (crates/bp-llm/src/responses.rs:76), `Assembler` (crates/bp-llm/src/responses.rs:198), `CODEX_CLIENT_HEADERS` (crates/bp-llm/src/responses.rs:512)
- tests: crates/bp-llm/src/responses.rs (`history_round_trips_into_input_items`, `codex_client_headers_are_the_three_the_relay_wants`)
- notes: Always `store: false`. Relays answer 403 without the Codex client headers. `prompt_cache_key` = session id.

## anthropic-protocol
Anthropic Messages as Claude Code speaks it, with explicit cache breakpoints and signed thinking.
- files: crates/bp-llm/src/anthropic.rs
- entry: `build_body` (crates/bp-llm/src/anthropic.rs:40), `stream` (crates/bp-llm/src/anthropic.rs:468), `convert_messages` (crates/bp-llm/src/anthropic.rs:134), `Assembler` (crates/bp-llm/src/anthropic.rs:255)
- tests: crates/bp-llm/src/anthropic.rs (`history_becomes_alternating_turns_with_cache_breakpoints`)
- notes: 4 breakpoints: system, last tool, last two user turns; moving them breaks cache reuse. Same-role turns are merged.

## model-facts
Per-model facts (context, output cap, reasoning levels, vision, prompt and edit-tool choice, prices) and provider wire quirks.
- files: crates/bp-llm/src/models.rs, crates/bp-llm/models.toml
- entry: `Registry` (crates/bp-llm/src/models.rs:353), `Registry::resolve` (crates/bp-llm/src/models.rs:405), `ModelEntry` (crates/bp-llm/src/models.rs:272), `detect_compat` (crates/bp-llm/src/models.rs:512), `edit_tool_for` (crates/bp-llm/src/models.rs:501)
- tests: crates/bp-llm/src/models.rs (`registry_resolves_the_default_model`, `deepseek_behind_a_gateway_still_gets_deepseek_quirks`)
- notes: models.toml is embedded (rebuild after edits); longest glob wins; `~/.config/bp/models.toml` entries win ties and reject unknown fields.

## json-repair
Lenient parsing of truncated or malformed tool-call arguments.
- files: crates/bp-llm/src/json_repair.rs
- entry: `parse_lenient` (crates/bp-llm/src/json_repair.rs:9)
- tests: crates/bp-llm/src/json_repair.rs (`closes_strings_and_brackets`)
- notes: Used by all three assemblers and the `Repair` hook.

## file-tools
`read`, `write`, `edit` as OpenCode has them: fuzzy edit matching, per-file locks, CRLF/BOM kept, nested AGENTS.md injected, UI diffs.
- files: crates/bp-tools/src/fs_tools.rs, crates/bp-tools/src/replace.rs, crates/bp-tools/src/diff.rs, crates/bp-tools/desc/read.txt, crates/bp-tools/desc/write.txt, crates/bp-tools/desc/edit.txt
- entry: `ReadTool` (crates/bp-tools/src/fs_tools.rs:94), `WriteTool` (crates/bp-tools/src/fs_tools.rs:331), `EditTool` (crates/bp-tools/src/fs_tools.rs:399), `nested_instructions` (crates/bp-tools/src/fs_tools.rs:110), `replace` (crates/bp-tools/src/replace.rs:409), `CHAIN` (crates/bp-tools/src/replace.rs:384)
- tests: crates/bp-tools/src/fs_tools.rs (`edit_preserves_crlf_and_bom`), crates/bp-tools/src/replace.rs (`disproportionate_match_is_refused`)
- notes: The 9 replacers in `CHAIN` run in order; an ambiguous match falls through. The diff goes to metadata for the UI, never to the model.

## apply-patch
Codex's `apply_patch` envelope, used in place of edit/write for GPT models.
- files: crates/bp-tools/src/patch.rs, crates/bp-tools/desc/apply_patch.txt
- entry: `ApplyPatchTool` (crates/bp-tools/src/patch.rs:236), `parse` (crates/bp-tools/src/patch.rs:51), `apply_chunks` (crates/bp-tools/src/patch.rs:195)
- tests: crates/bp-tools/src/patch.rs (`parses_every_operation`, `the_tool_changes_nothing_when_one_hunk_fails`)
- notes: All contents are computed before writing. Plan mode parses the file headers separately (`patch_only_changes_plans`); change both.

## bash-terminals
`bash` runs a command in a process group with an output tail and spill file; background terminals via `bash_output` and `kill_shell`.
- files: crates/bp-tools/src/bash.rs, crates/bp-tools/src/terminals.rs, crates/bp-tools/desc/bash.txt
- entry: `BashTool` (crates/bp-tools/src/bash.rs:18), `BashTool::execute` (crates/bp-tools/src/bash.rs:160), `Terminals` (crates/bp-tools/src/terminals.rs:48), `Terminals::start` (crates/bp-tools/src/terminals.rs:96), `BashOutputTool` (crates/bp-tools/src/terminals.rs:213), `KillShellTool` (crates/bp-tools/src/terminals.rs:244)
- tests: crates/bp-tools/src/bash.rs (`timeout_kills_and_explains`), crates/bp-tools/src/terminals.rs (`start_read_and_kill`)
- notes: The child env is set in both bash.rs and terminals.rs; change both. The terminal table is process-global, shared with subagents, stopped on exit.

## search-locate
In-process `grep`, `glob`, fuzzy `find_file` (gitignore-aware) and `locate_project` via zoxide.
- files: crates/bp-tools/src/search.rs, crates/bp-tools/src/fuzzy.rs, crates/bp-tools/src/locate.rs, crates/bp-tools/desc/grep.txt, crates/bp-tools/desc/glob.txt
- entry: `GrepTool` (crates/bp-tools/src/search.rs:41), `GlobTool` (crates/bp-tools/src/search.rs:145), `FindFileTool` (crates/bp-tools/src/search.rs:212), `rank` (crates/bp-tools/src/fuzzy.rs:8), `LocateProject` (crates/bp-tools/src/locate.rs:9)
- tests: crates/bp-tools/src/search.rs (`grep_groups_by_file_and_respects_gitignore`, `find_file_is_fuzzy`)
- notes: `grep` includes hidden files, `glob`/`find_file` do not. Results cap at 100.

## lsp-diagnostics
After a write or edit, starts the language server and appends its errors to the tool result.
- files: crates/bp-tools/src/lsp.rs
- entry: `Lsp` (crates/bp-tools/src/lsp.rs:402), `Lsp::client_for` (crates/bp-tools/src/lsp.rs:429), `SERVERS` (crates/bp-tools/src/lsp.rs:39), `command_for` (crates/bp-tools/src/lsp.rs:54), `report` (crates/bp-tools/src/lsp.rs:142)
- tests: crates/bp-tools/src/lsp.rs (`report_matches_opencode`, `rust_root_is_the_workspace`)
- notes: A new server goes in both `SERVERS` and `command_for`. Built in bp-cli child.rs, not `builtins`.

## formatter
Runs the project's formatter on files the edit tools touched, only where the project opts in.
- files: crates/bp-tools/src/format.rs
- entry: `Formatter` (crates/bp-tools/src/format.rs:17), `Formatter::file` (crates/bp-tools/src/format.rs:22), `command_for` (crates/bp-tools/src/format.rs:47)
- tests: crates/bp-tools/src/format.rs (`opt_in_formatters_need_project_config`)
- notes: prettier/biome/ruff/swift-format need project config; 10 s timeout.

## project-profile
Detects the project's languages and offers `check`/`test` tools with filtered output, an `<env>` line and a workspace survey for the prompt.
- files: crates/bp-tools/src/profile.rs, crates/bp-tools/src/survey.rs
- entry: `detect` (crates/bp-tools/src/profile.rs:145), `filter_output` (crates/bp-tools/src/profile.rs:181), `CheckTool` (crates/bp-tools/src/profile.rs:271), `survey` (crates/bp-tools/src/survey.rs:53)
- tests: crates/bp-tools/src/profile.rs (`detects_by_marker_and_lockfile`, `rust_filter_keeps_errors_and_locations`), crates/bp-tools/src/survey.rs (`empty_small_and_multi_repo`)
- notes: Both go into the system prompt, so they must be deterministic for a tree. The survey has a 400 ms deadline.

## web-tools
`web_search` via a provider-side search on an Anthropic or Responses model; `web_fetch` turns a page into markdown and can answer a prompt from it.
- files: crates/bp-tools/src/web.rs
- entry: `WebSearchTool` (crates/bp-tools/src/web.rs:17), `WebFetchTool` (crates/bp-tools/src/web.rs:205), `pick` (crates/bp-tools/src/web.rs:332)
- tests: crates/bp-tools/src/web.rs (`fetched_html_becomes_markdown_and_is_cached`)
- notes: Chat-protocol providers cannot search. Fetch caches 16 pages for 15 min. desc/webfetch.txt is unused; the description is inline.

## skills
SKILL.md folders from project and user dirs (bp, Claude Code, OpenCode, Codex): listed in the prompt, loaded with `skill`, run as `/name args`.
- files: crates/bp-tools/src/skills.rs
- entry: `discover` (crates/bp-tools/src/skills.rs:59), `roots` (crates/bp-tools/src/skills.rs:36), `prompt_section` (crates/bp-tools/src/skills.rs:129), `invocation` (crates/bp-tools/src/skills.rs:168), `SkillTool` (crates/bp-tools/src/skills.rs:176)
- tests: crates/bp-tools/src/skills.rs (`discovery_prefers_the_project_and_invocation_carries_args`)
- notes: Project wins over user on a name clash; skills without a description are skipped.

## plan-mode
Plan mode blocks file changes except `.bp/plans/*.md` and reminds the model; switching to build announces once.
- files: crates/bp-tools/src/mode.rs, crates/bp-tools/prompts/plan.txt, crates/bp-tools/prompts/build-switch.txt
- entry: `Modes` (crates/bp-tools/src/mode.rs:28), `ModeHooks` (crates/bp-tools/src/mode.rs:73), `ModeHooks::before_tool` (crates/bp-tools/src/mode.rs:105), `is_plan_file` (crates/bp-tools/src/mode.rs:53)
- tests: crates/bp-tools/src/mode.rs (`plan_blocks_edits_except_plan_files_and_reminds`)
- notes: Only edit, write, apply_patch are gated; bash is not (not a sandbox). The reminder rides the latest user message to keep the prefix cached.

## tool-guards
The smart layer's policies: head-truncate tool output to a file, block repeated identical calls, repair bad calls into `invalid`, max steps, trace.
- files: crates/bp-tools/src/smart.rs
- entry: `Truncation` (crates/bp-tools/src/smart.rs:19), `DoomLoop` (crates/bp-tools/src/smart.rs:83), `Repair` (crates/bp-tools/src/smart.rs:118), `InvalidTool` (crates/bp-tools/src/smart.rs:139), `MaxSteps` (crates/bp-tools/src/smart.rs:178)
- tests: crates/bp-tools/src/smart.rs (`doom_loop_blocks_the_third_identical_call`, `repair_lowercases_and_routes_unknown_to_invalid`)
- notes: Truncation skips outputs already marked `truncated`. MaxSteps clears tools and sends the stop prompt as a synthetic user message.

## bench
The eval set: 17 tasks in six languages, a runner comparing bp and OpenCode, and a reference-fix soundness check.
- files: bench/run.py, bench/reference.sh, bench/RESULTS.md, bench/tasks
- entry: `main` (bench/run.py:129), `run_one` (bench/run.py:87), `agent_cmd` (bench/run.py:33), `sol` (bench/reference.sh:7)
- tests: bench/reference.sh (proves every task solvable)
- notes: A new task needs a fix in reference.sh. Results go to untracked bench/results/.

//! Child agents for the `task` tool: explore (read-only tools, OpenCode's
//! explore prompt) and general (everything but task, todowrite, question),
//! plus those the user defines in agent files (`bp_tools::agent_files`).
//! Each runs in its own session, tagged `task:<parent>` so lists hide it.

use async_trait::async_trait;
use bp_core::agent::SharedSession;
use bp_core::hooks::Hooks;
use bp_core::prompt::{self, PromptInput};
use bp_core::session::{self, Header, SessionFile};
use bp_core::tool::RunEnv;
use bp_core::{Agent, AgentSetup, Config, PendingInput, RetryPolicy};
use bp_llm::{Model, ThinkingLevel};
use bp_tools::agents::{oracle_description, ChildOutcome, Isolation, Progress, Subagents, EXPLORE_DESCRIPTION, EXPLORE_PROMPT, FORK_DESCRIPTION, GENERAL_DESCRIPTION, ORACLE_PROMPT};
use crate::worktree::WorktreeGuard;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

/// Steps a child may take before it must summarize.
const CHILD_MAX_STEPS: u32 = 60;

#[derive(Clone)]
pub struct Children {
    pub cfg: Config,
    pub model: Model,
    pub thinking: Option<ThinkingLevel>,
    pub cwd: PathBuf,
    pub env: Arc<RunEnv>,
    pub client: reqwest::Client,
    pub lsp: Option<Arc<bp_tools::lsp::Lsp>>,
    pub env_lines: Vec<String>,
    pub cli_tools: Vec<String>,
    /// The parent's `<workspace>` section: children scan no more than it.
    pub workspace: String,
    /// The parent's last request, once the parent exists: a fork starts
    /// from it.
    pub parent_sent: Arc<std::sync::OnceLock<bp_core::SentSlot>>,
    /// The model the `oracle` agent runs on (`None`: no oracle offered).
    pub oracle: Option<Model>,
    /// The session's background subagents, so a side conversation can read
    /// their progress (`task_result`), as the main one does.
    pub fleet: Arc<bp_tools::fleet::Fleet>,
    /// The user's agent files, read once at the start: the `task` tool's
    /// list is part of the cached prefix.
    pub custom: Vec<bp_tools::agent_files::AgentDef>,
    /// The parent's Reverse Mode: a subagent is held to the same gate.
    pub reverse: Arc<bp_tools::reverse::ReverseController>,
}

/// Models worth a second opinion, strongest first.
const ORACLE_PREFERENCE: &[&str] = &["claude-opus-5-5", "claude-opus-5", "gpt-6.1-sol", "gpt-5.6-sol", "claude-fable-5", "claude-opus-4-8", "claude-sonnet-5"];

/// The oracle's model: `oracle_model` when set, else the first of
/// `ORACLE_PREFERENCE` some provider offers.
pub fn pick_oracle(cfg: &Config, registry: &bp_llm::Registry) -> Option<Model> {
    if let Some(spec) = cfg.oracle_model.as_deref() {
        return cfg.resolve_model(spec, registry).map_err(|e| tracing::warn!("oracle_model {spec}: {e}")).ok();
    }
    let all = cfg.all_models();
    let spec = ORACLE_PREFERENCE.iter().find_map(|want| all.iter().map(|(s, _)| s).find(|s| s.split_once('/').is_some_and(|(_, id)| id == *want)))?;
    cfg.resolve_model(spec, registry).ok()
}

/// Opens a fork's part of the work, after the parent's conversation.
const FORK_HEAD: &str = "[You are a fork of the agent whose conversation is above, started by it for one part of the work. Do only this part. Your final answer goes back to the agent that started you (nothing else you write reaches it): say what you did, what you found and anything left open. You cannot start agents, ask the user questions or change the task list.]";

impl Children {
    fn requires_worktree(&self, kind: &str) -> bool {
        if self.cfg.isolate_agents != Some(true) || matches!(kind, "explore" | "oracle") { return false; }
        use bp_tools::agent_files::AgentTools;
        match self.custom.iter().find(|a| a.name == kind).map(|a| &a.tools) {
            Some(AgentTools::ReadOnly) => false,
            Some(AgentTools::Only(list)) => list.iter().any(|n| matches!(n.as_str(), "write" | "edit" | "apply_patch" | "bash" | "test" | "check")),
            _ => true,
        }
    }

    /// A fresh child gets its own checkout when requested. A resumed child
    /// follows its session's checkout, even when the caller omits isolation.
    fn checkout(&self, file: Option<&SessionFile>, entries: &[session::Entry], isolation: Option<Isolation>) -> anyhow::Result<Option<WorktreeGuard>> {
        let previous = entries.iter().rev().find_map(|e| match &e.body {
            session::EntryBody::Custom { kind, data } if kind == "task_worktree" => Some(data),
            _ => None,
        });
        if let Some(f) = file {
            if isolation.is_some_and(|i| (i == Isolation::Worktree) != previous.is_some()) {
                anyhow::bail!("a resumed child cannot change isolation; start a new task");
            }
            if let Some(data) = previous {
                let saved: bp_tools::fleet::Worktree = serde_json::from_value(data.clone())?;
                return WorktreeGuard::resume(&self.cwd, &saved).map(Some);
            }
            if std::fs::canonicalize(&f.header.cwd)? != self.cwd.canonicalize()? {
                anyhow::bail!("the previous task belongs to a different checkout");
            }
        }
        if isolation != Some(Isolation::Worktree) { return Ok(None); }
        let name = format!("agent-{}", session::new_session_id());
        Ok(Some(WorktreeGuard::enter(&self.cwd, Some(&name))?))
    }

    fn in_worktree(&self, wt: &WorktreeGuard) -> Self {
        let cwd = wt.work_cwd.clone();
        let profiles = bp_tools::profile::detect(&cwd);
        Self {
            env_lines: bp_tools::profile::env_line(&profiles, &cwd).into_iter().collect(),
            workspace: bp_tools::survey::survey(&cwd).section(),
            lsp: self.lsp.as_ref().map(|_| bp_tools::lsp::Lsp::new(cwd.clone(), std::time::Duration::from_secs(self.cfg.lsp.idle_shutdown_secs.unwrap_or(600)))),
            cwd,
            ..self.clone()
        }
    }

    /// A side conversation (`/side`): the session's last request as it was
    /// sent, a boundary, then the user's questions. Same model, system and
    /// tool list (so the provider serves the prefix from its cache), and the
    /// tools a general subagent has; nothing is kept, nothing compacts.
    pub fn side_agent(&self) -> Result<Agent, String> {
        let sent = self.parent_sent.get().and_then(|s| s.lock().unwrap().clone()).ok_or("no conversation yet: send a message first, then side <question>")?;
        let (mut tools, hooks, _files, _system) = self.tools_for("general", &sent.model);
        // Read the main session's background subagents, but do not start any.
        tools.add(self.task_result_tool());
        let mut messages = sent.context.to_vec();
        messages.push(bp_types::Message::user(crate::side::SIDE_BOUNDARY).synthetic());
        let ids = vec![None; messages.len()];
        let mut agent = Agent::new(AgentSetup {
            model: sent.model.clone(),
            thinking: sent.thinking,
            cwd: self.cwd.clone(),
            system: sent.system.clone(),
            tools,
            hooks,
            session: None,
            messages,
            env: self.env.clone(),
            instant_interrupt: true,
            retry: RetryPolicy::default(),
            client: self.client.clone(),
            compaction: bp_core::compact::Policy { auto: false, ..Default::default() },
            small_model: None,
            message_ids: ids,
            snapshots: None,
            title_prompt: None,
        });
        agent.request_tools = Some(sent.tools.clone());
        agent.cache_key = Some(sent.session_id.clone());
        Ok(agent)
    }

    /// An isolated lightweight agent for `/loop --quiet`: fresh context (never
    /// touches or bloats the main session transcript), read-only + shell check
    /// tools, no session persistence.
    pub fn isolated_loop_agent(&self) -> Agent {
        let model = self.current_model();
        let (mut tools, hooks, _files, system) = self.tools_for("explore", &model);
        tools.add(self.task_result_tool());
        Agent::new(AgentSetup {
            model,
            thinking: self.thinking,
            cwd: self.cwd.clone(),
            system,
            tools,
            hooks,
            session: None,
            messages: Vec::new(),
            env: self.env.clone(),
            instant_interrupt: true,
            retry: RetryPolicy::default(),
            client: self.client.clone(),
            compaction: bp_core::compact::Policy { auto: false, ..Default::default() },
            small_model: None,
            message_ids: Vec::new(),
            snapshots: None,
            title_prompt: None,
        })
    }

    /// The session's model now: its last request's (so `/model` reaches
    /// subagents), else the one it started on before any request went out.
    pub fn current_model(&self) -> Model {
        self.parent_sent.get().and_then(|s| s.lock().unwrap().clone()).map(|s| s.model.clone()).unwrap_or_else(|| self.model.clone())
    }

    /// `task_result` for the side conversation: read a background subagent's
    /// progress without the `task` tool that would start one.
    pub fn task_result_tool(&self) -> Arc<dyn bp_core::tool::Tool> {
        Arc::new(bp_tools::agents::TaskResultTool { fleet: self.fleet.clone() })
    }

    fn tools_for(&self, kind: &str, model: &Model) -> (bp_core::ToolRegistry, Vec<Arc<dyn Hooks>>, Vec<PathBuf>, String) {
        let state = bp_core::config::state_dir();
        let custom = self.custom.iter().find(|a| a.name == kind);
        let override_prompt = match kind {
            "explore" => Some(EXPLORE_PROMPT.to_string()),
            "oracle" => Some(ORACLE_PROMPT.to_string()),
            _ => custom.map(|a| a.prompt.clone()).filter(|p| !p.is_empty()),
        };
        let built = prompt::build(&PromptInput {
            prompt_name: &model.info.prompt,
            provider: &model.provider.name,
            model_id: &model.info.id,
            cwd: &self.cwd,
            env_lines: self.env_lines.clone(),
            cli_tools: self.cli_tools.clone(),
            mcp_instructions: Vec::new(),
            override_prompt,
            fixed: Vec::new(),
            today: crate::setup::today(),
        });
        let b = bp_tools::builtins(bp_tools::BuiltinOptions {
            tmp_dir: state.join("tmp"),
            truncate_dir: self.env.truncate_dir.clone(),
            max_steps: CHILD_MAX_STEPS,
            doom_loop_threshold: self.cfg.doom_loop_threshold.unwrap_or(3) as usize,
            diagnostics: self.lsp.clone().map(|l| l as Arc<dyn bp_tools::fs_tools::Diagnostics>),
            formatter: (self.cfg.format != Some(false)).then(|| Arc::new(bp_tools::format::Formatter)),
            apply_patch: model.info.edit_tool == "apply_patch",
            web_search: bp_core::config::registry().ok().and_then(|r| bp_tools::web::pick(&self.cfg, &r)),
            instruction_files: built.instruction_files.clone(),
            cwd: self.cwd.clone(),
            check_command: self.cfg.profile.check.clone(),
            test_command: self.cfg.profile.test.clone(),
            subagents: None,
            skills: Default::default(),
            fleet: None,
            questions: None,
            reverse: self.reverse.clone(),
        });
        let mut tools = b.tools;
        use bp_tools::agent_files::AgentTools;
        let read_only = matches!(kind, "explore" | "oracle") || custom.is_some_and(|a| a.tools == AgentTools::ReadOnly);
        let only = custom.and_then(|a| match &a.tools { AgentTools::Only(l) => Some(l), _ => None });
        let keep: &[&str] = if read_only { &["read", "grep", "glob", "find_file", "bash", "web_search", "web_fetch", "invalid"] } else { &[] };
        for name in tools.names() {
            let general_drops = matches!(name.as_str(), "task" | "todowrite" | "question" | "schedule" | "schedule_list" | "schedule_cancel");
            let drop = if read_only { !keep.contains(&name.as_str()) } else if let Some(l) = only { general_drops || (name != "invalid" && !l.contains(&name)) } else { general_drops };
            if drop {
                tools.remove(&name);
            }
        }
        let mut hooks = b.hooks;
        hooks.push(self.env.budget.clone());
        (tools, hooks, built.instruction_files, format!("{}\n\n{}", built.text, self.workspace))
    }
}

#[async_trait]
impl Subagents for Children {
    fn kinds(&self) -> Vec<(String, String)> {
        let mut kinds = vec![("explore".into(), EXPLORE_DESCRIPTION.into()), ("general".into(), GENERAL_DESCRIPTION.into()), ("fork".into(), FORK_DESCRIPTION.into())];
        if let Some(m) = &self.oracle {
            kinds.push(("oracle".into(), oracle_description(&m.label())));
        }
        kinds.extend(self.custom.iter().map(|a| (a.name.clone(), a.description.clone())));
        for (name, description) in &mut kinds {
            if self.requires_worktree(name) {
                description.push_str(" This session requires an independent worktree for this kind of task. No uncommitted parent files are included.");
            }
        }
        kinds
    }

    async fn run(&self, kind: &str, prompt: &str, task_id: Option<&str>, parent: &str, isolation: Option<Isolation>, cancel: CancellationToken, progress: Arc<dyn Fn(Progress) + Send + Sync>) -> Result<ChildOutcome, String> {
        // A fork: the parent's last request as it was sent, then its part.
        let fork = if kind == "fork" {
            if task_id.is_some() {
                return Err("a fork cannot be resumed once finished (its start is the parent's context of that moment); start a new fork".into());
            }
            let sent = self.parent_sent.get().and_then(|s| s.lock().unwrap().clone()).ok_or("no parent context to fork from yet")?;
            Some(sent)
        } else {
            None
        };
        // The oracle: another model, read-only, told where the asker is.
        let oracle = (kind == "oracle").then(|| self.oracle.clone()).flatten();
        if kind == "oracle" && oracle.is_none() {
            return Err("no oracle model is available (set oracle_model)".into());
        }
        // explore/general run on the session's current model, not the one it
        // started on — `/model` switches the subagents too. (A fork already
        // carries the parent's last-request model; the oracle its own.)
        // A user's agent may name its own model.
        let own = match self.custom.iter().find(|a| a.name == kind).and_then(|a| a.model.as_deref()) {
            Some(spec) => Some(bp_core::config::registry().and_then(|r| self.cfg.resolve_model(spec, &r)).map_err(|e| format!("agent {kind}: model {spec}: {e:#}"))?),
            None => None,
        };
        let model = fork.as_ref().map(|s| s.model.clone()).or_else(|| oracle.clone()).or_else(|| own.clone()).unwrap_or_else(|| self.current_model());
        let isolation = if self.requires_worktree(kind) {
            Some(Isolation::Worktree)
        } else if task_id.is_none() {
            isolation.or_else(|| self.custom.iter().find(|a| a.name == kind).and_then(|a| a.isolation))
        } else { isolation };
        let owner = self.clone();
        let resume = task_id.map(str::to_owned);
        let parent_id = parent.to_string();
        let (existing, entries, guard) = tokio::task::spawn_blocking(move || -> Result<_, String> {
            let (file, entries) = if let Some(id) = resume.as_deref() {
                let p = session::find_by_id(id).ok_or_else(|| format!("no subagent session {id}"))?;
                let (f, entries) = SessionFile::open(&p).map_err(|e| e.to_string())?;
                if f.header.parent_session.as_deref() != Some(&parent_id) {
                    return Err("task_id must identify one of this session's own children".into());
                }
                (Some(f), entries)
            } else { (None, Vec::new()) };
            let guard = owner.checkout(file.as_ref(), &entries, isolation).map_err(|e| format!("child checkout: {e:#}"))?;
            Ok((file, entries, guard))
        }).await.map_err(|e| e.to_string())??;
        let isolated = guard.as_ref().map(|wt| self.in_worktree(wt));
        let child = isolated.as_ref().unwrap_or(self);
        let (tools, mut hooks, _files, system) = child.tools_for(if fork.is_some() { "general" } else { kind }, &model);
        if let Some(w) = &guard {
            hooks.push(Arc::new(crate::worktree::IsolatedFiles { root: w.worktree_path.clone(), cwd: child.cwd.clone() }));
        }
        let system = fork.as_ref().map(|s| s.system.clone()).unwrap_or(system);
        let (mut messages, mut ids) = session::build_context_with_ids(&session::branch(&entries, None));
        let fix = session::missing_tool_results(&messages);
        ids.extend(fix.iter().map(|_| None));
        messages.extend(fix);
        let mut file = match existing {
            Some(f) => f,
            None => SessionFile::create_with(Header {
                kind: "session".into(),
                version: session::VERSION,
                id: session::new_session_id(),
                timestamp: session::now(),
                cwd: child.cwd.to_string_lossy().into_owned(),
                git_root: bp_core::config::git_root(&child.cwd).map(|p| p.to_string_lossy().into_owned()),
                git_branch: guard.as_ref().map(|wt| wt.branch.clone()),
                parent_session: Some(parent.to_string()),
                forked_from: None,
                origin: Some(format!("task:{parent}")),
            })
            .map_err(|e| e.to_string())?,
        };
        if let Some(wt) = &guard {
            let info = wt.info();
            file.append(session::EntryBody::Custom { kind: "task_worktree".into(), data: serde_json::json!(info) }).map_err(|e| e.to_string())?;
            progress(Progress::Worktree(info));
        }
        let child_id = file.header.id.clone();
        let shared: SharedSession = Arc::new(Mutex::new(file));
        if let Some(s) = &fork {
            messages = s.context.to_vec();
            ids = vec![None; messages.len()];
        }
        let mut agent = Agent::new(AgentSetup {
            model: model.clone(),
            thinking: fork.as_ref().map(|s| s.thinking).unwrap_or(if oracle.is_some() || own.is_some() { None } else { self.thinking }),
            cwd: child.cwd.clone(),
            system,
            tools,
            hooks,
            session: Some(shared),
            messages,
            env: self.env.clone(),
            instant_interrupt: true,
            retry: RetryPolicy::default(),
            client: self.client.clone(),
            compaction: Default::default(),
            small_model: None,
            message_ids: ids,
            snapshots: None,
            title_prompt: None,
        });
        let prompt = match &fork {
            Some(s) => {
                agent.request_tools = Some(s.tools.clone());
                agent.cache_key = Some(s.session_id.clone());
                agent.publish_context();
                format!("{FORK_HEAD}\n\n{prompt}")
            }
            None if oracle.is_some() && task_id.is_none() => {
                let tail = self.parent_sent.get().and_then(|s| s.lock().unwrap().clone()).map(|s| crate::goal::transcript_tail(&s.context, 40_000)).unwrap_or_default();
                format!("{prompt}\n\n<conversation-so-far>\nThe end of the asking agent's conversation with the user:\n{tail}</conversation-so-far>")
            }
            None => prompt.to_string(),
        };
        let prompt = if let Some(wt) = &guard {
            format!("{}\n\n[Isolated Git worktree: {}. Your working directory is {}. It starts at {} without the parent's uncommitted files. Use paths relative to this checkout even if inherited history refers to a different checkout. Keep all edits here. Leave changes for the parent to review, do not merge them.]",
                prompt, wt.worktree_path.display(), child.cwd.display(), wt.base_head)
        } else { prompt };
        let h = agent.handle();
        progress(Progress::Started { session: child_id.clone(), handle: h.clone() });
        // What it does, for the parent's panel: the tool it runs, its context.
        let mut events = h.subscribe();
        let reporter = progress.clone();
        let watch_events = tokio::spawn(async move {
            loop {
                match events.recv().await {
                    Ok(bp_types::AgentEvent::ToolExecutionStart { name, args, .. }) => reporter(Progress::Activity(activity(&name, &args))),
                    Ok(bp_types::AgentEvent::MessageStart { .. }) => reporter(Progress::Activity("thinking".into())),
                    Ok(bp_types::AgentEvent::MessageEnd { message }) => {
                        if let Some(u) = message.meta.usage {
                            reporter(Progress::Tokens(u.context_tokens()));
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => return,
                    _ => {}
                }
            }
        });
        h.set_parent_cancel(cancel);
        let out = agent.run_until_idle(PendingInput::new(prompt.as_str())).await;
        watch_events.abort();
        if let Some(wt) = guard {
            bp_tools::terminals::global().shutdown_owner(&child_id).await;
            if let Some(lsp) = &child.lsp { lsp.shutdown_all().await; }
            let info = tokio::task::spawn_blocking(move || wt.finish_child()).await.map_err(|e| e.to_string())?;
            agent.handle().append_custom("task_worktree", serde_json::json!(info));
            progress(Progress::Worktree(info));
        }
        let tokens = out.usage.context_tokens();
        match out.reason {
            bp_types::TurnEndReason::Aborted => Err("aborted".into()),
            bp_types::TurnEndReason::Error => Err("the subagent's model request failed".into()),
            reason => {
                let text = agent.messages.iter().rev().find(|m| m.role == bp_types::Role::Assistant && !m.text().trim().is_empty()).map(|m| m.text()).unwrap_or_default();
                Ok(ChildOutcome { session: child_id, text, tokens, incomplete: reason == bp_types::TurnEndReason::MaxSteps })
            }
        }
    }
}

/// A running child's current step in a few words: "bash cargo test",
/// "edit src/lib.rs".
fn activity(name: &str, args: &serde_json::Value) -> String {
    let arg = ["command", "filePath", "pattern", "query", "url"].iter().find_map(|k| args.get(*k).and_then(|v| v.as_str())).unwrap_or("");
    let arg: String = arg.lines().next().unwrap_or("").chars().take(60).collect();
    if arg.is_empty() { name.to_string() } else { format!("{name} {arg}") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn concurrent_isolated_writers_keep_separate_checkouts_and_resume_in_place() {
        use bp_core::{testkit, Tool, ToolCtx};
        use bp_tools::agents::TaskTool;
        use serde_json::json;

        let home = tempfile::tempdir().unwrap();
        let _g = session::tests_env::home(home.path());
        let repo = tempfile::tempdir().unwrap();
        crate::worktree::tests::init_repo(repo.path());
        std::fs::write(repo.path().join("a.txt"), "parent change").unwrap();
        let mock = testkit::Mock::default();
        let model = testkit::model(&mock.serve().await);
        mock.respond_with(|r| {
            let users = testkit::user_texts(r);
            if users.len() == 1 && !r["messages"].as_array().unwrap().iter().any(|m| m["role"] == "tool") {
                let name = users[0].lines().find(|s| matches!(*s, "one" | "two")).unwrap();
                testkit::call("w", "write", json!({"filePath":"a.txt","content":name}))
            } else { testkit::text("ready") }
        });
        let fleet = bp_tools::fleet::Fleet::new();
        let env = Arc::new(RunEnv::default());
        let child = Arc::new(Children {
            cfg: Config::default(), model, thinking: None, cwd: repo.path().to_path_buf(), env: env.clone(),
            client: reqwest::Client::new(), lsp: None, env_lines: vec![], cli_tools: vec![], workspace: String::new(),
            parent_sent: Default::default(), oracle: None, fleet: fleet.clone(), custom: vec![],
            reverse: bp_tools::reverse::ReverseController::new(repo.path().to_path_buf(), false),
        });
        let tool = TaskTool { agents: child, fleet: fleet.clone() };
        let ctx = ToolCtx { cwd: repo.path().into(), session_id: "parent".into(), call_id: "t".into(), cancel: CancellationToken::new(), steered: CancellationToken::new(), env };
        let args = |s| json!({"prompt":s, "subagent_type":"general","description":"write","isolation":"worktree","run_in_background":false});
        let (a, b) = tokio::join!(tool.execute(args("one"), &ctx), tool.execute(args("two"), &ctx));
        assert!(!a.is_error && !b.is_error, "{a:?} {b:?}");
        assert_eq!(std::fs::read_to_string(repo.path().join("a.txt")).unwrap(), "parent change");
        assert_ne!(a.metadata["worktree"]["branch"], b.metadata["worktree"]["branch"]);
        for (result, expected) in [(&a, "one"), (&b, "two")] {
            let wt = &result.metadata["worktree"];
            assert_eq!(wt["overlaps"], json!(["a.txt"]));
            let dir = std::path::Path::new(wt["cwd"].as_str().unwrap());
            assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), expected);
            assert!(fleet.preview(result.metadata["agent"].as_str().unwrap()).unwrap().contains("Isolated worktree"));
        }
        let resumed = tool.execute(json!({"prompt":"check","subagent_type":"general","task_id":a.metadata["agent"],"run_in_background":false}), &ctx).await;
        assert!(!resumed.is_error, "{resumed:?}");
        assert_eq!(resumed.metadata["worktree"]["path"], a.metadata["worktree"]["path"]);
        assert_eq!(resumed.metadata["task_id"], a.metadata["task_id"]);
    }

    #[test]
    fn child_tools_follow_the_model_used_for_the_child() {
        let cfg = Config::parse("[provider.p]\nbase_url = \"http://example.test/v1\"\nmodels = [\"deepseek-v4.1-flash\", \"gpt-5.6-sol\"]\n").unwrap();
        let registry = bp_llm::Registry::builtin();
        let original = cfg.resolve_model("p/deepseek-v4.1-flash", &registry).unwrap();
        let switched = cfg.resolve_model("p/gpt-5.6-sol", &registry).unwrap();
        let temp = tempfile::tempdir().unwrap();
        let children = Children {
            cfg, model: original, thinking: None, cwd: temp.path().to_path_buf(), env: Arc::new(Default::default()),
            client: reqwest::Client::new(), lsp: None, env_lines: vec![], cli_tools: vec![], workspace: String::new(),
            parent_sent: Default::default(), oracle: None, fleet: bp_tools::fleet::Fleet::new(), custom: vec![],
            reverse: bp_tools::reverse::ReverseController::new(temp.path().to_path_buf(), false),
        };
        let tools = children.tools_for("general", &switched).0;
        assert!(tools.contains("apply_patch"));
        assert!(!tools.contains("edit"));
    }

    #[tokio::test]
    async fn a_subagent_is_held_to_the_parents_reverse_gate() {
        use bp_core::hooks::{ToolCallView, ToolGate};
        let cfg = Config::parse("[provider.p]\nbase_url = \"http://example.test/v1\"\nmodels = [\"deepseek-v4.1-flash\"]\n").unwrap();
        let model = cfg.resolve_model("p/deepseek-v4.1-flash", &bp_llm::Registry::builtin()).unwrap();
        let temp = tempfile::tempdir().unwrap();
        let children = Children {
            cfg, model: model.clone(), thinking: None, cwd: temp.path().to_path_buf(), env: Arc::new(Default::default()),
            client: reqwest::Client::new(), lsp: None, env_lines: vec![], cli_tools: vec![], workspace: String::new(),
            parent_sent: Default::default(), oracle: None, fleet: bp_tools::fleet::Fleet::new(), custom: vec![],
            reverse: bp_tools::reverse::ReverseController::new(temp.path().to_path_buf(), true),
        };
        let hooks = children.tools_for("general", &model).1;
        let msg = bp_types::Message::assistant(vec![]);
        let args = serde_json::json!({"command": "cat > client.py <<EOF\nx\nEOF"});
        let call = ToolCallView { id: "1", name: "bash", args: &args, message: &msg, part_index: 0 };
        let mut blocked = false;
        for h in &hooks {
            blocked |= matches!(h.before_tool(&call).await, ToolGate::Block(_));
        }
        assert!(blocked, "the gate is not locked: a subagent may not write the deliverable through bash");
    }

    #[test]
    fn agent_files_are_offered_with_their_tools_and_prompt() {
        use bp_tools::agent_files::{AgentDef, AgentTools};
        let cfg = Config::parse("[provider.p]\nbase_url = \"http://example.test/v1\"\nmodels = [\"deepseek-v4.1-flash\"]\n").unwrap();
        let model = cfg.resolve_model("p/deepseek-v4.1-flash", &bp_llm::Registry::builtin()).unwrap();
        let temp = tempfile::tempdir().unwrap();
        let def = |name: &str, tools| AgentDef { name: name.into(), description: format!("{name} things"), model: None, tools, isolation: None, prompt: format!("You are {name}."), path: PathBuf::new() };
        let children = Children {
            cfg, model: model.clone(), thinking: None, cwd: temp.path().to_path_buf(), env: Arc::new(Default::default()),
            client: reqwest::Client::new(), lsp: None, env_lines: vec![], cli_tools: vec![], workspace: String::new(),
            parent_sent: Default::default(), oracle: None, fleet: bp_tools::fleet::Fleet::new(),
            reverse: bp_tools::reverse::ReverseController::new(temp.path().to_path_buf(), false),
            custom: vec![def("scout", AgentTools::ReadOnly), def("fixer", AgentTools::Only(vec!["read".into(), "edit".into(), "task".into()])), def("helper", AgentTools::General)],
        };
        let kinds: Vec<String> = children.kinds().into_iter().map(|(n, _)| n).collect();
        assert_eq!(kinds, ["explore", "general", "fork", "scout", "fixer", "helper"]);
        let (scout, _, _, system) = children.tools_for("scout", &model);
        assert!(scout.contains("read") && !scout.contains("edit"));
        assert!(system.starts_with("You are scout."), "{}", &system[..40]);
        let fixer = children.tools_for("fixer", &model).0;
        let mut names = fixer.names();
        names.sort();
        assert_eq!(names, ["edit", "read"], "only what it lists, and never task");
        let helper = children.tools_for("helper", &model).0;
        assert!(helper.contains("bash") && helper.contains("edit") && !helper.contains("task"));
    }
}

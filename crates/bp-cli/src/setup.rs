//! Assemble an agent from config and flags; shared by every run mode.

use anyhow::{Context, Result};
use bp_core::agent::SharedSession;
use bp_core::config::{self, Config};
use bp_core::hooks::Hooks;
use bp_core::lifecycle::Lifecycle;
use bp_core::prompt::{self, PromptInput};
use bp_core::session::{self, SessionFile};
use bp_core::tool::RunEnv;
use bp_core::{Agent, AgentSetup, RetryPolicy};
use bp_llm::ThinkingLevel;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Default)]
pub struct SetupOptions {
    pub cwd: PathBuf,
    pub model: Option<String>,
    pub thinking: Option<String>,
    pub no_tools: bool,
    pub system_file: Option<PathBuf>,
    pub no_session: bool,
    pub continue_last: bool,
    pub resume: Option<String>,
    pub max_steps: Option<u32>,
    /// Hard USD budget cap (`--max-cost`).
    pub max_cost: Option<f64>,
    pub origin: Option<String>,
    /// A UI is attached (offers the question tool).
    pub interactive: bool,
    /// Offer the question tool without a UI: `--rpc`, whose client answers.
    pub ask_user: bool,
    pub isolate_agents: bool,
    /// Load the resumed session without opening it: nothing is written to
    /// it, no MCP server, hook or snapshot starts. For asking a closed
    /// session (`/ask`).
    pub read_only: bool,
    /// Start in Reverse Mode (`--reverse`).
    pub reverse_mode: bool,
    /// Start in read-only Plan Mode (blocks write/edit/apply_patch).
    pub plan_mode: bool,
}

pub struct Built {
    pub agent: Agent,
    pub lifecycle: Option<Arc<Lifecycle>>,
    pub session_path: Option<PathBuf>,
    pub resumed: bool,
    /// Pending messages a previous run left undelivered, oldest first.
    pub restored_pending: Vec<bp_core::PendingInput>,
    /// The last user prompt, when the previous run never answered it.
    pub unanswered: Option<bp_core::PendingInput>,
    pub lsp: Option<Arc<bp_tools::lsp::Lsp>>,
    pub modes: Arc<bp_tools::mode::Modes>,
    pub reverse: Arc<bp_tools::reverse::ReverseController>,
    pub questions: Option<Arc<bp_tools::agents::Questions>>,
    pub mcp: Arc<bp_tools::mcp::Mcp>,
    /// Background subagents: attach a delivery, show them, stop them at exit.
    pub fleet: Arc<bp_tools::fleet::Fleet>,
    /// Skills found at start: `/name` runs one.
    pub skills: Arc<Vec<bp_tools::skills::Skill>>,
    /// Builds subagents and side conversations (`/side`).
    pub children: Arc<crate::child::Children>,
    /// Hard USD budget guardrail (`--max-cost` / `/budget`).
    pub budget: Arc<bp_core::budget::Budget>,
}

/// Modern CLI tools on PATH worth telling the model about: ones it runs
/// itself, not interactive ones (fzf, zoxide, bat) made for people.
pub fn installed_cli_tools() -> Vec<String> {
    const CANDIDATES: &[&str] = &["rg", "fd", "uv", "bun", "jq", "yq", "sd", "ast-grep", "gh", "shellcheck"];
    let path = std::env::var_os("PATH").unwrap_or_default();
    let dirs: Vec<PathBuf> = std::env::split_paths(&path).collect();
    CANDIDATES
        .iter()
        .filter(|c| dirs.iter().any(|d| d.join(c).is_file()))
        .map(|c| c.to_string())
        .collect()
}

/// When the day has changed since the session began, the model is told
/// the date at the end of each request — the system prompt keeps the day
/// it started with, so the cached prefix holds.
struct DateNote {
    started: String,
}

#[async_trait::async_trait]
impl Hooks for DateNote {
    async fn prepare_request(&self, req: &mut bp_core::hooks::TurnRequest, _history: &[bp_types::Message]) {
        let now = today();
        if !self.started.is_empty() && now != self.started {
            req.tail.push(bp_types::Message::user(format!("<system-reminder>Today's date is now {now} (this conversation began on {}).</system-reminder>", self.started)).synthetic());
        }
    }
}

pub fn today() -> String {
    chrono::Local::now().format("%a %b %d %Y").to_string()
}

/// The session file `--resume` names: a path, an id (or its prefix), else
/// the one session whose title holds it.
pub(crate) fn resume_path(id: &str) -> Result<PathBuf> {
    if Path::new(id).is_file() {
        return Ok(PathBuf::from(id));
    }
    if let Some(p) = session::find_by_id(id) {
        return Ok(p);
    }
    // Fall back to keyword search on session titles.
    bp_core::index::sync()?;
    let hits = bp_core::index::find_by_keyword(id)?;
    match hits.len() {
        0 => anyhow::bail!("no session matching {id:?}"),
        1 => {
            let (sid, _, _) = hits.into_iter().next().unwrap();
            session::find_by_id(&sid).with_context(|| format!("session {sid} not found on disk"))
        }
        _ => {
            eprintln!("Ambiguous — multiple sessions match {id:?}:");
            for (sid, title, cwd) in &hits {
                eprintln!("  {}  {}  ({})", &sid[..sid.len().min(13)], title, cwd);
            }
            anyhow::bail!("please be more specific");
        }
    }
}

/// Copy the visible conversation, not executable pending inputs, undo
/// points, live goals, or references into a different snapshot store.
pub fn fork_session(source: &Path, cwd: &Path, title: Option<&str>, origin: Option<String>) -> Result<String> {
    use session::EntryBody;
    let (mut header, entries) = session::read(source)?;
    let path = session::branch(&entries, None);
    let same = Path::new(&header.cwd) == cwd;
    header.forked_from = Some(header.id);
    header.parent_session = None;
    header.id = session::new_session_id();
    header.timestamp = session::now();
    header.origin = origin;
    header.cwd = cwd.to_string_lossy().into_owned();
    if !same {
        header.git_root = config::git_root(cwd).map(|r| r.to_string_lossy().into_owned());
        header.git_branch = None;
    }
    let mut file = SessionFile::create_with(header)?;
    if let Some((text, date)) = session::stored_system(&path).filter(|_| same) {
        file.append(EntryBody::Custom { kind: "system".into(), data: serde_json::json!({"text":text,"date":date}) })?;
    }
    for message in session::build_context(&path) {
        file.append(EntryBody::Message { message })?;
    }
    if let Some(model) = session::last_model(&path) {
        if let Some((provider, model)) = model.split_once('/') {
            file.append(EntryBody::ModelChange { provider: provider.to_string(), model: model.to_string() })?;
        }
    }
    if let Some(level) = session::last_thinking(&path) {
        file.append(EntryBody::Custom { kind: "thinking".into(), data: serde_json::json!({"level":level}) })?;
    }
    if let Some(title) = title {
        file.append(EntryBody::Title { title: title.to_string(), source: "user".into() })?;
    }
    Ok(file.header.id)
}

pub fn build(o: &SetupOptions) -> Result<Built> {
    let resume = o.resume.as_deref().map(resume_path).transpose()?;
    // A resumed session goes back to the project it ran in, wherever bp was
    // started from: its tools, config and AGENTS.md are that project's.
    let home = resume.as_deref().and_then(|p| session::read_header(p).ok()).map(|h| PathBuf::from(h.cwd)).filter(|d| d.is_dir());
    let cwd = std::fs::canonicalize(home.as_deref().unwrap_or(&o.cwd)).with_context(|| format!("cwd {}", o.cwd.display()))?;
    let mut cfg = Config::load(&cwd)?;
    if o.isolate_agents { cfg.isolate_agents = Some(true); }
    crate::goal::set_auto_max_turns(cfg.auto_max_turns);
    let registry = config::registry()?;
    let spec = match &o.model {
        Some(m) => m.clone(),
        None => cfg.default_model()?.to_string(),
    };
    let mut model = cfg.resolve_model(&spec, &registry)?;
    let small_model = match &cfg.small_model {
        Some(sm) => Some(cfg.resolve_model(sm, &registry)?),
        None => None,
    };
    if !model.info.known {
        tracing::warn!("model {} is not in models.toml; using defaults", model.info.id);
    }
    let mut thinking = o.thinking.as_deref().map(|t| ThinkingLevel::parse(t).with_context(|| format!("unknown thinking level {t:?}"))).transpose()?.or(cfg.thinking_level());

    // Session: resume, continue, or create.
    let mut messages = Vec::new();
    let mut message_ids = Vec::new();
    let mut resumed = false;
    let mut restored_pending = Vec::new();
    let mut undo_points = Vec::new();
    let mut unanswered = None;
    let mut read_only_id = None;
    let mut last_model = None;
    let mut last_thinking = None;
    let mut stored_system: Option<(String, String)> = None;
    let mut noted_prefix = None;
    let session: Option<SharedSession> = if o.no_session {
        None
    } else {
        let existing = if resume.is_some() {
            resume.clone()
        } else if o.continue_last {
            session::list_for_cwd(&cwd).into_iter().next()
        } else {
            None
        };
        match existing {
            Some(p) if o.read_only => {
                let (header, entries) = session::read(&p)?;
                let path = session::branch(&entries, entries.last().map(|e| e.id.as_str()));
                last_model = session::last_model(&path);
                last_thinking = session::last_thinking(&path);
                stored_system = session::stored_system(&path);
                noted_prefix = session::last_prefix(&path);
                (messages, message_ids) = session::build_context_with_ids(&path);
                let fix = session::missing_tool_results(&messages);
                message_ids.extend(fix.iter().map(|_| None));
                messages.extend(fix);
                read_only_id = Some((header.id, p));
                resumed = true;
                None
            }
            Some(p) => {
                let (mut f, entries) = SessionFile::open(&p)?;
                let path = session::branch(&entries, f.leaf.as_deref());
                last_model = session::last_model(&path);
                last_thinking = session::last_thinking(&path);
                stored_system = session::stored_system(&path);
                noted_prefix = session::last_prefix(&path);
                (messages, message_ids) = session::build_context_with_ids(&path);
                undo_points = session::undo_points(&path);
                // A run that died mid-tool: answer the calls so the history
                // is valid, and close the turn.
                let fix = session::missing_tool_results(&messages);
                if !fix.is_empty() {
                    for m in fix {
                        let id = f.append(session::EntryBody::Message { message: m.clone() })?.id;
                        messages.push(m);
                        message_ids.push(Some(id));
                    }
                    f.append(session::EntryBody::TurnEnd {
                        reason: bp_types::TurnEndReason::Aborted,
                        steps: 0,
                        usage: Default::default(),
                        duration_ms: 0,
                        model: String::new(),
                    })?;
                }
                restored_pending = session::undelivered_pending(&entries);
                for pending in &restored_pending {
                    f.append(session::EntryBody::PendingDone { client_id: pending.client_id.clone(), result: "restored".into() })?;
                }
                unanswered = session::unanswered_prompt(&messages).map(|m| {
                    let mut pending = bp_core::PendingInput::new(m.text());
                    pending.images = m.parts.iter().filter_map(|p| match p {
                        bp_types::Part::Image { path, mime } => Some((path.clone(), mime.clone())),
                        _ => None,
                    }).collect();
                    pending
                });
                resumed = true;
                Some(Arc::new(Mutex::new(f)))
            }
            None => Some(Arc::new(Mutex::new(SessionFile::create(&cwd, o.origin.clone())?))),
        }
    };
    // … and the thinking level last set in it, unless one is asked for.
    if o.thinking.is_none() {
        if let Some(l) = last_thinking.as_deref().and_then(ThinkingLevel::parse) {
            thinking = Some(l);
        }
    }
    // A resumed session goes on with the model it last switched to or
    // answered with (unless one is asked for, or it is gone from the config).
    if resumed && o.model.is_none() {
        if let Some(m) = last_model.and_then(|spec| cfg.resolve_model(&spec, &registry).ok()) {
            model = m;
        }
    }
    let session_path = session.as_ref().map(|s| s.lock().unwrap().path.clone()).or_else(|| read_only_id.as_ref().map(|(_, p)| p.clone()));
    let session_id = session
        .as_ref()
        .map(|s| s.lock().unwrap().header.id.clone())
        .or_else(|| read_only_id.as_ref().map(|(id, _)| id.clone()))
        .unwrap_or_else(session::new_session_id);

    let state = config::state_dir();
    let budget = Arc::new(bp_core::budget::Budget::new(o.max_cost));
    let env = Arc::new(RunEnv {
        budget: budget.clone(),
        shims_dir: crate::shims::ensure(&state.join("shims")),
        truncate_dir: state.join("truncate"),
        has_task_tool: false,
    });

    let override_prompt = match &o.system_file {
        Some(p) => Some(std::fs::read_to_string(p).with_context(|| format!("reading {}", p.display()))?),
        None => None,
    };
    let profiles = bp_tools::profile::detect(&cwd);
    let env_lines: Vec<String> = bp_tools::profile::env_line(&profiles, &cwd).into_iter().collect();
    let skills = Arc::new(if cfg.skills == Some(false) || o.no_tools { Vec::new() } else { bp_tools::skills::discover(&cwd) });
    let memory = cfg.memory != Some(false) && !o.no_tools;
    let mut built_prompt = prompt::build(&PromptInput {
        prompt_name: &model.info.prompt,
        provider: &model.provider.name,
        model_id: &model.info.id,
        cwd: &cwd,
        env_lines: env_lines.clone(),
        cli_tools: installed_cli_tools(),
        mcp_instructions: Vec::new(),
        override_prompt,
        fixed: if memory { vec![bp_core::memory::GUIDE.to_string()] } else { Vec::new() },
        today: today(),
    });
    // What the workspace is like (empty, small, huge or many repositories),
    // and how to work in it.
    let workspace = bp_tools::survey::survey(&cwd).section();
    built_prompt.text.push_str("\n\n");
    built_prompt.text.push_str(&workspace);
    if let Some(section) = bp_tools::skills::prompt_section(&skills) {
        built_prompt.text.push_str("\n\n");
        built_prompt.text.push_str(&section);
    }
    if memory {
        built_prompt.text.push_str("\n\n");
        built_prompt.text.push_str(&bp_core::memory::prompt_section(&cwd));
    }
    // A resumed session keeps the system prompt it started with, word for
    // word (date, workspace survey, memory index and all), so its cached
    // prefix still holds; a new one notes its own for later resumes.
    let (system_text, session_date) = match stored_system.clone().filter(|_| o.system_file.is_none()) {
        Some(kept) => kept,
        None => (built_prompt.text.clone(), today()),
    };
    if stored_system.is_none() && !o.read_only {
        if let Some(s) = &session {
            s.lock().unwrap().append(session::EntryBody::Custom { kind: "system".into(), data: serde_json::json!({"text": system_text, "date": session_date}) })?;
        }
    }

    let client = reqwest::Client::builder()
        // Gateways (OpenCode Go among them) want a client named, not a library.
        .user_agent(concat!("bp/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(std::time::Duration::from_secs(30))
        .pool_idle_timeout(std::time::Duration::from_secs(90))
        .build()?;
    let lsp = (cfg.lsp.enabled != Some(false))
        .then(|| bp_tools::lsp::Lsp::new(cwd.clone(), std::time::Duration::from_secs(cfg.lsp.idle_shutdown_secs.unwrap_or(600))));
    if let Some(l) = &lsp {
        use bp_tools::profile::Lang;
        l.prewarm(profiles.iter().map(|p| p.root.join(match p.lang { Lang::TypeScript => "_.ts", Lang::Python => "_.py", Lang::Go => "_.go", Lang::Rust => "_.rs", Lang::Swift => "_.swift", Lang::Flutter | Lang::Dart => "_.dart" })).collect());
    }
    let questions = (o.interactive || o.ask_user).then(|| Arc::new(bp_tools::agents::Questions::default()));
    let fleet = bp_tools::fleet::Fleet::new();
    let parent_sent: Arc<std::sync::OnceLock<_>> = Arc::default();
    // The task tool's subagents, and the TUI's side conversations.
    let reverse = bp_tools::reverse::ReverseController::new(cwd.clone(), o.reverse_mode);
    let children = Arc::new(crate::child::Children {
        cfg: cfg.clone(),
        model: model.clone(),
        thinking,
        cwd: cwd.clone(),
        env: env.clone(),
        client: client.clone(),
        lsp: lsp.clone(),
        env_lines: env_lines.clone(),
        cli_tools: installed_cli_tools(),
        workspace: workspace.clone(),
        parent_sent: parent_sent.clone(),
        oracle: crate::child::pick_oracle(&cfg, &registry),
        fleet: fleet.clone(),
        custom: if o.no_tools { Vec::new() } else { bp_tools::agent_files::discover(&cwd) },
        reverse: reverse.clone(),
    });
    let builtins = bp_tools::builtins(bp_tools::BuiltinOptions {
        tmp_dir: state.join("tmp"),
        truncate_dir: env.truncate_dir.clone(),
        max_steps: o.max_steps.or(cfg.max_steps).unwrap_or(0),
        doom_loop_threshold: cfg.doom_loop_threshold.unwrap_or(3) as usize,
        diagnostics: lsp.clone().map(|l| l as Arc<dyn bp_tools::fs_tools::Diagnostics>),
        formatter: (cfg.format != Some(false)).then(|| Arc::new(bp_tools::format::Formatter)),
        apply_patch: model.info.edit_tool == "apply_patch",
        web_search: bp_tools::web::pick(&cfg, &registry),
        instruction_files: built_prompt.instruction_files.clone(),
        cwd: cwd.clone(),
        check_command: cfg.profile.check.clone(),
        test_command: cfg.profile.test.clone(),
        subagents: Some(children.clone() as Arc<dyn bp_tools::agents::Subagents>),
        fleet: Some(fleet.clone()),
        skills: skills.clone(),
        questions: questions.clone(),
        reverse: reverse.clone(),
    });
    let mut tools = builtins.tools;
    // `mcp_all_on`: every server starts, whatever its own `enabled` says.
    let mut servers = cfg.mcp.clone();
    if cfg.mcp_all_on == Some(true) {
        for s in servers.values_mut() {
            s.enabled = Some(true);
        }
    }
    let mut mcp_inventory: Vec<(String, bool)> = servers
        .iter()
        .map(|(name, cfg)| (name.clone(), cfg.enabled == Some(true)))
        .collect();
    mcp_inventory.sort_by(|a, b| a.0.cmp(&b.0));
    reverse.set_mcp_servers(mcp_inventory);
    let mcp = bp_tools::mcp::Mcp::new(servers);
    if o.no_tools {
        tools = bp_core::ToolRegistry::new();
    } else {
        if !o.read_only {
            tools.add(Arc::new(crate::side::AskSessionTool {
                session_id: session_id.clone(),
                cwd: cwd.clone(),
            }));
            // Always attach dynamic MCP source so runtime hot-registered servers
            // (e.g. `/reverse setup web`) become available immediately without restart.
            tools.set_dynamic(Arc::new(bp_tools::mcp::McpTools(mcp.clone())));
        }
        if !mcp.is_empty() && !o.read_only {
            tools.add(Arc::new(bp_tools::mcp::McpLoadTool::new(mcp.clone())));
        }
    }
    let modes = builtins.modes.clone();
    if o.plan_mode {
        modes.set(bp_tools::mode::Mode::Plan);
    }
    let mut hooks = builtins.hooks;
    hooks.push(Arc::new(DateNote { started: session_date.clone() }));
    if !o.no_tools && !o.read_only {
        hooks.push(Arc::new(bp_tools::mcp::McpHook { mcp: mcp.clone() }));
        if !mcp.is_empty() {
            mcp.eager();
        }
    }
    hooks.push(budget.clone() as Arc<dyn Hooks>);
    let lifecycle = if o.read_only { None } else { Lifecycle::new(bp_core::lifecycle::prefix_from_env(), cfg.hooks.clone(), session_id.clone(), cwd.clone()).map(Arc::new) };
    if let Some(l) = &lifecycle {
        hooks.push(l.clone() as Arc<dyn Hooks>);
    }

    let snapshots = {
        let root = config::git_root(&cwd).unwrap_or_else(|| cwd.clone());
        // Never snapshot the home directory or the filesystem root.
        let home = dirs::home_dir().unwrap_or_default();
        if root == home || root.parent().is_none() || o.read_only {
            None
        } else {
            bp_core::snapshot::Snapshots::open(&state.join("snapshot"), &root).map_err(|e| tracing::warn!("snapshots off: {e}")).ok()
        }
    };
    let agent = Agent::new(AgentSetup {
        model,
        thinking,
        cwd,
        system: system_text,
        tools,
        hooks,
        session,
        messages,
        env,
        instant_interrupt: cfg.instant_interrupt.unwrap_or(true),
        retry: RetryPolicy::default(),
        client,
        compaction: bp_core::compact::Policy {
            auto: cfg.compaction.auto.unwrap_or(true),
            prune: cfg.compaction.prune.unwrap_or(false),
            reserved: cfg.compaction.reserved,
            threshold: cfg.compaction.threshold.unwrap_or(bp_core::compact::DEFAULT_THRESHOLD),
        },
        small_model,
        message_ids,
        snapshots,
        title_prompt: (!resumed && !o.no_session && o.origin.is_none()).then(|| bp_tools::agents::TITLE_PROMPT.to_string()),
    });
    let mut agent = agent;
    agent.load_undo(undo_points);
    agent.noted_prefix = noted_prefix;
    let _ = parent_sent.set(agent.handle().sent.clone());
    // The closed session's own id: its cache key.
    if let Some((id, _)) = read_only_id {
        agent.session_id = id;
        agent.publish_context();
    }
    let events = agent.handle().events;
    let abort = agent.handle().abort_signal();
    let children_weak = Arc::downgrade(&fleet);
    budget.on_limit(move |message| {
        let _ = events.send(bp_types::AgentEvent::Notice { message });
        abort();
        if let Some(f) = children_weak.upgrade() { f.cancel_pending(); }
    });
    if let Some(q) = &questions {
        q.attach(agent.handle().events.clone());
    }
    Ok(Built { agent, lifecycle, session_path, resumed, restored_pending, unanswered, lsp, modes, reverse, questions, mcp, fleet, skills, children, budget })
}

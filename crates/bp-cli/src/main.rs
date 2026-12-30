mod audit;
mod child;
mod execution;
mod features;
mod goal;
mod init;
mod login;
mod mcp_cmd;
mod reverse_setup;
mod review;
mod rpc;
mod sched;
mod sessions;
mod setup;
mod shims;
mod side;
mod socket;
mod summary;
mod title;
mod tui;
mod upgrade;
mod worktree;

use anyhow::Result;
use bp_types::{AgentEvent, Delta};
use clap::{Args, Parser, Subcommand};
use std::io::Write;
use std::path::PathBuf;

#[derive(clap::Subcommand, Debug)]
enum Cmd {
    /// List and manage sessions.
    Sessions(SessionsArgs),
    /// Export a session as plain text or Markdown, or as a context summary for another agent.
    Export {
        /// Session id or prefix.
        id: String,
        /// Emit Markdown instead of plain text.
        #[arg(long)]
        md: bool,
        /// Summarize the session for another agent to carry on from, written to <NAME>.md in its project.
        #[arg(long, value_name = "NAME", conflicts_with = "md")]
        context: Option<String>,
    },
    /// Show token and turn statistics.
    Stats {
        /// Limit to sessions updated in this window (e.g. 7d, 30d).
        #[arg(long, value_name = "DURATION")]
        since: Option<String>,
    },
    /// Manage the session index.
    Index {
        #[command(subcommand)]
        action: IndexAction,
    },
    /// Every provider/model on offer (config.toml and OpenCode's logins)
    Models { filter: Option<String> },
    /// MCP servers: list, import amux's, enable/disable for new sessions
    Mcp {
        #[command(subcommand)]
        cmd: Option<McpCmd>,
    },
    /// Set bp up on this machine: PATH, OpenCode / CC Switch / magpie providers, models, scheduler, MCP, optional CLI tools (safe to run again)
    Init,
    /// Edit ~/.config/bp/config.toml in $VISUAL / $EDITOR (vim if unset), then check it
    Config,
    /// Edit one model's system prompt in $EDITOR: bp prompt deepseek-v4.1-flash (seeded from its built-in prompt; new sessions use it)
    Prompt { model: String },
    /// Sign in to another OpenCode console account or workspace: bp login opencode work (approve a link in a browser signed in to it); without arguments, lists accounts
    Login {
        /// Only `opencode` for now
        service: Option<String>,
        /// The provider name the account's Go models get (e.g. work → work/deepseek-v4.1-flash)
        name: Option<String>,
        /// Console address
        #[arg(long, default_value = bp_core::opencode_accounts::CONSOLE)]
        url: String,
    },
    /// Forget an account added with `bp login`
    Logout { name: String },
    /// Scheduled jobs: bp cron add "0 9 * * 1-5" --prompt "..." [--cwd DIR]
    Cron {
        #[command(subcommand)]
        cmd: CronCmd,
    },
    /// The scheduler daemon (a launchd agent)
    Scheduler {
        #[command(subcommand)]
        cmd: SchedCmd,
    },
    /// Reverse Mode tools (`bp reverse setup web`, `bp reverse doctor`, `bp reverse pack status|list`)
    Reverse {
        #[command(subcommand)]
        cmd: ReverseCmd,
    },
    /// Local-first host security & AI/MCP/Skill supply-chain audit (read-only, zero secret reads)
    Audit {
        /// Output machine-readable JSON report
        #[arg(long)]
        json: bool,
        /// Feed the redacted report to an LLM for read-only triage and remediation ranking
        #[arg(long, conflicts_with = "json")]
        ai: bool,
        /// Override model when running with `--ai`
        #[arg(long)]
        model: Option<String>,
    },
}

#[derive(clap::Subcommand, Debug)]
enum ReverseCmd {
    /// Inspect built-in and local overlay playbook packs
    Pack {
        #[command(subcommand)]
        cmd: ReversePackCmd,
    },
    /// Install and configure required reverse-engineering MCP servers
    Setup {
        #[command(subcommand)]
        cmd: ReverseSetupCmd,
    },
    /// Diagnose runtimes, Web Reverse MCPs, Chrome CDP reachability, and native reverse tools
    Doctor {
        /// Chrome remote debugging URL to probe
        #[arg(long, default_value = reverse_setup::DEFAULT_BROWSER_URL)]
        browser_url: String,
    },
}

#[derive(clap::Subcommand, Debug)]
enum ReverseSetupCmd {
    /// Install & configure `chrome-devtools` and `js-reverse` MCP servers into ~/.bp/mcp/
    Web {
        /// Chrome remote debugging URL passed via --browserUrl
        #[arg(long, default_value = reverse_setup::DEFAULT_BROWSER_URL)]
        browser_url: String,
        /// Omit --browserUrl on chrome-devtools so it launches its own isolated Chrome
        #[arg(long)]
        managed_chrome: bool,
        /// Mark both servers `enabled = true` in config.toml (default: false, on-demand)
        #[arg(long)]
        enable: bool,
        /// Force reinstall even if already configured or present
        #[arg(long)]
        reinstall: bool,
        /// Remove bp-managed Web MCP installations and their managed entries in config.toml
        #[arg(long)]
        clean: bool,
    },
}

#[derive(clap::Subcommand, Debug)]
enum ReversePackCmd {
    /// Show pack version, playbook counts, and active local overlays
    Status,
    /// List available playbooks (filtered optionally by platform, phase, or tag)
    List {
        #[arg(long)]
        platform: Option<String>,
        #[arg(long)]
        phase: Option<String>,
        #[arg(long)]
        tag: Option<String>,
    },
}

#[derive(clap::Subcommand, Debug)]
enum McpCmd {
    /// The configured servers (the default)
    List,
    /// Register every server of amux's MCP hub (off until enabled)
    ImportAmux,
    /// On in new sessions
    Enable {
        name: String,
    },
    /// Off in new sessions (still available through /mcp)
    Disable {
        name: String,
    },
    Remove {
        name: String,
    },
}

#[derive(clap::Subcommand, Debug)]
enum CronCmd {
    /// Add a job: a 5-field cron expression, @daily/@hourly, or an interval like 30m
    Add {
        schedule: String,
        #[arg(long)]
        prompt: String,
        #[arg(long)]
        cwd: Option<PathBuf>,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        model: Option<String>,
        /// Every run continues the same session.
        #[arg(long)]
        continue_session: bool,
        /// Run each execution in an isolated git worktree under ~/.bp/worktrees/.
        #[arg(long)]
        worktree: bool,
        /// Estimated USD budget per execution, including children.
        #[arg(long, value_name = "USD")]
        max_cost: Option<f64>,
        /// Stop automatically after this many runs.
        #[arg(long)]
        max_runs: Option<u32>,
        /// Overall timeout in seconds for one execution.
        #[arg(long, default_value_t = 1800, value_parser = clap::value_parser!(u64).range(1..))]
        timeout: u64,
    },
    List,
    Rm {
        id: String,
    },
    Pause {
        id: String,
    },
    Resume {
        id: String,
    },
    /// Run a job now, in the foreground.
    Run {
        id: String,
        #[arg(long)]
        json: bool,
    },
    /// Recent runs.
    Log {
        id: Option<String>,
        #[arg(short = 'n', default_value_t = 20)]
        n: usize,
        #[arg(long)]
        json: bool,
    },
    /// Make a model-created job permanent.
    Keep {
        id: String,
    },
}

#[derive(clap::Subcommand, Debug)]
enum SchedCmd {
    /// Run the daemon in the foreground (what launchd runs).
    Run,
    /// Install and start the launchd agent.
    Install {
        /// Rewrite the plist with the current login PATH.
        #[arg(long)]
        refresh_env: bool,
    },
    Uninstall,
    Status,
    /// Print the daemon's log.
    Logs,
}

#[derive(Parser, Debug)]
#[command(
    name = "bp",
    version,
    about = "A coding agent",
    args_conflicts_with_subcommands = true
)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
    /// Run one prompt headless and exit (print mode).
    #[arg(short = 'p', long = "print", value_name = "PROMPT")]
    prompt: Option<String>,
    /// With -p: overall task timeout, in seconds (includes verification and children).
    #[arg(long, requires = "prompt", value_parser = clap::value_parser!(u64).range(1..))]
    timeout: Option<u64>,
    /// With -p: stream every event as one JSON line.
    #[arg(long)]
    json: bool,
    /// Serve JSONL commands on stdin, events and responses on stdout.
    #[arg(long, conflicts_with = "prompt")]
    rpc: bool,
    /// `provider/model`; defaults to the configured model.
    #[arg(long)]
    model: Option<String>,
    /// off | low | medium | high | max
    #[arg(long)]
    thinking: Option<String>,
    /// Offer the model no tools.
    #[arg(long)]
    no_tools: bool,
    /// Replace the model's system prompt with this file.
    #[arg(long)]
    system_file: Option<PathBuf>,
    /// Do not record a session.
    #[arg(long)]
    no_session: bool,
    /// Continue the most recent session in this directory.
    #[arg(short = 'c', long = "continue")]
    continue_last: bool,
    /// Resume a session by id (prefix) or path.
    #[arg(long, value_name = "ID")]
    resume: Option<String>,
    /// Working directory.
    #[arg(long)]
    cwd: Option<PathBuf>,
    /// Stop after this many sampling steps per turn (0 = no limit).
    #[arg(long)]
    max_steps: Option<u32>,
    /// Estimated USD budget for this session, including children.
    #[arg(long, value_name = "USD")]
    max_cost: Option<f64>,
    /// Run in an isolated git worktree under ~/.bp/worktrees/ (optional branch suffix).
    #[arg(long, value_name = "NAME", num_args = 0..=1, default_missing_value = "")]
    worktree: Option<String>,
    /// Run writable task agents in their own Git worktrees, starting at HEAD.
    #[arg(long)]
    isolate_agents: bool,
    /// Enable Reverse Mode (Startup Gate, graded evidence, circuit breaker, on-demand playbooks).
    #[arg(long)]
    reverse: bool,
    /// Tag recorded in the session header (cron:<id>, wakeup:<id>).
    #[arg(long, hide = true)]
    origin: Option<String>,
}

// ── subcommands ───────────────────────────────────────────────────────────────

#[derive(Args, Debug)]
struct SessionsArgs {
    #[command(subcommand)]
    action: Option<SessionsAction>,
    /// Show all projects, not just the current one.
    #[arg(long)]
    all: bool,
    /// Max results.
    #[arg(short = 'n', default_value_t = 20usize)]
    n: usize,
}

#[derive(Subcommand, Debug)]
enum SessionsAction {
    /// Full-text search across sessions.
    Search {
        query: String,
        #[arg(long)]
        all: bool,
        #[arg(short = 'n', default_value_t = 20usize)]
        n: usize,
    },
    /// Print a session's conversation.
    Show { id: String },
    /// Archive a session (hide from default listings).
    Archive { id: String },
    /// Delete a session and its index entry.
    Delete { id: String },
    /// Remove sessions older than a duration (skips archived).
    Prune {
        #[arg(long, value_name = "DURATION")]
        older_than: String,
    },
}

#[derive(Subcommand, Debug)]
enum IndexAction {
    /// Rebuild the index from JSONL files.
    Rebuild,
}

fn run_cmd(cmd: Cmd) -> Result<i32> {
    match cmd {
        Cmd::Cron { .. }
        | Cmd::Scheduler { .. }
        | Cmd::Mcp { .. }
        | Cmd::Models { .. }
        | Cmd::Init
        | Cmd::Config
        | Cmd::Prompt { .. }
        | Cmd::Login { .. }
        | Cmd::Logout { .. }
        | Cmd::Reverse { .. }
        | Cmd::Audit { .. } => unreachable!("handled in subcommand"),
        Cmd::Sessions(args) => match args.action {
            None => sessions::cmd_sessions_list(args.all, args.n)?,
            Some(SessionsAction::Search { query, all, n }) => {
                sessions::cmd_sessions_search(&query, all, n)?
            }
            Some(SessionsAction::Show { id }) => sessions::cmd_sessions_show(&id)?,
            Some(SessionsAction::Archive { id }) => sessions::cmd_sessions_archive(&id)?,
            Some(SessionsAction::Delete { id }) => sessions::cmd_sessions_delete(&id)?,
            Some(SessionsAction::Prune { older_than }) => {
                sessions::cmd_sessions_prune(&older_than)?
            }
        },
        Cmd::Export { id, md, .. } => sessions::cmd_export(&id, md)?,
        Cmd::Stats { since } => sessions::cmd_stats(since.as_deref())?,
        Cmd::Index {
            action: IndexAction::Rebuild,
        } => sessions::cmd_index_rebuild()?,
    }
    Ok(0)
}

fn init_logging() {
    let dir = bp_core::config::state_dir().join("logs");
    let _ = std::fs::create_dir_all(&dir);
    let file = dir.join(format!(
        "bp-{}.log",
        chrono::Local::now().format("%Y-%m-%d")
    ));
    let filter = std::env::var("BP_LOG").unwrap_or_else(|_| "bp=info,warn".into());
    if let Ok(f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(file)
    {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
            .with_writer(std::sync::Mutex::new(f))
            .with_ansi(false)
            .try_init();
    }
}

fn main() {
    let argv0 = std::env::args().next().unwrap_or_default();
    if std::path::Path::new(&argv0)
        .file_name()
        .is_some_and(|n| n == "timeout")
    {
        std::process::exit(shims::timeout_main(std::env::args().skip(1).collect()));
    }
    let cli = Cli::parse();
    init_logging();
    bp_tools::schedule::set_scheduler_check(sched::ensure);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(8)
        .enable_all()
        .build()
        .expect("runtime");
    // A closed terminal (SIGHUP) or a kill (SIGTERM) ends bp without its
    // normal teardown: the background terminals, in their own process
    // groups, would outlive it. Stopped first, then the default exit.
    rt.spawn(async {
        use tokio::signal::unix::{signal, SignalKind};
        let (Ok(mut hup), Ok(mut term)) = (
            signal(SignalKind::hangup()),
            signal(SignalKind::terminate()),
        ) else {
            return;
        };
        let code = tokio::select! {
            _ = hup.recv() => 129,
            _ = term.recv() => 143,
        };
        bp_tools::terminals::global().shutdown();
        std::process::exit(code);
    });
    let code = rt.block_on(async {
        match run(cli).await {
            Ok(code) => code,
            Err(e) => {
                eprintln!("bp: {e:#}");
                1
            }
        }
    });
    rt.shutdown_timeout(std::time::Duration::from_secs(3));
    std::process::exit(code);
}

async fn subcommand(cmd: Cmd) -> Result<i32> {
    match cmd {
        Cmd::Export {
            id,
            context: Some(name),
            ..
        } => {
            sessions::cmd_export_context(&id, &name).await?;
        }
        c @ (Cmd::Sessions(_) | Cmd::Export { .. } | Cmd::Stats { .. } | Cmd::Index { .. }) => {
            return run_cmd(c)
        }
        Cmd::Models { filter } => {
            let cfg = bp_core::Config::load(&std::env::current_dir()?)?;
            let f = filter.unwrap_or_default().to_lowercase();
            let all: Vec<(&String, &bp_core::config::ProviderConfig, &String)> = cfg
                .provider
                .iter()
                .flat_map(|(p, pc)| pc.models.iter().map(move |m| (p, pc, m)))
                .collect();
            // The config's `models` list, when it has one: those, in its order.
            let shown = cfg.listed(
                all.into_iter()
                    .map(|(p, pc, m)| (format!("{p}/{m}"), pc, m))
                    .collect(),
                |(id, _, _)| id.as_str(),
            );
            for name in cfg.unlisted() {
                eprintln!("bp: `{name}` in `models` is not offered by any provider");
            }
            let mut printed = 0usize;
            for (id, pc, m) in shown {
                {
                    if !f.is_empty() && !id.to_lowercase().contains(&f) {
                        continue;
                    }
                    let ctx = bp_core::config::registry()
                        .ok()
                        .and_then(|r| pc.context_for(m, &r))
                        .map(|n| format!("{}k ctx", n / 1000))
                        .unwrap_or_default();
                    let from = pc
                        .source
                        .as_deref()
                        .map(|s| format!("from {s}"))
                        .unwrap_or_default();
                    let mark = if cfg.model.as_deref() == Some(id.as_str()) {
                        "●"
                    } else {
                        " "
                    };
                    // A closed pipe (`| head`) ends the listing quietly.
                    if writeln!(std::io::stdout(), "{mark} {id:<55} {ctx:<12} {from}").is_err() {
                        return Ok(0);
                    }
                    printed += 1;
                }
            }
            if printed == 0 {
                if !f.is_empty() {
                    eprintln!("No models matching `{f}`.");
                } else {
                    eprintln!("No models configured yet.");
                    eprintln!("Export ANTHROPIC_API_KEY, OPENAI_API_KEY, OPENROUTER_API_KEY, or DEEPSEEK_API_KEY, or run `bp config`.");
                }
            }
        }
        Cmd::Mcp { cmd } => match cmd.unwrap_or(McpCmd::List) {
            McpCmd::List => mcp_cmd::list()?,
            McpCmd::ImportAmux => mcp_cmd::import_amux()?,
            McpCmd::Enable { name } => mcp_cmd::set_enabled(&name, true)?,
            McpCmd::Disable { name } => mcp_cmd::set_enabled(&name, false)?,
            McpCmd::Remove { name } => mcp_cmd::remove(&name)?,
        },
        Cmd::Init => init::run(&std::env::current_dir()?)?,
        Cmd::Config => return init::edit_config(),
        Cmd::Prompt { model } => return init::edit_prompt(&model),
        Cmd::Login { service, name, url } => {
            login::run(service.as_deref(), name.as_deref(), &url).await?
        }
        Cmd::Logout { name } => login::logout(&name)?,
        Cmd::Cron { cmd } => match cmd {
            CronCmd::Add {
                schedule,
                prompt,
                cwd,
                name,
                model,
                continue_session,
                worktree,
                max_cost,
                max_runs,
                timeout,
            } => sched::add(
                &schedule,
                &cwd.unwrap_or(std::env::current_dir()?),
                &prompt,
                name,
                model,
                continue_session,
                worktree,
                max_cost,
                max_runs,
                timeout,
            )?,
            CronCmd::List => sched::list()?,
            CronCmd::Rm { id } => sched::remove(&id)?,
            CronCmd::Pause { id } => sched::set_enabled(&id, false)?,
            CronCmd::Resume { id } => sched::set_enabled(&id, true)?,
            CronCmd::Run { id, json } => return sched::run_now(&id, json).await,
            CronCmd::Log { id, n, json } => sched::log(id.as_deref(), n, json)?,
            CronCmd::Keep { id } => sched::keep(&id)?,
        },
        Cmd::Scheduler { cmd } => match cmd {
            SchedCmd::Run => sched::daemon().await?,
            SchedCmd::Install { refresh_env } => sched::install(refresh_env)?,
            SchedCmd::Uninstall => sched::uninstall()?,
            SchedCmd::Status => sched::status()?,
            SchedCmd::Logs => {
                let p = bp_core::config::state_dir().join("logs/scheduler.log");
                print!(
                    "{}",
                    std::fs::read_to_string(&p)
                        .unwrap_or_else(|_| format!("no log at {}\n", p.display()))
                );
            }
        },
        Cmd::Reverse { cmd } => match cmd {
            ReverseCmd::Pack { cmd } => {
                let cwd = std::env::current_dir()?;
                let cat = bp_tools::reverse_pack::PackCatalog::load(&cwd);
                match cmd {
                    ReversePackCmd::Status => {
                        println!("{}", cat.status_summary());
                        if !cat.warnings.is_empty() {
                            for w in &cat.warnings {
                                eprintln!("warning: {w}");
                            }
                        }
                    }
                    ReversePackCmd::List { platform, phase, tag } => {
                        println!(
                            "{}",
                            cat.format_catalog(platform.as_deref(), phase.as_deref(), tag.as_deref())
                        );
                    }
                }
            }
            ReverseCmd::Setup { cmd } => match cmd {
                ReverseSetupCmd::Web {
                    browser_url,
                    managed_chrome,
                    enable,
                    reinstall,
                    clean,
                } => {
                    let opts = reverse_setup::WebSetupOptions {
                        browser_url,
                        managed_chrome,
                        enable,
                        reinstall,
                        clean,
                    };
                    let outcome = reverse_setup::setup_web(&opts)?;
                    println!("{}", outcome.render());
                    if !clean && !enable {
                        println!("\nTip: use `/reverse setup web` or `/mcp` in TUI to hot-load them in an active session.");
                    }
                }
            },
            ReverseCmd::Doctor { browser_url } => {
                println!("{}", reverse_setup::doctor(&browser_url)?);
            }
        },
        Cmd::Audit { json, ai, model } => {
            let report = tokio::task::spawn_blocking(audit::run_audit).await??;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else if ai {
                let prompt = report.render_ai_prompt();
                let opts = setup::SetupOptions {
                    cwd: std::env::current_dir()?,
                    model,
                    no_session: true,
                    interactive: false,
                    read_only: false,
                    plan_mode: true,
                    ..Default::default()
                };
                return print_mode(opts, prompt, false, None).await;
            } else {
                println!("{}", report.render_text());
            }
        }
    }
    Ok(0)
}

async fn run(cli: Cli) -> Result<i32> {
    let start = cli.cwd.clone().unwrap_or(std::env::current_dir()?);
    let mut loaded = bp_core::Config::load(&start).ok();
    // A first start with no model, on a terminal: set one up from what this
    // machine has (OpenCode, CC Switch) and go on, rather than an error.
    {
        use std::io::IsTerminal;
        let first = cli.cmd.is_none() && cli.model.is_none() && cli.prompt.is_none() && !cli.rpc && loaded.as_ref().is_some_and(|c| c.model.is_none());
        if first && std::io::stdin().is_terminal() && std::io::stdout().is_terminal() && init::first_run(&start)? {
            loaded = bp_core::Config::load(&start).ok();
        }
    }
    // Only refresh external tool caches when explicitly opted in.
    let import_opencode = loaded.as_ref().is_some_and(|c| c.opencode_import == Some(true));
    let import_ccswitch = loaded.as_ref().is_some_and(|c| c.ccswitch_import == Some(true));
    let import_magpie = loaded.as_ref().is_some_and(|c| c.magpie_import == Some(true));
    let claude = loaded.and_then(|c| c.ccswitch_claude).unwrap_or_default();
    tokio::join!(
        async {
            if import_opencode {
                bp_core::opencode::ensure_console_cache().await;
            }
        },
        async {
            if import_magpie {
                bp_core::magpie::refresh().await;
            }
        },
        async {
            if import_ccswitch {
                bp_core::ccswitch::ensure_models_cache(&claude).await;
            }
        },
        bp_core::opencode_accounts::ensure()
    );
    if let Some(cmd) = cli.cmd {
        return subcommand(cmd).await;
    }
    if cli.max_cost.is_some_and(|v| !v.is_finite() || v <= 0.) {
        anyhow::bail!("--max-cost must be a positive number");
    }
    let base_cwd = cli.cwd.clone().unwrap_or(std::env::current_dir()?);
    let wt_guard = match cli.worktree.as_deref() {
        Some(name) => {
            let g = worktree::WorktreeGuard::enter(&base_cwd, Some(name))?;
            eprintln!("bp: isolated worktree {} (branch {})", g.worktree_path.display(), g.branch);
            Some(g)
        }
        None => None,
    };
    let effective_cwd = wt_guard
        .as_ref()
        .map(|g| g.work_cwd.clone())
        .unwrap_or_else(|| base_cwd.clone());
    // setup::build follows a resumed session's cwd. Continue its history
    // in a fresh session so --worktree never sends tools back to the parent.
    let mut resume = cli.resume.clone();
    if wt_guard.is_some() && !cli.no_session {
        let source = match &resume {
            Some(id) => Some(setup::resume_path(id)?),
            None if cli.continue_last => bp_core::session::list_for_cwd(&base_cwd.canonicalize()?).into_iter().next(),
            None => None,
        };
        if let Some(source) = source {
            resume = Some(setup::fork_session(&source, &effective_cwd, None, cli.origin.clone())?);
        }
    }
    let opts = setup::SetupOptions {
        cwd: effective_cwd,
        model: cli.model.clone(),
        thinking: cli.thinking.clone(),
        no_tools: cli.no_tools,
        system_file: cli.system_file.clone(),
        no_session: cli.no_session,
        continue_last: cli.continue_last,
        resume,
        max_steps: cli.max_steps,
        max_cost: cli.max_cost,
        origin: cli.origin.clone(),
        interactive: cli.prompt.is_none() && !cli.rpc,
        ask_user: cli.rpc,
        isolate_agents: cli.isolate_agents,
        read_only: false,
        reverse_mode: cli.reverse,
        plan_mode: false,
    };
    let code = if cli.rpc {
        let built = setup::build(&opts)?;
        if let Some(l) = &built.lifecycle {
            l.fire("SessionStart", None, None, None);
        }
        let mcp = built.mcp.clone();
        let fleet = built.fleet.clone();
        let lsp = built.lsp.clone();
        rpc::serve(
            built.agent,
            tokio::io::stdin(),
            tokio::io::stdout(),
            Some(fleet.clone()),
            built.questions.clone(),
        )
        .await;
        bp_tools::terminals::global().shutdown();
        fleet.stop_all();
        mcp.shutdown();
        if let Some(lsp) = lsp {
            lsp.shutdown_all().await;
        }
        if let Some(l) = &built.lifecycle {
            l.fire("SessionEnd", None, None, None);
            l.flush().await;
        }
        Ok(0)
    } else {
        match &cli.prompt {
            Some(p) => print_mode(opts, p.clone(), cli.json, cli.timeout).await,
            None => tui::run(opts).await,
        }
    };
    if let Some(g) = wt_guard {
        let outcome = g.finish();
        eprintln!("{}", outcome.report());
    }
    code
}

async fn print_mode(opts: setup::SetupOptions, prompt: String, json: bool, timeout: Option<u64>) -> Result<i32> {
    // Checked here, not asked: no model, no session.
    let local = if prompt.trim() == "/features check" {
        Some(features::check_text(&opts.cwd))
    } else { features::up_to_date(&opts.cwd, &prompt) };
    if let Some(text) = local {
        if json {
            println!("{}", serde_json::json!({"type":"session_info","session_id":null,"path":null}));
            println!("{}", serde_json::json!({"type":"run_result","status":"completed","exit_code":0,"reason":text,"cost_usd":0.0,
                "cwd":opts.cwd,"turns":0,"requests":0,"steps":0,"subagents":0,"files_changed":0,"files":[],"verification":null}));
            println!("{}", serde_json::json!({"type":"agent_end"}));
        } else { println!("{text}"); }
        return Ok(0);
    }
    let mut built = setup::build(&opts)?;
    let handle = built.agent.handle();
    let mut rx = handle.subscribe();
    if json {
        // First line: which session this run is, for whoever runs us.
        println!(
            "{}",
            serde_json::json!({"type": "session_info", "session_id": built.agent.session_id, "path": built.session_path})
        );
    }
    if let Some(l) = &built.lifecycle {
        l.fire("SessionStart", None, None, None);
    }
    let mut bg = execution::Background::attach(&built.agent, built.fleet.clone());
    bg.timeout = timeout.map(std::time::Duration::from_secs);
    // Ctrl-C aborts the turn (attached as a parent cancel token so an early
    // Ctrl-C before `run_turn` starts cannot be lost).
    {
        let ctrl_cancel = bg.cancel.clone();
        let h = handle.clone();
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                ctrl_cancel.cancel();
                h.abort();
            }
        });
    }
    let printer = tokio::spawn(async move {
        let mut out = std::io::stdout();
        let mut last_text = String::new();
        let mut errors = Vec::new();
        loop {
            match rx.recv().await {
                Ok(ev) => {
                    if json {
                        let _ = writeln!(out, "{}", serde_json::to_string(&ev).unwrap_or_default());
                        let _ = out.flush();
                    }
                    match &ev {
                        AgentEvent::MessageStart { .. } => last_text.clear(),
                        AgentEvent::MessageUpdate {
                            delta: Delta::Text { text },
                        } => last_text.push_str(text),
                        AgentEvent::Error { message } => errors.push(message.clone()),
                        AgentEvent::Notice { message }
                            if !json
                                && (message.starts_with('◎')
                                    || message.starts_with('⟳')
                                    || message.starts_with("Budget ")) =>
                        {
                            eprintln!("bp: {message}")
                        }
                        AgentEvent::AgentEnd => break,
                        _ => {}
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
        (last_text, errors)
    });
    // `/skill-name args`: the skill's instructions go with the prompt.
    let prompt = if prompt.starts_with("/goal ") || prompt.starts_with("/auto ") {
        prompt
    } else {
        init::expand(&prompt)
            .or_else(|| review::expand(&prompt))
            .or_else(|| features::expand(&opts.cwd, &prompt))
            .or_else(|| bp_tools::skills::invocation(&built.skills, &prompt))
            .unwrap_or(prompt)
    };
    let (input, goal) = execution::prompt(&prompt).map_err(|e| anyhow::anyhow!("invalid /goal: {e}"))?;
    let report = execution::run(&mut built.agent, input, &execution::shared_goal(goal), &mut bg).await;
    built.fleet.detach();
    built.fleet.shutdown().await;
    bp_tools::terminals::global().shutdown();
    if let Some(l) = &built.lsp {
        l.shutdown_all().await;
    }
    built.mcp.shutdown();
    let _ = handle.events.send(AgentEvent::AgentEnd);
    let (text, errors) = printer.await.unwrap_or_default();
    if let Some(l) = &built.lifecycle {
        l.fire("SessionEnd", None, None, None);
        l.flush().await;
    }
    if !json {
        let t = text.trim_end();
        if !t.is_empty() {
            println!("{t}");
        }
        for e in &errors {
            eprintln!("bp: {e}");
        }
    }
    let code = report["exit_code"].as_i64().unwrap_or(1) as i32;
    if code != 0 && !json {
        eprintln!("bp: {}: {}", report["status"].as_str().unwrap_or("error"), report["reason"].as_str().unwrap_or(""));
    }
    Ok(code)
}

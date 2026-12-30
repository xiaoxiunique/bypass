//! The interactive terminal UI, in the same process as the agent: no second
//! runtime, no client/server hop (OpenCode's TUI and worker pay ~440 MB
//! for that split).

mod app;
pub use app::{duration, short_count};
mod highlight;
mod input;
mod loops;
mod markdown;
mod select;
mod settings;
mod side_chat;
mod view;

use crate::setup;
use anyhow::Result;
use app::App;
pub(crate) use app::Job;
use bp_core::Agent;
use bp_types::AgentEvent;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    EventStream, KeyEventKind, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use crossterm::ExecutableCommand;
use futures::StreamExt;
use std::io::{stdout, Write};
use std::time::Duration;
use tokio::sync::mpsc;

fn restore_terminal() {
    let mut out = stdout();
    let _ = out.execute(PopKeyboardEnhancementFlags);
    let _ = out.execute(DisableBracketedPaste);
    let _ = out.execute(DisableMouseCapture);
    let _ = out.execute(LeaveAlternateScreen);
    let _ = disable_raw_mode();
}

/// Tells the UI what the status line should now say about the model.
fn model_changed(agent: &Agent) {
    let i = &agent.model.info;
    let _ = agent.handle().events.send(AgentEvent::ModelChanged {
        model: agent.model.label(),
        thinking: i.effective_thinking(agent.thinking).as_str().to_string(),
        context: i.context,
    });
}

/// Idle compaction: after `after` with no turn, a context of at least
/// `min_tokens` is compacted while the prompt cache still holds it, so the
/// next message does not reread it all at the full price.
#[derive(Clone, Copy)]
struct Idle {
    after: std::time::Duration,
    min_tokens: u64,
}

impl Idle {
    /// For a model whose `models.toml` entry says `model_minutes`, which
    /// beats `[compaction] idle_minutes` (30).
    fn from_config(
        c: &bp_core::config::CompactionConfig,
        model_minutes: Option<u64>,
    ) -> Option<Idle> {
        let minutes = model_minutes.or(c.idle_minutes).unwrap_or(30);
        (c.auto != Some(false) && minutes > 0).then(|| Idle {
            after: std::time::Duration::from_secs(minutes * 60),
            min_tokens: c.idle_min_tokens.unwrap_or(200_000),
        })
    }
}

/// What `job` does to the idle wait: `Some(true)` starts it afresh once the
/// job is done (a request was just sent), `Some(false)` drops it (a new
/// model has nothing cached), `None` leaves it as it was.
fn idle_restarts(job: &Job) -> Option<bool> {
    match job {
        Job::Prompt(_) | Job::Pursue | Job::ResumeCheck | Job::Scheduled(_) => Some(true),
        Job::SetModel(_) => Some(false),
        _ => None,
    }
}

/// Own the agent; run prompts and commands one at a time.
async fn runner(
    mut agent: Agent,
    mut jobs: mpsc::UnboundedReceiver<Job>,
    goal: crate::goal::SharedGoal,
    compaction: bp_core::config::CompactionConfig,
    mut bg: crate::execution::Background,
) {
    let h = agent.handle();
    let say = |m: String| {
        let _ = h.events.send(AgentEvent::Notice { message: m });
    };
    // Not on start: a resumed session's cache is likely gone already. The
    // wait is the current model's, chosen when it starts.
    let mut due: Option<(tokio::time::Instant, Idle)> = None;
    let mut deferred = std::collections::VecDeque::new();
    loop {
        let job = if let Some(job) = deferred.pop_front() { job } else { tokio::select! {
            Some(p) = bg.idle.recv() => Job::Prompt(p),
            j = jobs.recv() => match j {
                Some(j) => j,
                None => break,
            },
            _ = async { tokio::time::sleep_until(due.unwrap().0).await }, if due.is_some() => {
                let (_, idle) = due.take().unwrap();
                if agent.context_estimate() >= idle.min_tokens {
                    if let Err(e) = agent.compact("idle").await {
                        tracing::info!("idle compaction skipped: {e}");
                    }
                }
                continue;
            }
        }};
        let restarts = idle_restarts(&job);
        match job {
            Job::Scheduled(job) => job.execute(&mut agent, &mut bg, &goal).await,
            Job::Prompt(_) | Job::Pursue | Job::ResumeCheck => {
                let count = !matches!(job, Job::ResumeCheck);
                let cid = if let Job::Prompt(p) = &job { p.client_id.clone() } else { bp_core::inbox::new_client_id() };
                let start = crate::execution::Start::new(&agent, &bg.fleet, cid);
                let out = if let Job::Prompt(p) = job {
                    agent.run_until_idle(p).await
                } else {
                    bp_core::agent::TurnOutcome { reason: bp_types::TurnEndReason::Stop, usage: Default::default(), steps: 0 }
                };
                if goal.lock().unwrap().is_some() {
                    // An exclusive command received while the supervisor is
                    // checking must be handled later, never consumed and lost.
                    let mut next = || match jobs.try_recv() {
                        Ok(Job::Prompt(p)) => Some(p),
                        Ok(other) => { deferred.push_back(other); None }
                        Err(_) => None,
                    };
                    let end = crate::goal::pursue_inner(&mut agent, &goal, out, &mut next, count, &mut bg).await;
                    start.finish(&agent, &bg.fleet, end);
                }
            }
            Job::Undo => match agent.undo().await {
                Ok(files) => {
                    if let Some(g) = goal.lock().unwrap().as_ref() {
                        g.checkpoint(&h);
                    }
                    say(format!("Undid the last change: {}", files.join(", ")));
                }
                Err(e) => say(format!("Undo: {e}")),
            },
            Job::Redo => match agent.redo().await {
                Ok(files) => {
                    if let Some(g) = goal.lock().unwrap().as_ref() {
                        g.checkpoint(&h);
                    }
                    say(format!("Redid: {}", files.join(", ")));
                }
                Err(e) => say(format!("Redo: {e}")),
            },
            Job::Compact => match agent.compact("manual").await {
                Ok(_) => {}
                Err(e) => say(format!("Compact: {e}")),
            },
            Job::SetModel(spec) => {
                let r = bp_core::Config::load(&agent.cwd)
                    .and_then(|cfg| Ok((cfg, bp_core::config::registry()?)))
                    .and_then(|(cfg, reg)| cfg.resolve_model(&spec, &reg));
                match r {
                    Ok(m) => {
                        agent.set_model(m);
                        say(format!("Model: {}", agent.model.label()));
                        model_changed(&agent);
                    }
                    Err(e) => say(format!("Model: {e}")),
                }
            }
            Job::SetThinking(l) => match bp_llm::ThinkingLevel::parse(&l) {
                Some(level) => {
                    agent.set_thinking(level);
                    say(format!(
                        "Thinking: {}",
                        agent.model.info.effective_thinking(agent.thinking).as_str()
                    ));
                    model_changed(&agent);
                }
                None => say(format!("Thinking: unknown level {l}")),
            },
        }
        match restarts {
            Some(true) => {
                due = Idle::from_config(&compaction, agent.model.info.idle_compact_minutes)
                    .map(|i| (tokio::time::Instant::now() + i.after, i))
            }
            Some(false) => due = None,
            None => {}
        }
    }
}

/// The TUI; `/sessions`, `/new` and `/resume` leave one session for
/// another without leaving bp.
pub async fn run(mut opts: setup::SetupOptions) -> Result<i32> {
    loop {
        match run_session(&opts).await? {
            Exit::Quit(code) => return Ok(code),
            Exit::Switch(target) => {
                opts.continue_last = false;
                opts.resume = target;
            }
            // Only comes back when the new binary could not be started.
            Exit::Upgrade { exe, session, cwd } => {
                let e = crate::upgrade::exec(&exe, &session, &cwd);
                eprintln!(
                    "bp: could not start the new build ({e}); resume with `bp --resume {session}`"
                );
                return Ok(1);
            }
        }
    }
}

enum Exit {
    Quit(i32),
    /// Another session (`None`: a new one).
    Switch(Option<String>),
    /// A rebuilt `bp` takes this session over.
    Upgrade {
        exe: std::path::PathBuf,
        session: String,
        cwd: String,
    },
}

async fn run_session(opts: &setup::SetupOptions) -> Result<Exit> {
    let built = match setup::build(opts) {
        Ok(b) => b,
        // A bad /resume target: say so and come back to a new session.
        Err(e) if opts.resume.is_some() => {
            eprintln!("bp: {e}");
            let mut fresh = opts.clone();
            fresh.resume = None;
            return Box::pin(run_session(&fresh)).await;
        }
        Err(e) => return Err(e),
    };
    let agent = built.agent;
    let h = agent.handle();
    let model = agent.model.label();
    let thinking = agent
        .model
        .info
        .effective_thinking(agent.thinking)
        .as_str()
        .to_string();
    let limit = agent.model.info.context;
    let session_id = agent.session_id.clone();
    let cwd = agent.cwd.display().to_string();
    let history_msgs: Vec<String> = agent
        .messages
        .iter()
        .filter(|m| m.role == bp_types::Role::User && !m.synthetic)
        .map(|m| m.text())
        .collect();
    let resumed_items: Vec<bp_types::Message> = agent.messages.clone();
    let resumed_prefix = agent.noted_prefix;

    let (job_tx, job_rx) = mpsc::unbounded_channel();
    let mut app = App::new(
        h.clone(),
        job_tx,
        model,
        thinking,
        limit,
        session_id,
        cwd,
        built.modes.clone(),
    );
    let cfg = bp_core::Config::load(std::path::Path::new(&app.cwd)).ok();
    let summary_on = cfg.as_ref().and_then(|c| c.summary).unwrap_or(true);
    let prefs = cfg
        .as_ref()
        .map(|c| settings::Prefs::from_config(&c.tui))
        .unwrap_or_default();
    if cfg.as_ref().and_then(|c| c.image_ocr) == Some(false) {
        app.image_ocr = false;
    }
    {
        let mut s = app.summary.lock().unwrap();
        s.set(summary_on);
        if let Some(p) = built.session_path.as_deref().filter(|_| built.resumed) {
            s.history = crate::summary::load(p);
            s.text = s
                .history
                .last()
                .map(|(_, t)| t.clone())
                .filter(|_| summary_on);
        }
    }
    app.prefs = prefs;
    app.children = Some(built.children.clone());
    app.budget = Some(built.budget.clone());
    app.reverse = Some(built.reverse.clone());
    if built.reverse.is_active() {
        app.notice(format!("◈ {}", built.reverse.status_text()));
    }
    let summarizer = crate::summary::spawn(h.clone(), app.summary.clone());
    let user_turns = resumed_items
        .iter()
        .filter(|m| m.role == bp_types::Role::User && !m.synthetic)
        .count();
    *app.titles.lock().unwrap() = crate::title::load(
        built.session_path.as_deref().filter(|_| built.resumed),
        user_turns,
    );
    let titler = crate::title::spawn(h.clone(), app.titles.clone());
    let goal = app.goal.clone();
    let (restored_goal, restored_loops) = if built.resumed {
        built
            .session_path
            .as_deref()
            .and_then(|p| bp_core::session::read(p).ok())
            .map(|(_, entries)| {
                let path = bp_core::session::branch(&entries, None);
                (
                    crate::goal::Goal::restored(&path),
                    loops::restore_snapshot(&path),
                )
            })
            .unwrap_or((None, None))
    } else {
        (None, None)
    };
    if let Some(restored) = &restored_goal {
        *goal.lock().unwrap() = Some(restored.goal.clone());
    }
    if let Some((next_id, ls)) = restored_loops {
        let count = ls.len();
        app.restore_loops(next_id, ls);
        app.notice(format!(
            "⟲ Restored {count} loop(s) (paused). Use `/loop` to inspect or `/loop resume` to continue."
        ));
    }
    app.mcp = Some(built.mcp.clone());
    app.fleet = Some(built.fleet.clone());
    app.skills = built.skills.clone();
    app.input.set_history(history_msgs);
    app.questions = built.questions.clone();
    app.push(app::Item::Welcome {
        model: app.model.clone(),
        thinking: app.thinking.clone(),
        cwd: app.cwd.clone(),
        resumed: built.resumed,
    });
    if built.resumed {
        replay(&mut app, &resumed_items);
        if let Some((at, model, input)) = built.session_path.as_deref().and_then(last_request) {
            app.cache.resumed(at, model, input, resumed_prefix);
        }
        // The whole session's cost, compacted-away requests included.
        if let Some(path) = built.session_path.as_deref() {
            app.spend = past_spend(path, &app.prices);
        }
        app.notice(format!("Resumed session {}.", app.session_id));
    }
    if !built.restored_pending.is_empty() {
        let pending = bp_core::inbox::merge(built.restored_pending.clone());
        app.input.set(&pending.text);
        app.images = pending.images;
        app.notice(format!(
            "Restored {} pending message(s) from the previous run.",
            built.restored_pending.len()
        ));
    } else if let Some(u) = &built.unanswered {
        app.input.set(&u.text);
        app.images = u.images.clone();
        app.notice("The last message never got an answer; it is back in the input.");
    }
    if let Some(restored) = restored_goal.filter(|r| !r.goal.paused) {
        let g = &restored.goal;
        app.notice(format!("{} {} resumed.", g.glyph(), g.label()));
        if !built.restored_pending.is_empty() || built.unanswered.is_some() {
            let mut pending = bp_core::PendingInput::new(app.input.text());
            pending.images = std::mem::take(&mut app.images);
            app.input.set("");
            let _ = app.jobs.send(Job::Prompt(pending));
        } else if matches!(restored.phase.as_str(), "step" | "run")
            && restored.message.is_some()
            && !restored.input_started
        {
            let _ = app.jobs.send(Job::Prompt(bp_core::PendingInput::new(
                restored.message.unwrap(),
            )));
        } else if g.turns == 0
            && resumed_items.iter().all(|m| m.role != bp_types::Role::User)
            && !g.initial_prompt().is_empty()
        {
            let _ = app
                .jobs
                .send(Job::Prompt(bp_core::PendingInput::new(g.initial_prompt())));
        } else if restored.phase == "check" {
            let _ = app.jobs.send(Job::ResumeCheck);
        } else {
            let _ = app.jobs.send(Job::Pursue);
        }
    }
    if let Some(l) = &built.lifecycle {
        l.fire("SessionStart", None, None, None);
    }
    // Prompts from the session socket start a turn through the same queue.
    let (start_tx, mut start_rx) = mpsc::unbounded_channel::<bp_core::PendingInput>();
    // Background subagents report the same way: a new turn when idle.
    let bg = crate::execution::Background::attach(&agent, built.fleet.clone());
    // So do background commands that end on their own.
    bp_tools::terminals::global().attach(
        &app.session_id,
        bp_tools::fleet::Delivery {
            handle: h.clone(),
            idle: start_tx.clone(),
        },
    );
    let me = crate::socket::Me {
        session_id: app.session_id.clone(),
        cwd: std::path::PathBuf::from(&app.cwd),
        summary: app.summary.clone(),
        jobs: Some(app.jobs.clone()),
    };
    let socket = crate::socket::serve(me, h.clone(), start_tx);
    {
        let jobs = app.jobs.clone();
        tokio::spawn(async move {
            while let Some(p) = start_rx.recv().await {
                if jobs.send(Job::Prompt(p)).is_err() {
                    break;
                }
            }
        });
    }
    let compaction = cfg
        .as_ref()
        .map(|c| c.compaction.clone())
        .unwrap_or_default();
    let runner_task = tokio::spawn(runner(agent, job_rx, goal, compaction, bg));

    // Events from the agent, into the UI loop.
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<AgentEvent>();
    {
        let mut rx = h.subscribe();
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(e) => {
                        if ev_tx.send(e).is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                }
            }
        });
    }

    enable_raw_mode()?;
    let mut out = stdout();
    out.execute(EnterAlternateScreen)?;
    out.execute(EnableMouseCapture)?;
    out.execute(EnableBracketedPaste)?;
    let _ = out.execute(PushKeyboardEnhancementFlags(
        KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES,
    ));
    // Once per process: a session switch comes back through here.
    static HOOK: std::sync::Once = std::sync::Once::new();
    HOOK.call_once(|| {
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal();
            prev_hook(info);
        }));
    });
    let mut term = ratatui::Terminal::new(ratatui::backend::CrosstermBackend::new(stdout()))?;
    let mut cache = view::Cache::default();
    let mut events = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    let mut frame = tokio::time::interval(Duration::from_millis(16));
    frame.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // A rebuilt bp takes the session over once it is idle; a session with no
    // file could not be resumed by it, so it is not watched.
    let mut watch = built
        .session_path
        .as_ref()
        .and_then(|_| crate::upgrade::Watch::new());
    let mut upgrade: Option<(String, String)> = None;
    if std::env::var_os(crate::upgrade::ENV).is_some() {
        std::env::remove_var(crate::upgrade::ENV);
        app.notice("Switched to the new build of bp.");
    }

    let result: Result<()> = async {
        loop {
            if app.dirty {
                // Shown whole (synchronized output): no half-drawn frames.
                write!(stdout(), "\x1b[?2026h")?;
                term.draw(|f| view::draw(f, &mut app, &mut cache))?;
                write!(stdout(), "\x1b[?2026l")?;
                stdout().flush()?;
                app.dirty = false;
            }
            if app.quit {
                break;
            }
            tokio::select! {
                ev = events.next() => match ev {
                    Some(Ok(Event::Key(k))) if k.kind != KeyEventKind::Release => app.on_key(k),
                    Some(Ok(Event::Mouse(m))) => app.on_mouse(m),
                    Some(Ok(Event::Paste(s))) => app.on_paste(s),
                    Some(Ok(Event::Resize(..))) => app.dirty = true,
                    Some(Ok(_)) => {}
                    Some(Err(_)) | None => break,
                },
                Some(e) = ev_rx.recv() => {
                    app.on_event(e);
                    while let Ok(e) = ev_rx.try_recv() {
                        app.on_event(e);
                    }
                }
                _ = tick.tick() => {
                    // The /mcp list shows connections as they finish; the summary
                    // history its times ticking.
                    let agents_out = app.fleet.as_ref().is_some_and(|f| f.any_running());
                    if let Some(w) = watch.as_mut() {
                        if w.poll() {
                            app.notice("A new build of bp is in place: this session switches to it once it is idle (the conversation carries on).");
                        }
                        // Idle, and nothing lives only in this process: no
                        // turn or pursuit, loop, side chat, open question,
                        // background agent or terminal, nothing typed.
                        if w.ready
                            && !app.running()
                            && !app.goal_driving()
                            && !app.loops.iter().any(|l| l.running)
                            && app.side_chat.is_none()
                            && app.ask.is_none()
                            && app.picker.is_none()
                            && !agents_out
                            && bp_tools::terminals::global().running() == 0
                            && app.input.text().is_empty()
                        {
                            upgrade = Some((app.session_id.clone(), app.cwd.clone()));
                            break;
                        }
                    }
                    app.drain_side();
                    app.drain_side_chat();
                    app.drain_quiet_loops();
                    app.loop_tick();
                    app.poll_session_jobs();
                    let comp = app.completions.lock().unwrap().gen;
                    if comp != app.completions_seen {
                        app.completions_seen = comp;
                        app.dirty = true;
                    }
                    let summary = app.summary.lock().unwrap().gen;
                    if summary != app.summary_seen {
                        app.summary_seen = summary;
                        app.dirty = true;
                    }
                    if app.running() || app.goal_active() || !app.loops.is_empty() || app.mcp_sel.is_some() || app.summary_view.is_some() || agents_out || app.side_chat.as_ref().is_some_and(|s| s.busy) || app.toast.as_ref().is_some_and(|(_, t)| t.elapsed().as_secs() < 3) {
                        app.dirty = true;
                    }
                }
                _ = frame.tick(), if app.animating() => app.animate(),
            }
        }
        Ok(())
    }
    .await;
    // Leave the conversation in the scrollback, the input box gone.
    restore_terminal();
    // Before anything that may wait: a kill while we wait must not leave
    // a dev server behind.
    bp_tools::terminals::global().shutdown();
    // Stop any isolated `--quiet` loop checks in flight.
    app.cancel_quiet_loops();
    // A goal check in flight would hold the runner past its grace period.
    if let Some(g) = app.goal.lock().unwrap().take() {
        g.cancel.cancel();
        g.announce(&h, "stop", None, Some("the session closed".into()));
    }
    summarizer.abort();
    titler.abort();
    let switch = app.switch.take();
    drop(socket);
    built.fleet.detach();
    bp_tools::terminals::global().detach(&app.session_id);
    built.fleet.shutdown().await;
    h.abort();
    drop(app);
    let _ = tokio::time::timeout(Duration::from_secs(3), runner_task).await;
    if let Some(l) = &built.lsp {
        l.shutdown_all().await;
    }
    built.mcp.shutdown();
    if let Some(l) = &built.lifecycle {
        l.fire("SessionEnd", None, None, None);
        l.flush().await;
    }
    result?;
    if let (Some((session, cwd)), Some(w)) = (upgrade, watch) {
        return Ok(Exit::Upgrade {
            exe: w.path,
            session,
            cwd,
        });
    }
    if let Some(target) = switch {
        return Ok(Exit::Switch(target));
    }
    if let Some(p) = &built.session_path {
        eprintln!(
            "bp: session saved; resume with `bp --resume {}`",
            p.file_stem()
                .and_then(|s| s.to_str())
                .and_then(|s| s.rsplit_once('_'))
                .map(|(_, id)| id)
                .unwrap_or("")
        );
    }
    Ok(Exit::Quit(0))
}

/// When a session's last answer came, from which model, and its input:
/// only the assistant lines of the file are parsed.
fn last_request(path: &std::path::Path) -> Option<(std::time::SystemTime, String, u64)> {
    use std::io::BufRead;
    let f = std::fs::File::open(path).ok()?;
    let line = std::io::BufReader::new(f)
        .lines()
        .map_while(Result::ok)
        .filter(|l| l.contains("\"role\":\"assistant\"") && l.contains("\"usage\""))
        .last()?;
    let v: serde_json::Value = serde_json::from_str(&line).ok()?;
    let at = chrono::DateTime::parse_from_rfc3339(v["timestamp"].as_str()?).ok()?;
    let meta = &v["message"]["meta"];
    let model = format!(
        "{}/{}",
        meta["provider"].as_str().unwrap_or(""),
        meta["model"].as_str().unwrap_or("")
    );
    let u = &meta["usage"];
    let input = ["input", "cache_read", "cache_write"]
        .iter()
        .map(|k| u[*k].as_u64().unwrap_or(0))
        .sum();
    Some((std::time::SystemTime::from(at), model, input))
}

/// What a session file's requests cost at list prices.
fn past_spend(path: &std::path::Path, prices: &bp_llm::Registry) -> crate::tui::app::Spend {
    use std::io::BufRead;
    let mut spend = crate::tui::app::Spend::default();
    let Ok(f) = std::fs::File::open(path) else {
        return spend;
    };
    for line in std::io::BufReader::new(f)
        .lines()
        .map_while(Result::ok)
        .filter(|l| l.contains("\"role\":\"assistant\"") && l.contains("\"usage\""))
    {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        let meta = &v["message"]["meta"];
        let Ok(u) = serde_json::from_value::<bp_types::Usage>(meta["usage"].clone()) else {
            continue;
        };
        let price = meta["model"]
            .as_str()
            .and_then(|m| prices.resolve(m).0.price);
        spend.add(price.as_ref(), &u);
    }
    spend
}

/// Show a resumed conversation in the transcript.
fn replay(app: &mut App, msgs: &[bp_types::Message]) {
    use bp_types::{Part, Role};
    for m in msgs {
        match m.role {
            Role::User if m.synthetic => match bp_core::compact::summary_of(m) {
                Some(summary) => app.push(app::Item::Compacted {
                    head: "Earlier conversation, as summarized:".into(),
                    summary,
                }),
                None => app.on_event(AgentEvent::Notice {
                    message: "(earlier conversation summarized)".into(),
                }),
            },
            Role::User => {
                let images = m
                    .parts
                    .iter()
                    .filter_map(|p| {
                        if let Part::Image { path, .. } = p {
                            Some(path.clone())
                        } else {
                            None
                        }
                    })
                    .collect();
                app.on_event(AgentEvent::UserMessage {
                    client_id: None,
                    text: without_reminders(&m.text()),
                    images,
                })
            }
            Role::Assistant => {
                let shown = m.parts.iter().any(|p| match p {
                    Part::Text { text } | Part::Thinking { text, .. } => !text.trim().is_empty(),
                    _ => false,
                });
                if shown {
                    app.on_event(AgentEvent::MessageStart {
                        role: Role::Assistant,
                    });
                    app.on_event(AgentEvent::MessageEnd { message: m.clone() });
                }
                for p in &m.parts {
                    if let Part::ToolCall { id, name, args } = p {
                        app.on_event(AgentEvent::ToolExecutionStart {
                            id: id.clone(),
                            name: name.clone(),
                            args: args.clone(),
                        });
                    }
                }
            }
            Role::Tool => {
                let id = m.tool_call_id.clone().unwrap_or_default();
                app.on_event(AgentEvent::ToolExecutionEnd {
                    id,
                    name: m.tool_name.clone().unwrap_or_default(),
                    output: m.text(),
                    is_error: m.is_error,
                    duration_ms: 0,
                    metadata: serde_json::Value::Null,
                });
            }
            Role::System => {}
        }
    }
}

/// A user message as the user typed it: the `<system-reminder>` blocks bp
/// stores with it (Reverse Mode's state) are for the model.
fn without_reminders(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(i) = rest.find("<system-reminder>") {
        out.push_str(&rest[..i]);
        match rest[i..].find("</system-reminder>") {
            Some(j) => rest = &rest[i + j + "</system-reminder>".len()..],
            None => {
                rest = "";
                break;
            }
        }
    }
    out.push_str(rest);
    out.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_resumed_user_message_shows_without_bp_reminders() {
        let t = "fix it\n<system-reminder>\n<reverse-mode-state>\nphase\n</reverse-mode-state>\n</system-reminder>";
        assert_eq!(super::without_reminders(t), "fix it");
    }

    use super::*;
    use bp_core::config::CompactionConfig;

    #[test]
    fn idle_compaction_is_on_by_default_at_thirty_minutes_and_200k() {
        let i = Idle::from_config(&CompactionConfig::default(), None).unwrap();
        assert_eq!((i.after.as_secs(), i.min_tokens), (1800, 200_000));
        let set = Idle::from_config(
            &CompactionConfig {
                idle_minutes: Some(5),
                idle_min_tokens: Some(1000),
                ..Default::default()
            },
            None,
        )
        .unwrap();
        assert_eq!((set.after.as_secs(), set.min_tokens), (300, 1000));
        assert!(Idle::from_config(
            &CompactionConfig {
                idle_minutes: Some(0),
                ..Default::default()
            },
            None
        )
        .is_none());
        assert!(Idle::from_config(
            &CompactionConfig {
                auto: Some(false),
                ..Default::default()
            },
            None
        )
        .is_none());
    }

    #[test]
    fn a_models_idle_minutes_beat_the_configs() {
        let c = CompactionConfig {
            idle_minutes: Some(30),
            ..Default::default()
        };
        assert!(
            Idle::from_config(&c, Some(0)).is_none(),
            "a DeepSeek entry turns it off"
        );
        assert_eq!(
            Idle::from_config(&c, Some(10)).unwrap().after.as_secs(),
            600
        );
        assert_eq!(Idle::from_config(&c, None).unwrap().after.as_secs(), 1800);
        let deepseek = bp_llm::Registry::builtin().resolve("deepseek-v4.1-flash").0;
        assert_eq!(deepseek.idle_compact_minutes, Some(0));
        assert_eq!(
            bp_llm::Registry::builtin()
                .resolve("claude-opus-5-5")
                .0
                .idle_compact_minutes,
            None
        );
    }

    #[test]
    fn only_a_sent_request_restarts_the_idle_wait_and_a_model_switch_drops_it() {
        assert_eq!(idle_restarts(&Job::Pursue), Some(true));
        assert_eq!(idle_restarts(&Job::SetModel("x/y".into())), Some(false));
        assert_eq!(idle_restarts(&Job::Undo), None);
        assert_eq!(idle_restarts(&Job::Compact), None);
    }
}

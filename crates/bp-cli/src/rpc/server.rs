//! A single writer and a single owner of Agent. While exclusive work runs,
//! keep servicing the live controls (including abort, replay and questions).
//! Exclusive commands retain arrival order; no sleeps to flush the last events.

use super::{agent_call, answer, dismiss, goal_from, handle_cmd, pending_from, response};
use crate::execution::{self, Background};
use crate::goal::{Goal, SharedGoal};
use crate::setup::{self, Built, SetupOptions};
use bp_core::{session, Agent, Handle, PendingInput};
use bp_tools::{agents::Questions, fleet::Fleet};
use bp_types::{AgentEvent, SessionState};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, Lines};
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;

const VERSION: u32 = 2;
const COMMANDS: &[&str] = &[
    "capabilities", "get_state", "get_messages", "get_model", "set_model", "set_thinking",
    "prompt", "steer", "queue", "follow_up", "queue_list", "queue_remove", "queue_pop_last",
    "answer", "dismiss", "abort", "compact", "undo", "redo", "state.snapshot", "events.replay",
    "session.list", "session.fork", "session.resume", "session.compact", "turn.start", "turn.cancel",
    "agent.list", "agent.steer", "agent.stop", "agent.result", "agent.diff", "diff.list", "diff.show", "diff.restore",
    "goal.start", "goal.status", "goal.stop", "goal.resume", "budget.get", "budget.set",
];

type Reply = Result<Value, String>;

/// Bounded in-memory replay, scoped to one attachment. A different stream
/// or an evicted cursor asks the client to fetch a snapshot, never to guess.
struct Journal {
    stream: String,
    seq: u64,
    bytes: usize,
    lost: u64,
    events: VecDeque<(Value, usize)>,
}

impl Journal {
    fn new() -> Self {
        Self { stream: session::new_session_id(), seq: 0, bytes: 0, lost: 0, events: VecDeque::new() }
    }

    fn record(&mut self, mut v: Value) -> Value {
        self.seq += 1;
        v["seq"] = json!(self.seq);
        if v["type"] == "events_lost" { self.lost = self.seq; }
        let size = serde_json::to_vec(&v).map_or(0, |s| s.len());
        self.bytes += size;
        self.events.push_back((v.clone(), size));
        while self.bytes > 4 * 1024 * 1024 || self.events.len() > 1024 {
            if let Some((_, n)) = self.events.pop_front() { self.bytes -= n; }
        }
        v
    }

    fn replay(&self, cmd: &Value) -> Reply {
        let after = match cmd.get("after_seq").or_else(|| cmd.get("after")) {
            Some(v) => v.as_u64().ok_or("after_seq must be a nonnegative integer")?,
            None => 0,
        };
        let first = self.seq + 1 - self.events.len() as u64;
        let wrong = cmd.get("stream_id").is_some_and(|v| v.as_str() != Some(&self.stream));
        let gap = wrong || after > self.seq || after < first - 1 || after < self.lost;
        let events: Vec<_> = self.events.iter().filter(|(v, _)| !wrong && v["seq"].as_u64().unwrap() > after).map(|(v, _)| v).collect();
        Ok(json!({"stream_id": self.stream,"oldest_seq":first,"latest_seq":self.seq,"gap":gap,"events":events}))
    }
}

struct Resources {
    opts: SetupOptions,
    pin_cwd: bool,
    lifecycle: Option<Arc<bp_core::lifecycle::Lifecycle>>,
    mcp: Arc<bp_tools::mcp::Mcp>,
    lsp: Option<Arc<bp_tools::lsp::Lsp>>,
}

struct Session {
    agent: Agent,
    fleet: Arc<Fleet>,
    questions: Option<Arc<Questions>>,
    resources: Option<Resources>,
    recovered: Vec<Value>,
    saved_goal: Option<Goal>,
    last_result: Option<Value>,
}

impl Session {
    fn new(b: Built, opts: SetupOptions, pin_cwd: bool) -> Self {
        let recovered = b.restored_pending.iter().chain(b.unanswered.as_ref())
            .map(|p| json!({"client_id":p.client_id,"message":p.text,"images":p.images})).collect();
        let (last_result, saved_goal) = b.session_path.as_ref().filter(|_| b.resumed).and_then(|p| session::read(p).ok())
            .map(|(_,entries)| {
                let path = session::branch(&entries, None);
                let result = path.iter().rev().find_map(|e| match &e.body {
                    session::EntryBody::Custom { kind, data } if kind == "run_result" => Some(data.clone()),
                    _ => None,
                });
                let goal = Goal::restored(&path).map(|mut r| { r.goal.paused = true; r.goal });
                (result, goal)
            }).unwrap_or_default();
        Self { agent: b.agent, fleet: b.fleet, questions: b.questions, recovered, last_result, saved_goal,
            resources: Some(Resources { opts, pin_cwd, lifecycle: b.lifecycle, mcp: b.mcp, lsp: b.lsp }) }
    }

    async fn resume(&self, cmd: &Value) -> Result<Self, String> {
        let resources = self.resources.as_ref().ok_or("session switching unavailable")?;
        if resources.opts.no_session { return Err("sessions are disabled".into()); }
        let id = cmd["session_id"].as_str().ok_or("missing session_id")?.to_owned();
        let mut opts = resources.opts.clone();
        let pinned = resources.pin_cwd;
        let cwd = self.agent.cwd.clone();
        tokio::task::spawn_blocking(move || {
            let path = session::find_by_id(&id).ok_or("unknown or ambiguous session_id")?;
            let header = session::read_header(&path).map_err(|e| e.to_string())?;
            let target = PathBuf::from(&header.cwd).canonicalize().map_err(|e| format!("session directory: {e}"))?;
            if pinned && cwd != target { return Err("cannot switch out of the isolated worktree".into()); }
            opts.resume = Some(header.id);
            opts.continue_last = false;
            opts.cwd = target;
            let built = setup::build(&opts).map_err(|e| format!("{e:#}"))?;
            Ok(Session::new(built, opts, pinned))
        }).await.map_err(|e| e.to_string())?
    }

    async fn close(&self) {
        self.fleet.detach();
        self.fleet.shutdown().await;
        bp_tools::terminals::global().detach(&self.agent.session_id);
        if let Some(q) = &self.questions { q.close(); }
        if let Some(r) = &self.resources {
            bp_tools::terminals::global().shutdown();
            r.mcp.shutdown();
            if let Some(l) = &r.lsp { l.shutdown_all().await; }
            if let Some(l) = &r.lifecycle {
                l.fire("SessionEnd", None, None, None);
                l.flush().await;
            }
        }
    }
}

struct Live {
    handle: Handle,
    id: String,
    cwd: PathBuf,
    budget: Arc<bp_core::budget::Budget>,
    fleet: Arc<Fleet>,
    questions: Option<Arc<Questions>>,
    goal: SharedGoal,
    cancel: CancellationToken,
    recovered: Vec<Value>,
    last_result: Option<Value>,
}

impl Live {
    fn supervise_question(&self, event: &AgentEvent) {
        let AgentEvent::Question { id, questions } = event else { return };
        let Some(bridge) = self.questions.clone() else { return };
        let Some(g) = self.goal.lock().unwrap().clone().filter(|g| g.mode == crate::goal::Mode::Auto && !g.paused) else { return };
        let (id, questions, handle) = (id.clone(), questions.clone(), self.handle.clone());
        tokio::spawn(async move {
            let (answers, _) = crate::goal::answer_questions(&handle, &g, &questions).await;
            if !g.cancel.is_cancelled() { bridge.answer(&id, answers); }
        });
    }

    fn details(&self, journal: &Journal, busy: bool, full: bool) -> Value {
        let sent = self.handle.sent.lock().unwrap().clone();
        let model = sent.as_ref().map(|s| s.model.label());
        let thinking = sent.as_ref().map(|s| s.model.info.effective_thinking(s.thinking).as_str());
        let pending = self.questions.as_ref().map(|q| q.snapshot()).unwrap_or_default();
        let state = if !pending.is_empty() { SessionState::Waiting }
            else if busy { SessionState::Running } else { self.handle.state() };
        let count = sent.as_ref().map_or(0, |s| s.context.len());
        let mut v = json!({"session_id":self.id,"protocol_version":VERSION,"stream_id":journal.stream,"latest_seq":journal.seq,
            "state":state,"running":busy || self.handle.is_running(),"model":model,"thinking":thinking,
            "cwd":self.cwd,"messages":count,"message_count":count,"budget":self.budget.snapshot(),"goal":self.goal_status()});
        if full {
            let queue = self.handle.inbox.snapshot();
            v["history"] = sent.as_ref().map(|s| json!(s.context.as_ref())).unwrap_or(json!([]));
            v["pending"] = json!({"queued":queue.queued, "steers":queue.steers,"rejected":queue.rejected});
            v["questions"] = json!(pending);
            v["agents"] = json!(self.fleet.views());
            v["last_result"] = json!(self.last_result);
            v["recovered_inputs"] = json!(self.recovered);
        }
        v
    }

    fn goal_status(&self) -> Value {
        let slot = self.goal.lock().unwrap();
        let Some(g) = slot.as_ref() else { return json!({"active":false}) };
        json!({"active":!g.paused,"mode":g.label().to_lowercase(),"condition":g.condition,"verify":g.verify,
            "verify_timeout_secs":g.verify_timeout_secs,"turns":g.turns,"max_turns":g.max_turns(),
            "checking":g.checking,"paused":g.paused,"last_reason":g.last_reason})
    }

    fn abort(&self) {
        self.cancel.cancel();
        self.handle.abort();
        self.fleet.cancel_pending();
        if let Some(g) = self.goal.lock().unwrap().as_ref() { g.cancel.cancel(); }
    }

    fn immediate(&self, kind: &str, cmd: &Value, journal: &Journal, busy: bool) -> Option<Reply> {
        let aid = || cmd["agent_id"].as_str().or_else(|| cmd["agent"].as_str()).ok_or("missing agent_id");
        Some(match kind {
            "capabilities" => Ok(json!({"protocol_version":VERSION,"commands":COMMANDS})),
            "get_state" | "state.snapshot" => Ok(self.details(journal, busy, kind == "state.snapshot")),
            "events.replay" => journal.replay(cmd),
            "agent.list" => Ok(json!({"agents":self.fleet.views()})),
            "agent.stop" => (|| {
                self.fleet.stop(aid()?)?;
                Ok(json!({"stopping":true}))
            })(),
            "agent.steer" => (|| {
                self.fleet.steer(aid()?, cmd["message"].as_str().ok_or("missing message")?)?;
                Ok(json!({"steered":true}))
            })(),
            "agent.result" => (|| {
                let id = aid()?;
                Ok(json!({"agent":self.fleet.view(id),"result":self.fleet.preview(id)?}))
            })(),
            "budget.get" => Ok(json!(self.budget.snapshot())),
            "budget.set" => (|| {
                let value = cmd.get("limit_usd").or_else(|| cmd.get("max_cost")).ok_or("missing limit_usd")?;
                let cap = if value.is_null() { None } else { Some(value.as_f64().filter(|n| n.is_finite() && *n > 0.).ok_or("limit_usd must be positive or null")?) };
                self.budget.set_limit(cap);
                Ok(json!(self.budget.snapshot()))
            })(),
            "goal.status" => Ok(self.goal_status()),
            "goal.stop" => {
                if self.goal.lock().unwrap().is_none() { return Some(Err("no active goal".into())); }
                self.abort();
                if let Some(g) = self.goal.lock().unwrap().take() { g.announce(&self.handle, "stop", None, Some("stopped by client".into())); }
                Ok(json!({"stopped":true}))
            }
            "turn.cancel" | "abort" => { self.abort(); Ok(json!({})) }
            "answer" => answer(self.questions.as_deref(), cmd),
            "dismiss" => dismiss(self.questions.as_deref(), cmd),
            "goal.start" | "goal.resume" | "session.resume" if busy => Err("session busy".into()),
            "prompt" | "turn.start" if busy && self.handle.is_running() => {
                let p = match pending_from(cmd) { Ok(p) => p, Err(e) => return Some(Err(e)) };
                let cid = p.client_id.clone();
                match self.handle.try_steer(p) {
                    Ok(steered) => Ok(json!({"client_id":cid,"steered":steered})),
                    Err(_) => return None,
                }
            }
            _ => return handle_cmd(&self.handle, kind, cmd),
        })
    }
}

struct Wire<R> {
    lines: Lines<BufReader<R>>,
    out: mpsc::UnboundedSender<Value>,
    events: broadcast::Receiver<AgentEvent>,
    journal: Journal,
    deferred: VecDeque<Value>,
    eof: bool,
}

impl<R: AsyncRead + Unpin> Wire<R> {
    fn emit(&mut self, event: Value) {
        let _ = self.out.send(self.journal.record(event));
    }

    fn event(&mut self, event: AgentEvent) {
        if let Ok(v) = serde_json::to_value(event) { self.emit(v); }
    }

    fn flush(&mut self) {
        loop {
            match self.events.try_recv() {
                Ok(ev) => self.event(ev),
                Err(broadcast::error::TryRecvError::Lagged(n)) => self.emit(json!({"type":"events_lost","count":n})),
                Err(_) => break,
            }
        }
    }

    fn reply(&self, cmd: &Value, result: Reply) {
        let _ = self.out.send(response(&cmd["id"], cmd["type"].as_str().unwrap_or(""), result));
    }

    fn parse(&self, line: &str) -> Option<Value> {
        match serde_json::from_str::<Value>(line) {
            Ok(v) if v["type"].is_string() => Some(v),
            _ => {
                let _ = self.out.send(response(&Value::Null, "parse", Err("expected a JSON object with a type".into())));
                None
            }
        }
    }

    /// An exclusive operation can take minutes. Keep accepting messages
    /// and draining events while it holds the agent, even during verify.
    async fn busy<T>(&mut self, live: &Live, work: impl std::future::Future<Output = T>) -> T {
        tokio::pin!(work);
        loop {
            tokio::select! {
                biased;
                result = &mut work => {
                    self.flush();
                    return result;
                }
                ev = self.events.recv() => match ev {
                    Ok(ev) => {
                        live.supervise_question(&ev);
                        self.event(ev);
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => self.emit(json!({"type":"events_lost","count":n})),
                    Err(_) => live.abort(),
                },
                line = self.lines.next_line(), if !self.eof => {
                    let Ok(Some(line)) = line else {
                        self.eof = true;
                        // A one-shot pipe may close immediately after sending a
                        // prompt. Finish accepted work unless waiting for input.
                        if live.questions.as_ref().is_some_and(|q| q.close() > 0) { live.abort(); }
                        continue;
                    };
                    let Some(cmd) = self.parse(&line) else { continue };
                    if let Some(r) = live.immediate(cmd["type"].as_str().unwrap(), &cmd, &self.journal, true) {
                        self.reply(&cmd, r);
                    } else {
                        self.deferred.push_back(cmd);
                    }
                }
                _ = self.out.closed(), if !self.eof => {
                    self.eof = true;
                    live.abort();
                }
            }
        }
    }
}

async fn serve_session<R: AsyncRead + Unpin>(session: &mut Session, wire: &mut Wire<R>) -> Option<Session> {
    let h = session.agent.handle();
    let mut live = Live {
        handle: h.clone(), id: session.agent.session_id.clone(), cwd: session.agent.cwd.clone(),
        budget: session.agent.env.budget.clone(), fleet: session.fleet.clone(), questions: session.questions.clone(),
        goal: execution::shared_goal(session.saved_goal.take()), cancel: CancellationToken::new(),
        recovered: std::mem::take(&mut session.recovered), last_result: session.last_result.take(),
    };
    wire.journal = Journal::new();
    wire.events = h.subscribe();
    wire.emit(json!({"type":"session_info","session_id":live.id,"protocol_version":VERSION,
        "stream_id":wire.journal.stream,"cwd":live.cwd,"model":session.agent.model.label(),"commands":COMMANDS}));
    if let Some(l) = session.resources.as_ref().and_then(|r| r.lifecycle.as_ref()) {
        l.fire("SessionStart", None, None, None);
    }
    let mut bg = Background::attach(&session.agent, session.fleet.clone());
    let (terminal_tx, mut terminal_rx) = mpsc::unbounded_channel();
    if session.resources.is_some() {
        bp_tools::terminals::global().attach(&live.id, bp_tools::fleet::Delivery { handle: h.clone(), idle: terminal_tx.clone() });
    }
    loop {
        let (cmd, terminal) = if let Some(v) = wire.deferred.pop_front() {
            (v, None)
        } else if wire.eof {
            break;
        } else {
            tokio::select! {
                line = wire.lines.next_line() => {
                    let Ok(Some(line)) = line else { break };
                    let Some(v) = wire.parse(&line) else { continue };
                    (v, None)
                }
                Some(p) = terminal_rx.recv() => (json!({"type":"prompt"}), Some(p)),
                ev = wire.events.recv() => {
                    match ev {
                        Ok(ev) => wire.event(ev),
                        Err(broadcast::error::RecvError::Lagged(n)) => wire.emit(json!({"type":"events_lost","count":n})),
                        Err(_) => break,
                    }
                    continue;
                }
                _ = wire.out.closed() => break,
            }
        };
        let kind = cmd["type"].as_str().unwrap_or("");
        if let Some(r) = live.immediate(kind, &cmd, &wire.journal, false) {
            wire.reply(&cmd, r);
            continue;
        }
        live.cancel = CancellationToken::new();
        h.set_parent_cancel(live.cancel.clone());
        match kind {
            "session.resume" => {
                if cmd["session_id"] == live.id {
                    wire.reply(&cmd, Ok(json!({"session_id":live.id})));
                    continue;
                }
                match session.resume(&cmd).await {
                    Ok(next) => {
                        wire.reply(&cmd, Ok(json!({"session_id":next.agent.session_id})));
                        return Some(next);
                    }
                    Err(e) => wire.reply(&cmd, Err(e)),
                }
            }
            "prompt" | "turn.start" | "goal.start" | "goal.resume" => {
                bg.timeout = match cmd.get("timeout_secs") {
                    Some(t) => match super::positive(t, "timeout_secs") {
                        Ok(n) => Some(std::time::Duration::from_secs(n)),
                        Err(e) => { wire.reply(&cmd, Err(e)); continue; }
                    }
                    None => None,
                };
                let scheduled = terminal.is_some();
                let recheck = kind == "goal.resume";
                let (input, goal) = if recheck {
                    let Some(g) = live.goal.lock().unwrap().take() else {
                        wire.reply(&cmd, Err("no saved goal to resume".into()));
                        continue;
                    };
                    (PendingInput::new(""), Some(g))
                } else if let Some(p) = terminal { (p, None) }
                else if kind == "goal.start" {
                    let g = match goal_from(&cmd) {
                        Ok(g) => g,
                        Err(e) => { wire.reply(&cmd, Err(e)); continue; }
                    };
                    let mut p = PendingInput::new(g.initial_prompt());
                    if let Some(cid) = cmd["client_id"].as_str() { p.client_id = cid.to_owned(); }
                    (p, Some(g))
                } else {
                    match pending_from(&cmd) {
                        Ok(p) => (p, None),
                        Err(e) => { wire.reply(&cmd, Err(e)); continue; }
                    }
                };
                if !scheduled {
                    wire.reply(&cmd, Ok(json!({"client_id":input.client_id,"steered":false})));
                }
                let paused = if goal.is_none() { live.goal.lock().unwrap().take() } else { None };
                live.goal = execution::shared_goal(goal);
                bg.cancel = live.cancel.clone();
                let result = if recheck {
                    wire.busy(&live, execution::resume(&mut session.agent, input, &live.goal, &mut bg)).await
                } else {
                    wire.busy(&live, execution::run(&mut session.agent, input, &live.goal, &mut bg)).await
                };
                live.last_result = Some(result);
                // A client may already have answered an auto-mode question.
                // Do not let a late supervisor answer reach a later turn.
                live.cancel.cancel();
                h.set_parent_cancel(CancellationToken::new());
                if paused.is_some() { *live.goal.lock().unwrap() = paused; }
                wire.emit(json!({"type":"state","state":h.state(),"message":"settled"}));
            }
            _ => {
                let result = wire.busy(&live, agent_call(&mut session.agent, &live.fleet, &cmd)).await;
                wire.reply(&cmd, result);
            }
        }
    }
    None
}

async fn serve_io<R, W>(mut session: Session, reader: R, mut writer: W)
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (out, mut output) = mpsc::unbounded_channel::<Value>();
    let writer_task = tokio::spawn(async move {
        while let Some(v) = output.recv().await {
            let Ok(mut line) = serde_json::to_vec(&v) else { break };
            line.push(b'\n');
            if writer.write_all(&line).await.is_err() || writer.flush().await.is_err() { break; }
        }
    });
    let mut wire = Wire {
        lines: BufReader::new(reader).lines(), out, events: session.agent.handle().subscribe(),
        journal: Journal::new(), deferred: VecDeque::new(), eof: false,
    };
    loop {
        let next = serve_session(&mut session, &mut wire).await;
        session.close().await;
        wire.flush();
        let Some(next) = next else { break };
        session = next;
    }
    drop(wire);
    let _ = writer_task.await;
}

pub async fn serve_stdio(built: Built, opts: SetupOptions, pin_cwd: bool) {
    serve_io(Session::new(built, opts, pin_cwd), tokio::io::stdin(), tokio::io::stdout()).await;
}

#[test]
fn replay_detects_eviction_missing_events_and_a_different_process() {
    let mut log = Journal::new();
    for i in 0..1030 { log.record(json!({"type":"notice","n":i})); }
    let old = log.replay(&json!({"after_seq":1})).unwrap();
    assert_eq!(old["gap"], true);
    assert_eq!(old["oldest_seq"], 7);
    let recent = log.replay(&json!({"after_seq":1028})).unwrap();
    assert_eq!(recent["gap"], false);
    assert_eq!(recent["events"][0]["seq"], 1029);
    assert_eq!(recent["events"][1]["seq"], 1030);
    log.record(json!({"type":"events_lost","count":3}));
    assert_eq!(log.replay(&json!({"after_seq":1030})).unwrap()["gap"], true);
    assert_eq!(log.replay(&json!({"after_seq":1031,"stream_id":"old"})).unwrap()["gap"], true);
    assert_eq!(log.replay(&json!({"after_seq":1031})).unwrap()["gap"], false);
}

#[cfg(test)]
pub(super) async fn serve<R, W>(agent: Agent, reader: R, writer: W, fleet: Option<Arc<Fleet>>, questions: Option<Arc<Questions>>)
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let session = Session { agent, fleet: fleet.unwrap_or_default(), questions, resources: None, recovered: Vec::new(), last_result: None, saved_goal: None };
    serve_io(session, reader, writer).await;
}

//! The agent loop. One turn is one user submission and
//! may span several sampling steps; pending input follows Codex.

use crate::hooks::{Hooks, LoopState, ToolCallView, ToolGate, TurnDecision, TurnRequest};
use crate::inbox::{Inbox, PendingInput};
use crate::session::{EntryBody, SessionFile};
use crate::tool::{validate_args, RunEnv, ToolCtx, ToolOutput, ToolRegistry};
use bp_llm::{LlmError, Model, Request, ThinkingLevel};
use bp_types::{AgentEvent, Message, Part, Role, SessionState, StopReason, TurnEndReason, Usage};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, watch};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub struct RetryPolicy {
    pub max_attempts: u32,
    pub base: Duration,
    pub max_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        RetryPolicy {
            max_attempts: 5,
            base: Duration::from_secs(2),
            max_delay: Duration::from_secs(60),
        }
    }
}

impl RetryPolicy {
    fn delay(&self, attempt: u32, hint: Option<Duration>) -> Duration {
        if let Some(h) = hint {
            return h.min(self.max_delay * 5);
        }
        let exp = self
            .base
            .saturating_mul(1u32 << attempt.min(16))
            .min(self.max_delay);
        let jitter = 0.75 + rand::random::<f64>() * 0.5;
        exp.mul_f64(jitter)
    }
}

pub type SharedSession = Arc<Mutex<SessionFile>>;

pub struct AgentSetup {
    pub model: Model,
    pub thinking: Option<ThinkingLevel>,
    pub cwd: PathBuf,
    pub system: String,
    pub tools: ToolRegistry,
    pub hooks: Vec<Arc<dyn Hooks>>,
    pub session: Option<SharedSession>,
    pub messages: Vec<Message>,
    pub env: Arc<RunEnv>,
    pub instant_interrupt: bool,
    pub retry: RetryPolicy,
    pub client: reqwest::Client,
    pub compaction: crate::compact::Policy,
    /// Model for summaries; the main model when `None`.
    pub small_model: Option<Model>,
    /// Session entry ids of `messages` (from a resumed session), if known.
    pub message_ids: Vec<Option<String>>,
    pub snapshots: Option<crate::snapshot::Snapshots>,
    /// System prompt for titling a new session; `None` to skip.
    pub title_prompt: Option<String>,
}

/// One turn's file changes, for `/undo` and `/redo`.
#[derive(Debug, Clone)]
pub struct UndoRecord {
    pub before: String,
    pub after: String,
    pub files: Vec<String>,
    /// History length and session leaf before the turn.
    msg_len: usize,
    leaf: Option<String>,
    /// The turn's messages, kept for redo.
    removed: Vec<(Message, Option<String>)>,
    /// The complete branch includes the snapshot, TurnEnd and run receipt
    /// that follow the last assistant message.
    redo_leaf: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TurnOutcome {
    pub reason: TurnEndReason,
    pub usage: Usage,
    pub steps: u32,
}

/// The last request the agent sent, kept so a side call can repeat its
/// prefix exactly (and so be served from the provider's prompt cache).
#[derive(Clone)]
pub struct Sent {
    pub model: Model,
    pub system: String,
    pub tools: Vec<bp_llm::ToolSpec>,
    pub thinking: Option<ThinkingLevel>,
    /// The messages as sent: history (transformed by hooks), then the
    /// request's own tail.
    pub context: Arc<Vec<Message>>,
    pub budget: Arc<crate::budget::Budget>,
    pub client: reqwest::Client,
    pub session_id: String,
    /// Raised with every request and at every turn's end.
    pub seq: u64,
    /// When it was published.
    pub at: std::time::SystemTime,
    /// The system prompt and tool list, hashed: a change means the cached
    /// prefix is gone (an update, an MCP server switched).
    pub fingerprint: u64,
}

/// FNV-1a over the system prompt and the tools as sent.
pub fn prefix_fingerprint(system: &str, tools: &[bp_llm::ToolSpec]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    let mut eat = |b: &[u8]| {
        for x in b {
            h ^= *x as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
    };
    eat(system.as_bytes());
    for t in tools {
        eat(t.name.as_bytes());
        eat(t.description.as_bytes());
        eat(t.parameters.to_string().as_bytes());
    }
    h
}

/// Where a session's last request is kept (`Handle::sent`).
pub type SentSlot = Arc<Mutex<Option<Arc<Sent>>>>;

/// The parts of an agent other tasks (UI, RPC, schedulers) may touch while
/// it runs.
#[derive(Clone)]
pub struct Handle {
    pub inbox: Arc<Inbox>,
    /// The last request sent (at a turn's end: it plus the turn's last
    /// messages).
    pub sent: SentSlot,
    pub events: broadcast::Sender<AgentEvent>,
    cancel: Arc<Mutex<CancellationToken>>,
    parent_cancel: Arc<Mutex<Option<CancellationToken>>>,
    state: watch::Receiver<SessionState>,
    session_failed: Arc<std::sync::atomic::AtomicBool>,
    session: Option<SharedSession>,
    hooks: Arc<Vec<Arc<dyn Hooks>>>,
}

impl Handle {
    /// An event from outside the agent loop (the TUI, `/auto`): to the
    /// hooks, as the agent's own go, then to the listeners.
    pub fn emit(&self, ev: AgentEvent) {
        emit_to(&self.hooks, &self.events, ev);
    }

    /// A handle with no agent behind it: never running, nothing listens.
    pub fn detached() -> Handle {
        let (events, _) = broadcast::channel(16);
        let (_tx, state) = watch::channel(SessionState::Idle);
        Handle {
            inbox: Arc::new(Inbox::default()),
            sent: Arc::default(),
            events,
            cancel: Arc::new(Mutex::new(CancellationToken::new())),
            parent_cancel: Arc::new(Mutex::new(None)),
            state,
            session_failed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            session: None,
            hooks: Arc::default(),
        }
    }

    /// Bind an external cancellation token that cancels every current and
    /// future turn on this handle (eliminates startup races in subagents and
    /// `-p` Ctrl-C handlers).
    pub fn set_parent_cancel(&self, token: CancellationToken) {
        let cancelled = token.is_cancelled();
        *self.parent_cancel.lock().unwrap() = Some(token);
        if cancelled {
            self.abort();
        }
    }

    /// Cancel the active turn without retaining the handle (and its hooks)
    /// in the shared budget's callback.
    pub fn abort_signal(&self) -> impl Fn() + Send + Sync + 'static {
        let cancel = Arc::downgrade(&self.cancel);
        move || {
            if let Some(c) = cancel.upgrade() { c.lock().unwrap().cancel(); }
        }
    }

    pub fn abort(&self) {
        self.cancel.lock().unwrap().cancel();
    }

    pub fn is_running(&self) -> bool {
        self.inbox.is_running()
    }

    pub fn state(&self) -> SessionState {
        *self.state.borrow()
    }

    pub fn subscribe_state(&self) -> watch::Receiver<SessionState> {
        self.state.clone()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<AgentEvent> {
        self.events.subscribe()
    }

    fn record_pending(&self, p: &PendingInput, kind: &str) {
        self.append_session(EntryBody::PendingAdd {
            client_id: p.client_id.clone(),
            kind: kind.into(),
            text: p.text.clone(),
            images: p.images.clone(),
        });
    }

    /// Steer into the running turn. Returns false if it was parked as
    /// rejected (the turn cannot take steers right now).
    pub fn steer(&self, p: PendingInput) -> bool {
        self.record_pending(&p, "steer");
        let ok = self.inbox.steer(p);
        self.emit_pending();
        ok
    }

    /// Atomically steer only while a turn is running; returns `Err(p)` if idle
    /// so callers can start a turn without a check-then-act race.
    pub fn try_steer(&self, p: PendingInput) -> Result<bool, PendingInput> {
        let (cid, text, images) = (p.client_id.clone(), p.text.clone(), p.images.clone());
        let ok = self.inbox.try_steer(p)?;
        self.append_session(EntryBody::PendingAdd {
            client_id: cid,
            kind: "steer".into(),
            text,
            images,
        });
        self.emit_pending();
        Ok(ok)
    }

    pub fn queue(&self, p: PendingInput) {
        self.record_pending(&p, "queued");
        self.inbox.queue(p);
        self.emit_pending();
    }

    /// Atomically queue only while a turn is running; returns `Err(p)` if idle.
    pub fn try_queue(&self, p: PendingInput) -> Result<(), PendingInput> {
        let (cid, text, images) = (p.client_id.clone(), p.text.clone(), p.images.clone());
        self.inbox.try_queue(p)?;
        self.append_session(EntryBody::PendingAdd {
            client_id: cid,
            kind: "queued".into(),
            text,
            images,
        });
        self.emit_pending();
        Ok(())
    }

    pub fn emit_pending(&self) {
        let s = self.inbox.snapshot();
        let _ = self.events.send(AgentEvent::PendingUpdate {
            steers: s.steers,
            rejected: s.rejected,
            queued: s.queued,
        });
    }

    /// An entry of bp's own in the session file (not part of the context).
    pub fn append_custom(&self, kind: &str, data: serde_json::Value) {
        self.append_session(EntryBody::Custom {
            kind: kind.into(),
            data,
        });
    }

    pub fn recording_failed(&self) -> bool {
        self.session_failed.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Name the session: recorded (the newest title wins in the lists) and
    /// told to the UI. `source` is `auto` or `user`.
    pub fn set_title(&self, title: &str, source: &str) {
        self.append_session(EntryBody::Title {
            title: title.to_string(),
            source: source.into(),
        });
        let _ = self.events.send(AgentEvent::Title {
            title: title.to_string(),
        });
    }

    pub fn mark_pending(&self, client_id: &str, result: &str) {
        self.append_session(EntryBody::PendingDone {
            client_id: client_id.into(),
            result: result.into(),
        });
    }

    fn append_session(&self, body: EntryBody) -> Option<String> {
        let session = self.session.as_ref()?;
        match session.lock().unwrap().append(body) {
            Ok(entry) => Some(entry.id),
            Err(error) => {
                self.session_write_failed(&error);
                None
            }
        }
    }

    fn session_write_failed(&self, error: &dyn std::fmt::Display) {
        if !self
            .session_failed
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            let message = format!(
                "Session write failed; this turn was stopped to avoid losing more history: {error}"
            );
            self.emit(AgentEvent::Error { message });
        }
        self.cancel.lock().unwrap().cancel();
    }
}

pub struct Agent {
    pub model: Model,
    pub thinking: Option<ThinkingLevel>,
    pub cwd: PathBuf,
    pub system: String,
    pub tools: ToolRegistry,
    pub hooks: Vec<Arc<dyn Hooks>>,
    pub messages: Vec<Message>,
    pub env: Arc<RunEnv>,
    pub instant_interrupt: bool,
    pub retry: RetryPolicy,
    pub compaction: crate::compact::Policy,
    pub small_model: Option<Model>,
    /// Entry id of each message, parallel to `messages`.
    msg_ids: Vec<Option<String>>,
    /// Context size reported by the last response, and how many messages
    /// the history had then.
    last_ctx: Option<(u64, usize)>,
    pub snapshots: Option<crate::snapshot::Snapshots>,
    title_prompt: Option<String>,
    title_task: Option<tokio::task::JoinHandle<()>>,
    /// Tree before the current turn's first change.
    turn_before: Option<String>,
    turn_mark: (usize, Option<String>),
    undo: Vec<UndoRecord>,
    redo: Vec<UndoRecord>,
    client: reqwest::Client,
    handle: Handle,
    state_tx: watch::Sender<SessionState>,
    pub session_id: String,
    turn_seq: u64,
    steps_total: u64,
    /// The prompt-cache key when it is not this session's id (a fork
    /// shares its parent's).
    pub cache_key: Option<String>,
    /// The tool list sent with each request when it is not the registry's
    /// own (a fork sends its parent's, unchanged, for the shared prefix;
    /// calls to tools it lacks are refused).
    pub request_tools: Option<Vec<bp_llm::ToolSpec>>,
    /// The prefix fingerprint last noted in the session.
    pub noted_prefix: Option<u64>,
}

fn emit_to(hooks: &[Arc<dyn Hooks>], tx: &broadcast::Sender<AgentEvent>, ev: AgentEvent) {
    for h in hooks {
        h.on_event(&ev);
    }
    let _ = tx.send(ev);
}

/// Re-samples at once after a degenerate reasoning loop this many times;
/// past that, each re-sample waits a backoff first.
const MAX_LOOP_TRIES: u32 = 2;

impl Agent {
    pub fn new(s: AgentSetup) -> Self {
        let (events, _) = broadcast::channel(4096);
        let (state_tx, state_rx) = watch::channel(SessionState::Idle);
        let session_id = s
            .session
            .as_ref()
            .map(|f| f.lock().unwrap().header.id.clone())
            .unwrap_or_else(crate::session::new_session_id);
        let handle = Handle {
            inbox: Arc::new(Inbox::default()),
            sent: Arc::default(),
            events,
            cancel: Arc::new(Mutex::new(CancellationToken::new())),
            parent_cancel: Arc::new(Mutex::new(None)),
            state: state_rx,
            session_failed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            session: s.session,
            hooks: Arc::new(s.hooks.clone()),
        };
        let mut msg_ids = s.message_ids;
        msg_ids.resize(s.messages.len(), None);
        let mut agent = Agent {
            model: s.model,
            thinking: s.thinking,
            cwd: s.cwd,
            system: s.system,
            tools: s.tools,
            hooks: s.hooks,
            messages: s.messages,
            env: s.env,
            instant_interrupt: s.instant_interrupt,
            retry: s.retry,
            compaction: s.compaction,
            small_model: s.small_model,
            msg_ids,
            last_ctx: None,
            snapshots: s.snapshots,
            title_prompt: s.title_prompt,
            title_task: None,
            turn_before: None,
            turn_mark: (0, None),
            undo: Vec::new(),
            redo: Vec::new(),
            client: s.client,
            handle,
            state_tx,
            session_id,
            turn_seq: 0,
            steps_total: 0,
            cache_key: None,
            request_tools: None,
            noted_prefix: None,
        };
        agent.publish_context();
        agent
    }

    /// Switch the model, and note it in the session: a resume goes on with
    /// it even before it has answered anything. The system prompt starts
    /// with the new model's own prompt in place of the old one's (one model's
    /// prompt can make another refuse); a new model has no cached prefix to
    /// keep anyway. A `--system-file` prompt is left as it is.
    pub fn set_model(&mut self, model: Model) {
        self.persist(EntryBody::ModelChange {
            provider: model.provider.name.clone(),
            model: model.info.id.clone(),
        });
        let old = crate::prompt::model_prompt(&self.model.info.prompt, &self.model.info.id);
        let new = crate::prompt::model_prompt(&model.info.prompt, &model.info.id);
        if old != new {
            if let Some(rest) = self.system.strip_prefix(old.as_str()) {
                self.system = format!("{new}{rest}");
                self.persist(EntryBody::Custom { kind: "system".into(), data: serde_json::json!({"text": self.system}) });
            }
        }
        self.model = model.clone();
        let mut slot = self.handle.sent.lock().unwrap();
        if let Some(prev) = slot.as_ref() {
            let mut next = (**prev).clone();
            next.model = model;
            next.fingerprint = prefix_fingerprint(&self.system, &next.tools);
            next.system = self.system.clone();
            next.seq += 1;
            *slot = Some(Arc::new(next));
        }
    }

    /// Set the thinking level, and note it in the session (a resume keeps it).
    pub fn set_thinking(&mut self, level: ThinkingLevel) {
        self.persist(EntryBody::Custom {
            kind: "thinking".into(),
            data: serde_json::json!({"level": level.as_str()}),
        });
        self.thinking = Some(level);
        let mut slot = self.handle.sent.lock().unwrap();
        if let Some(prev) = slot.as_ref() {
            let mut next = (**prev).clone();
            next.thinking = Some(level);
            next.seq += 1;
            *slot = Some(Arc::new(next));
        }
    }

    async fn build_turn_request(&self, step: u32) -> TurnRequest {
        let mut req = TurnRequest {
            system: self.system.clone(),
            tools: self
                .request_tools
                .clone()
                .unwrap_or_else(|| self.tools.specs()),
            model: self.model.clone(),
            thinking: self.thinking,
            step,
            tail: Vec::new(),
        };
        for h in self.hooks.clone() {
            h.prepare_request(&mut req, &self.messages).await;
        }
        req
    }

    async fn refresh_sent(&mut self) {
        let req = self.build_turn_request(0).await;
        let mut ctx = self.messages.clone();
        for h in self.hooks.clone() {
            h.transform_context(&mut ctx).await;
        }
        self.publish_sent(&req, Arc::new(ctx));
    }

    /// A context to ask about (`/btw`, other sessions) before the first
    /// request: the history as loaded.
    pub fn publish_context(&mut self) {
        let req = TurnRequest {
            system: self.system.clone(),
            tools: self
                .request_tools
                .clone()
                .unwrap_or_else(|| self.tools.specs()),
            model: self.model.clone(),
            thinking: self.thinking,
            step: 0,
            tail: Vec::new(),
        };
        self.publish_sent(&req, Arc::new(self.messages.clone()));
    }

    pub fn handle(&self) -> Handle {
        self.handle.clone()
    }

    /// Counters survive context compaction. A client may take a difference
    /// across several turns (queued prompts, supervision and child delivery).
    pub fn counters(&self) -> (u64, u64) {
        (self.turn_seq, self.steps_total)
    }

    pub fn changes(&self) -> &[UndoRecord] {
        &self.undo
    }

    /// Restore a checked subset of the most recent file change, keeping
    /// conversation history. A subsequent undo skips the restored files.
    pub async fn restore_files(&mut self, files: Vec<String>) -> Result<Vec<String>, String> {
        let rec = self.undo.last().ok_or("nothing to restore")?;
        if files.is_empty() || files.iter().any(|f| !rec.files.contains(f)) {
            return Err("select files from the latest diff".into());
        }
        let (before, after) = (rec.before.clone(), rec.after.clone());
        let s = self.snapshots.clone().ok_or("snapshots are off")?;
        let files = tokio::task::spawn_blocking(move || {
            s.restore_checked(&before, &after, &files)?;
            Ok::<_, anyhow::Error>(files)
        }).await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())?;
        let rec = self.undo.last_mut().unwrap();
        rec.files.retain(|p| !files.contains(p));
        if rec.files.is_empty() { self.undo.pop(); }
        self.redo.clear();
        self.handle.append_custom("restore_files", serde_json::json!({"files": files}));
        Ok(files)
    }

    /// The HTTP client, for side calls on the session's models.
    pub fn client(&self) -> &reqwest::Client {
        &self.client
    }

    fn emit(&self, ev: AgentEvent) {
        emit_to(&self.hooks, &self.handle.events, ev);
    }

    fn set_state(&self, st: SessionState, message: Option<String>) {
        let _ = self.state_tx.send(st);
        self.emit(AgentEvent::State { state: st, message });
    }

    fn persist(&self, body: EntryBody) -> Option<String> {
        self.handle.append_session(body)
    }

    fn push_message(&mut self, m: Message) {
        let id = self.persist(EntryBody::Message { message: m.clone() });
        self.messages.push(m);
        self.msg_ids.push(id);
    }

    /// Estimated context the next request would use.
    pub fn context_estimate(&self) -> u64 {
        let (base, from) = self.last_ctx.unwrap_or((0, 0));
        let from = from.min(self.messages.len());
        base + self.messages[from..]
            .iter()
            .map(crate::compact::estimate_message)
            .sum::<u64>()
            + if self.last_ctx.is_none() {
                crate::compact::estimate(&self.system)
            } else {
                0
            }
    }

    fn overflowing(&self) -> bool {
        let info = &self.model.info;
        self.compaction.auto
            && self.context_estimate()
                >= crate::compact::trigger(info.context, info.max_output, &self.compaction)
    }

    /// Summarize all but a recent tail and continue from the summary.
    /// Returns (tokens before, tokens after).
    pub async fn compact(&mut self, reason: &str) -> Result<(u64, u64), String> {
        self.compact_from(reason, None).await
    }

    /// [`Self::compact`], keeping the tail from `keep` when given.
    async fn compact_from(
        &mut self,
        reason: &str,
        keep: Option<usize>,
    ) -> Result<(u64, u64), String> {
        use crate::compact;
        let info = self.model.info.clone();
        let usable = compact::usable(info.context, info.max_output, self.compaction.reserved);
        // Asked for: summarize nearly all of it; at the threshold, keep a
        // working tail.
        let budget = if reason == "manual" {
            compact::tail_budget(0)
        } else {
            compact::tail_budget(usable)
        };
        let first_real = usize::from(
            self.messages
                .first()
                .is_some_and(|m| compact::summary_of(m).is_some()),
        );
        let start = match keep {
            Some(k) if k > first_real && k < self.messages.len() => Some(k),
            Some(_) => None,
            None => compact::tail_start(&self.messages, budget),
        };
        let Some(start) = start else {
            return Err("nothing to compact yet".into());
        };
        let before = self.context_estimate();
        self.emit(AgentEvent::CompactionStart {
            reason: reason.to_string(),
        });
        let (prev, head_from) = match self.messages.first().and_then(compact::summary_of) {
            Some(s) => (Some(s), 1),
            None => (None, 0),
        };
        // Within a turn, the turn's token (Esc stops both); on its own
        // (`/compact`), a fresh one, as a turn starts with — the last turn's
        // may be cancelled already, by the Esc that ended it.
        let cancel = {
            let mut c = self.handle.cancel.lock().unwrap();
            if !self.handle.is_running() {
                *c = self.fresh_cancel();
            }
            c.clone()
        };
        struct SteerGuard(Option<Arc<Inbox>>);
        impl Drop for SteerGuard {
            fn drop(&mut self) {
                if let Some(ib) = self.0.take() {
                    ib.set_accepting_steers(true);
                }
            }
        }
        let _steer_guard = if reason == "manual" {
            self.handle.inbox.set_accepting_steers(false);
            Some(SteerGuard(Some(self.handle.inbox.clone())))
        } else {
            None
        };
        // First after the conversation itself (from the cache); when the
        // provider found it too long, or that gave nothing, the older
        // way: the history as text to a separate request.
        let in_place = if reason == "overflow" {
            Err("the context overflowed".to_string())
        } else {
            self.summary_in_place(prev.is_some(), &cancel).await
        };
        let (summary, used) = match in_place {
            Ok(done) => done,
            Err(e) => {
                tracing::warn!("in-place summary failed ({e}); summarizing the history as text");
                let model = self
                    .small_model
                    .clone()
                    .unwrap_or_else(|| self.model.clone());
                compact::summarize_text(
                    &self.env.budget,
                    &self.client,
                    &model,
                    prev.as_deref(),
                    &self.messages[head_from..start],
                    &self.session_id,
                    &cancel,
                )
                .await?
            }
        };
        if summary.is_empty() {
            return Err("summary came back empty".into());
        }
        let first_kept_id = self.msg_ids.get(start).cloned().flatten();
        let tail: Vec<Message> = self.messages.split_off(start);
        let kept_visible_items = tail.iter().filter(|message| match message.role {
            Role::User | Role::Tool => true,
            Role::Assistant => !message.text().trim().is_empty() || message.parts.iter().any(|part| matches!(part, Part::Thinking { text, .. } if !text.trim().is_empty())),
            Role::System => false,
        }).count();
        let tail_ids: Vec<Option<String>> = self.msg_ids.split_off(start);
        self.messages = std::iter::once(crate::session::compaction_message(&summary))
            .chain(tail)
            .collect();
        self.msg_ids = std::iter::once(None).chain(tail_ids).collect();
        self.undo.clear();
        self.redo.clear();
        self.last_ctx = None;
        let after = self.context_estimate();
        self.persist(EntryBody::Compaction {
            summary: summary.clone(),
            first_kept_id,
            tokens_before: before,
            tokens_after: after,
        });
        self.refresh_sent().await;
        self.emit(AgentEvent::CompactionEnd {
            tokens_before: before,
            tokens_after: after,
            kept_visible_items,
            usage: Some(used),
            summary: Some(summary),
        });
        Ok((before, after))
    }

    /// The summary asked of the session's own model after the conversation
    /// as the loop sends it (same system, tools, thinking, cache key), so
    /// it reads the history from the provider's cache.
    async fn summary_in_place(
        &self,
        has_prior: bool,
        cancel: &CancellationToken,
    ) -> Result<(String, Usage), String> {
        let turn_req = self.build_turn_request(0).await;
        let mut ctx = self.messages.clone();
        for h in self.hooks.clone() {
            h.transform_context(&mut ctx).await;
        }
        ctx.push(Message::user(crate::compact::in_place_prompt(has_prior)));
        let req = Request {
            system: &turn_req.system,
            messages: &ctx,
            tools: &turn_req.tools,
            thinking: turn_req.thinking,
            session_id: Some(self.cache_key.as_deref().unwrap_or(&self.session_id)),
            max_tokens: Some(crate::compact::IN_PLACE_MAX_TOKENS),
        };
        let mut on = |_d: bp_types::Delta| {};
        let r = self.env.budget.stream(&self.client, &self.model, &req, cancel, None, &mut on)
            .await
            .map_err(|e| e.to_string())?;
        let text = r.message.text().trim().to_string();
        if text.is_empty() {
            return Err("no text (a tool call instead?)".into());
        }
        Ok((text, r.usage))
    }

    /// Clear old tool output past the protected window.
    pub fn prune(&mut self) -> usize {
        let targets = crate::compact::prune_targets(&self.messages);
        for &i in &targets {
            let mut m = self.messages[i].clone();
            m.parts = vec![Part::Text {
                text: crate::compact::CLEARED.into(),
            }];
            if let Some(id) = self.msg_ids[i].clone() {
                self.persist(EntryBody::ContextEdit {
                    target_id: id,
                    replacement: Some(m.clone()),
                });
            }
            self.messages[i] = m;
        }
        if !targets.is_empty() {
            self.last_ctx = None;
        }
        targets.len()
    }

    async fn add_user(&mut self, p: PendingInput, how: &str) {
        let mut m = Message::user(p.text.clone());
        for (path, mime) in &p.images {
            m.parts.push(Part::Image {
                path: path.clone(),
                mime: mime.clone(),
            });
        }
        for h in self.hooks.clone() {
            h.on_user_message(&mut m).await;
        }
        self.emit(AgentEvent::UserMessage {
            client_id: Some(p.client_id.clone()),
            text: p.text.clone(),
            images: p.images.iter().map(|(path, _)| path.clone()).collect(),
        });
        if !p.images.is_empty() && !self.model.info.vision {
            let what = if p.text.contains("<image-text ") {
                "it reads only the text found in them (OCR)"
            } else {
                "it gets only their paths"
            };
            self.emit(AgentEvent::Notice { message: format!("⚠ {} cannot see images: {what}. Switch to a model that can (/model) to have it look at them.", self.model.label()) });
        }
        self.push_message(m);
        self.handle.mark_pending(&p.client_id, how);
        for cid in &p.merged_ids {
            self.handle.mark_pending(cid, how);
        }
    }

    fn fresh_cancel(&self) -> CancellationToken {
        match self.handle.parent_cancel.lock().unwrap().as_ref() {
            Some(parent) => parent.child_token(),
            None => CancellationToken::new(),
        }
    }

    /// Run `input` and then whatever was queued meanwhile, until idle.
    /// Stops early if a turn is aborted, leaving the queue for the caller.
    pub async fn run_until_idle(&mut self, input: PendingInput) -> TurnOutcome {
        struct RunningGuard(Option<Arc<Inbox>>);
        impl RunningGuard {
            fn new(inbox: Arc<Inbox>) -> Self {
                inbox.set_running(true);
                RunningGuard(Some(inbox))
            }
            fn disarm(&mut self) {
                self.0 = None;
            }
        }
        impl Drop for RunningGuard {
            fn drop(&mut self) {
                if let Some(ib) = self.0.take() {
                    ib.set_running(false);
                }
            }
        }
        let mut guard = RunningGuard::new(self.handle.inbox.clone());
        let mut out = self.run_turn_inner(input, false).await;
        let mut incomplete = None;
        while out.reason != TurnEndReason::Aborted {
            if out.reason != TurnEndReason::Stop { incomplete.get_or_insert(out.reason); }
            let Some(next) = self.handle.inbox.next_turn_input_or_idle() else {
                guard.disarm();
                // A later queued reply cannot turn a failed submission
                // into a successful receipt for a scheduler or RPC host.
                if let Some(reason) = incomplete { out.reason = reason; }
                return out;
            };
            self.handle.emit_pending();
            out = self.run_turn_inner(next, false).await;
        }
        drop(guard);
        out
    }

    pub async fn run_turn(&mut self, input: PendingInput) -> TurnOutcome {
        struct RunningGuard(Arc<Inbox>);
        impl Drop for RunningGuard {
            fn drop(&mut self) {
                self.0.set_running(false);
            }
        }
        self.handle.inbox.set_running(true);
        let _guard = RunningGuard(self.handle.inbox.clone());
        self.run_turn_inner(input, true).await
    }

    async fn run_turn_inner(&mut self, input: PendingInput, clear_running: bool) -> TurnOutcome {
        use std::sync::atomic::Ordering;
        if self.handle.session_failed.load(Ordering::SeqCst) {
            let message =
                "Session recording is unavailable; restart bp after fixing the state directory."
                    .to_string();
            self.emit(AgentEvent::Error {
                message: message.clone(),
            });
            self.set_state(SessionState::Failed, Some(message));
            return TurnOutcome {
                reason: TurnEndReason::Error,
                usage: Default::default(),
                steps: 0,
            };
        }
        self.turn_seq += 1;
        let prefix: String = self.session_id.chars().take(8).collect();
        let turn_id = format!("{prefix}-{}", self.turn_seq);
        let started = Instant::now();
        let cancel = {
            let mut c = self.handle.cancel.lock().unwrap();
            *c = self.fresh_cancel();
            c.clone()
        };
        self.handle.inbox.set_running(true);
        self.handle.inbox.set_accepting_steers(true);
        self.emit(AgentEvent::TurnStart {
            turn_id: turn_id.clone(),
        });
        self.set_state(SessionState::Running, None);
        self.turn_before = None;
        self.turn_mark = (
            self.messages.len(),
            self.handle
                .session
                .as_ref()
                .and_then(|s| s.lock().unwrap().leaf.clone()),
        );
        if let Some(prompt) = self.title_prompt.take() {
            self.spawn_title(prompt, input.text.clone());
        }
        let turn_from = self.messages.len();
        self.add_user(input, "sent").await;
        // The pictures of earlier turns, once past the budget, go with them
        // into a summary now — the one rebuild of the prefix they are worth —
        // and this turn, with anything it is about to show the model, is kept.
        if self.compaction.auto
            && self.model.info.vision
            && crate::compact::images_over_budget(&self.messages[..turn_from])
        {
            if let Err(e) = self.compact_from("images", Some(turn_from)).await {
                tracing::warn!("compaction skipped: {e}");
            }
        }

        struct SentAt {
            system: String,
            tools: Vec<bp_llm::ToolSpec>,
            ctx: Arc<Vec<Message>>,
            history: usize,
            len: usize,
        }
        let mut usage = Usage::default();
        let mut step = 0u32;
        let mut sent_at: Option<SentAt> = None;
        let reason;
        let mut error_message = None;
        let mut overflow_retried = false;
        loop {
            // ① Every sampling request first takes in steered input.
            for s in self.handle.inbox.drain_steers() {
                self.add_user(s, "injected").await;
            }
            self.handle.emit_pending();
            if cancel.is_cancelled() {
                reason = TurnEndReason::Aborted;
                break;
            }
            if self.overflowing() {
                if let Err(e) = self.compact("threshold").await {
                    tracing::warn!("compaction skipped: {e}");
                }
            }
            // A different model reads nothing from the cache this time
            // anyway: the moment old tool output costs nothing to clear.
            if !self.compaction.prune
                && self
                    .handle
                    .sent
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|s| s.model.label() != self.model.label())
                && self.prune() > 0
            {
                tracing::info!("pruned old tool output on a model switch");
            }
            step += 1;
            let mut req = TurnRequest {
                system: self.system.clone(),
                tools: self
                    .request_tools
                    .clone()
                    .unwrap_or_else(|| self.tools.specs()),
                model: self.model.clone(),
                thinking: self.thinking,
                step,
                tail: Vec::new(),
            };
            for h in self.hooks.clone() {
                h.prepare_request(&mut req, &self.messages).await;
            }
            if cancel.is_cancelled() {
                reason = TurnEndReason::Aborted;
                break;
            }
            let mut ctx = self.messages.clone();
            for h in self.hooks.clone() {
                h.transform_context(&mut ctx).await;
            }
            let history = ctx.len();
            ctx.extend(req.tail.iter().cloned());
            let ctx = Arc::new(ctx);
            self.publish_sent(&req, ctx.clone());
            sent_at = Some(SentAt {
                system: req.system.clone(),
                tools: req.tools.clone(),
                ctx: ctx.clone(),
                history,
                len: self.messages.len(),
            });

            match self.sample(&req, &ctx, &cancel).await {
                Err(LlmError::Preempted {
                    text_preview,
                    output_chars,
                }) => {
                    // ② A steer arrived mid-stream: drop the partial answer,
                    // sample again with the new input.
                    self.persist(EntryBody::DiscardedOutput {
                        text_preview,
                        output_chars,
                    });
                    self.emit(AgentEvent::Notice {
                        message: "model output interrupted by your message".into(),
                    });
                    continue;
                }
                Err(LlmError::Aborted) => {
                    reason = TurnEndReason::Aborted;
                    break;
                }
                Err(LlmError::ContextOverflow(msg)) if !overflow_retried => {
                    overflow_retried = true;
                    tracing::warn!("context overflow reported: {msg}");
                    match self.compact("overflow").await {
                        Ok(_) => continue,
                        Err(e) => {
                            let m = format!("context window exceeded and compaction failed: {e}");
                            self.emit(AgentEvent::Error { message: m.clone() });
                            error_message = Some(m);
                            reason = TurnEndReason::Error;
                            break;
                        }
                    }
                }
                Err(e) => {
                    let msg = e.to_string();
                    self.emit(AgentEvent::Error {
                        message: msg.clone(),
                    });
                    error_message = Some(msg);
                    reason = TurnEndReason::Error;
                    break;
                }
                Ok(resp) => {
                    usage.add(&resp.usage);
                    overflow_retried = false;
                    let mut msg = resp.message;
                    self.repair_calls(&mut msg, resp.bad_calls);
                    self.emit(AgentEvent::MessageEnd {
                        message: msg.clone(),
                    });
                    self.push_message(msg.clone());
                    if resp.usage.context_tokens() > 0 {
                        self.last_ctx = Some((resp.usage.context_tokens(), self.messages.len()));
                    }
                    let has_calls = msg.tool_calls().next().is_some();
                    let terminate = if resp.stop == StopReason::Length && has_calls {
                        self.fail_calls(&msg, "The response was cut off (max output tokens) before this tool call completed; it was not run. Retry with a smaller step.");
                        false
                    } else if has_calls {
                        // ③ Dispatched tools always finish, steer or not;
                        // one that only waits returns early.
                        self.run_tools(&msg, &cancel).await
                    } else {
                        false
                    };
                    if cancel.is_cancelled() {
                        reason = TurnEndReason::Aborted;
                        break;
                    }
                    let more = has_calls && !terminate;
                    let decision = {
                        let st = LoopState {
                            messages: &mut self.messages,
                            step,
                            model: &self.model,
                        };
                        let mut d = TurnDecision::Default;
                        for h in self.hooks.clone() {
                            if h.finish_step(&st).await == TurnDecision::End {
                                d = TurnDecision::End;
                            }
                        }
                        d
                    };
                    if cancel.is_cancelled() {
                        reason = TurnEndReason::Aborted;
                        break;
                    }
                    if decision == TurnDecision::End {
                        reason = TurnEndReason::MaxSteps;
                        break;
                    }
                    // ④ The model wants to stop, but steers are waiting.
                    if !more && !self.handle.inbox.has_steers() {
                        reason = TurnEndReason::Stop;
                        break;
                    }
                    let mut st = LoopState {
                        messages: &mut self.messages,
                        step,
                        model: &self.model,
                    };
                    for h in self.hooks.clone() {
                        h.prepare_next_step(&mut st).await;
                    }
                }
            }
        }
        let pruned = if self.compaction.prune && reason != TurnEndReason::Aborted {
            self.prune()
        } else {
            0
        };
        // What came after the last request (its answer, tool results),
        // after that request's history: the prefix it was cached under.
        if let Some(s) = sent_at.filter(|s| s.len <= self.messages.len()) {
            let all = if pruned > 0 {
                let mut rebuilt = self.messages.clone();
                for h in self.hooks.clone() {
                    h.transform_context(&mut rebuilt).await;
                }
                rebuilt
            } else {
                let mut all = s.ctx[..s.history].to_vec();
                all.extend(self.messages[s.len..].iter().cloned());
                all
            };
            let req = TurnRequest {
                system: s.system,
                tools: s.tools,
                model: self.model.clone(),
                thinking: self.thinking,
                step,
                tail: Vec::new(),
            };
            self.publish_sent(&req, Arc::new(all));
        }
        self.record_snapshot().await;
        let duration_ms = started.elapsed().as_millis() as u64;
        self.steps_total += u64::from(step);
        self.persist(EntryBody::TurnEnd {
            reason,
            steps: step,
            usage,
            duration_ms,
            model: self.model.label(),
        });
        self.emit(AgentEvent::TurnEnd {
            turn_id,
            reason,
            usage,
            steps: step,
            duration_ms,
        });
        if clear_running {
            self.handle.inbox.set_running(false);
        }
        match reason {
            TurnEndReason::Error => self.set_state(SessionState::Failed, error_message),
            _ => self.set_state(SessionState::Idle, None),
        }
        TurnOutcome {
            reason,
            usage,
            steps: step,
        }
    }

    fn publish_sent(&mut self, req: &TurnRequest, context: Arc<Vec<Message>>) {
        let fingerprint = prefix_fingerprint(&req.system, &req.tools);
        // Noted when it changes, for a later resume's cache-miss reasons.
        if self.noted_prefix != Some(fingerprint) && req.step > 0 {
            self.persist(EntryBody::Custom {
                kind: "prefix".into(),
                data: serde_json::json!({"fp": fingerprint}),
            });
            self.noted_prefix = Some(fingerprint);
        }
        let mut slot = self.handle.sent.lock().unwrap();
        let seq = slot.as_ref().map_or(0, |s| s.seq) + 1;
        *slot = Some(Arc::new(Sent {
            model: req.model.clone(),
            system: req.system.clone(),
            tools: req.tools.clone(),
            thinking: req.thinking,
            context,
            budget: self.env.budget.clone(),
            client: self.client.clone(),
            session_id: self
                .cache_key
                .clone()
                .unwrap_or_else(|| self.session_id.clone()),
            seq,
            at: std::time::SystemTime::now(),
            fingerprint,
        }));
    }

    /// One sampling request with retries; a steer cuts a backoff short.
    async fn sample(
        &self,
        req: &TurnRequest,
        ctx: &[Message],
        cancel: &CancellationToken,
    ) -> Result<bp_llm::Response, LlmError> {
        let mut attempt = 0;
        let mut loop_tries = 0u32;
        loop {
            let preempt = CancellationToken::new();
            // A degenerate reasoning loop aborts the stream through `loop_tok`,
            // merged into the token stream watches (`guard`).
            let loop_tok = CancellationToken::new();
            let guard = cancel.child_token();
            let merge = {
                let (guard, lt) = (guard.clone(), loop_tok.clone());
                tokio::spawn(async move {
                    lt.cancelled().await;
                    guard.cancel();
                })
            };
            let watcher = self
                .instant_interrupt
                .then(|| watch_steers(self.handle.inbox.clone(), preempt.clone()));
            let events = self.handle.events.clone();
            let hooks = self.hooks.clone();
            let mut think_guard = crate::loop_guard::Degeneration::new();
            let mut text_guard = crate::loop_guard::Degeneration::new();
            let lt = loop_tok.clone();
            let mut on = move |d: bp_types::Delta| {
                match &d {
                    bp_types::Delta::Thinking { text } if think_guard.push(text).is_some() => {
                        lt.cancel()
                    }
                    bp_types::Delta::Text { text } if text_guard.push(text).is_some() => {
                        lt.cancel()
                    }
                    _ => {}
                }
                emit_to(&hooks, &events, AgentEvent::MessageUpdate { delta: d });
            };
            self.emit(AgentEvent::MessageStart {
                role: Role::Assistant,
            });
            let r = self.env.budget.stream(
                &self.client,
                &req.model,
                &Request {
                    system: &req.system,
                    messages: ctx,
                    tools: &req.tools,
                    thinking: req.thinking,
                    session_id: Some(self.cache_key.as_deref().unwrap_or(&self.session_id)),
                    max_tokens: None,
                },
                &guard,
                Some(&preempt),
                &mut on,
            )
            .await;
            merge.abort();
            if let Some(w) = watcher {
                w.abort();
            }
            // The loop guard, not the user, cut the stream: re-sample (sampling
            // is stochastic, so a fresh draw usually escapes) — at once the
            // first times, then after a growing wait, until a draw escapes or
            // the user stops the turn. The session is not given up on.
            if matches!(r, Err(LlmError::Aborted))
                && loop_tok.is_cancelled()
                && !cancel.is_cancelled()
            {
                loop_tries += 1;
                if loop_tries <= MAX_LOOP_TRIES {
                    self.emit(AgentEvent::Notice {
                        message: format!(
                            "检测到思考循环，已中断并重采样（{loop_tries}/{MAX_LOOP_TRIES}）。"
                        ),
                    });
                    continue;
                }
                let waits = loop_tries - MAX_LOOP_TRIES;
                let delay = self.retry.delay(waits - 1, None);
                self.emit(AgentEvent::Notice {
                    message: format!(
                        "连续 {loop_tries} 次陷入思考循环，{:.0} 秒后重试（Esc 停止）。",
                        delay.as_secs_f64()
                    ),
                });
                self.emit(AgentEvent::RetryStart {
                    attempt: waits,
                    delay_ms: delay.as_millis() as u64,
                    error: "思考循环".into(),
                });
                self.set_state(
                    SessionState::Running,
                    Some(format!(
                        "思考循环，{:.0} 秒后重试（第 {waits} 次等待）",
                        delay.as_secs_f64()
                    )),
                );
                self.backoff(delay, cancel).await?;
                continue;
            }
            match r {
                Err(e) if e.retryable() && attempt + 1 < self.retry.max_attempts => {
                    let delay = self.retry.delay(attempt, e.retry_after());
                    attempt += 1;
                    self.emit(AgentEvent::RetryStart {
                        attempt,
                        delay_ms: delay.as_millis() as u64,
                        error: e.to_string(),
                    });
                    self.set_state(
                        SessionState::Running,
                        Some(format!(
                            "retrying in {}s ({attempt}/{})",
                            delay.as_secs(),
                            self.retry.max_attempts - 1
                        )),
                    );
                    self.backoff(delay, cancel).await?;
                }
                other => return other,
            }
        }
    }

    /// Waits out a retry's delay; a steer cuts it short, a cancel aborts.
    async fn backoff(&self, delay: Duration, cancel: &CancellationToken) -> Result<(), LlmError> {
        let mut steer_rx = self.handle.inbox.subscribe_steers();
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            _ = cancel.cancelled() => return Err(LlmError::Aborted),
            _ = steer_rx.changed() => {}
        }
        // The wait is over, so its line goes with it: the attempt that follows
        // is ordinary running, not still waiting. Without this the "retrying in
        // Ns" message sat in the status bar while the next answer streamed.
        self.set_state(SessionState::Running, None);
        self.emit(AgentEvent::RetryEnd);
        Ok(())
    }

    /// Calls whose name or JSON did not survive: ask the hooks to repair,
    /// else route them to `invalid` so the model hears why.
    fn repair_calls(&self, msg: &mut Message, mut bad: Vec<bp_types::RawToolCall>) {
        // Calls that parsed but name a tool that does not exist go the same
        // way (a model writing `Read` for `read`).
        let mut keep = Vec::with_capacity(msg.parts.len());
        for p in std::mem::take(&mut msg.parts) {
            match p {
                Part::ToolCall { id, name, args } if !self.tools.contains(&name) => {
                    bad.push(bp_types::RawToolCall {
                        id,
                        name,
                        arguments: args.to_string(),
                    });
                }
                other => keep.push(other),
            }
        }
        msg.parts = keep;
        for b in bad {
            let fixed = self
                .hooks
                .iter()
                .find_map(|h| h.repair_tool_call(&b, &self.tools));
            let (name, args) = fixed.unwrap_or_else(|| {
                (
                    "invalid".to_string(),
                    serde_json::json!({"tool": b.name, "error": format!("could not parse arguments as a JSON object: {}", truncate(&b.arguments, 200))}),
                )
            });
            msg.parts.push(Part::ToolCall {
                id: b.id,
                name,
                args,
            });
        }
    }

    fn fail_calls(&mut self, msg: &Message, why: &str) {
        let calls: Vec<_> = msg
            .tool_calls()
            .map(|(id, name, _)| (id.to_string(), name.to_string()))
            .collect();
        for (id, name) in calls {
            self.push_message(Message::tool_result(&id, &name, why.to_string(), true));
        }
    }

    /// Do not let a late title hold a closed session lock or charge the next run.
    pub async fn settle_title(&mut self) {
        if let Some(mut task) = self.title_task.take() {
            if tokio::time::timeout(Duration::from_millis(250), &mut task).await.is_err() {
                task.abort();
                let _ = task.await;
            }
        }
    }

    /// Title the session from its first message, in the background.
    fn spawn_title(&mut self, system: String, first: String) {
        if self.handle.session.is_none() {
            return;
        }
        let handle = self.handle.clone();
        let model = self
            .small_model
            .clone()
            .unwrap_or_else(|| self.model.clone());
        let client = self.client.clone();
        let budget = self.env.budget.clone();
        let events = self.handle.events.clone();
        let sid = self.session_id.clone();
        self.title_task = Some(tokio::spawn(async move {
            let msgs = [Message::user(first.chars().take(4000).collect::<String>())];
            let cancel = CancellationToken::new();
            let mut on = |_d: bp_types::Delta| {};
            let req = Request {
                system: &system,
                messages: &msgs,
                tools: &[],
                thinking: Some(ThinkingLevel::Off),
                session_id: Some(&sid),
                max_tokens: Some(100),
            };
            let Ok(r) = budget.stream(&client, &model, &req, &cancel, None, &mut on).await else {
                return;
            };
            let title: String = r
                .message
                .text()
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("")
                .trim_matches('"')
                .chars()
                .take(80)
                .collect();
            if title.is_empty() {
                return;
            }
            handle.append_session(EntryBody::Title {
                title: title.clone(),
                source: "auto".into(),
            });
            let _ = events.send(AgentEvent::Title { title });
        }));
    }

    /// Before the first tool that may change files, record the tree.
    async fn snapshot_before(&mut self) {
        if self.turn_before.is_some() {
            return;
        }
        if let Some(s) = self.snapshots.clone() {
            match tokio::task::spawn_blocking(move || s.track()).await {
                Ok(Ok(tree)) => self.turn_before = Some(tree),
                Ok(Err(e)) => tracing::warn!("snapshot: {e}"),
                Err(e) => tracing::warn!("snapshot: {e}"),
            }
        }
    }

    async fn record_snapshot(&mut self) {
        let (Some(before), Some(s)) = (self.turn_before.take(), self.snapshots.clone()) else {
            return;
        };
        let b = before.clone();
        let r = tokio::task::spawn_blocking(move || -> anyhow::Result<(String, Vec<String>)> {
            let after = s.track()?;
            let files = s.changed(&b, &after)?;
            Ok((after, files))
        })
        .await;
        let Ok(Ok((after, files))) = r else { return };
        if files.is_empty() {
            return;
        }
        self.persist(EntryBody::Snapshot {
            before_tree: before.clone(),
            after_tree: after.clone(),
            files: files.clone(),
        });
        let (msg_len, leaf) = self.turn_mark.clone();
        self.undo.push(UndoRecord {
            before,
            after,
            files,
            msg_len,
            leaf,
            removed: Vec::new(),
            redo_leaf: None,
        });
        self.redo.clear();
    }

    /// Rebuild the undo stack of a resumed session.
    pub fn load_undo(&mut self, points: Vec<crate::session::UndoPoint>) {
        for p in points {
            let Some(msg_len) = self
                .msg_ids
                .iter()
                .position(|id| id.as_deref() == Some(p.first_entry.as_str()))
            else {
                continue;
            };
            self.undo.push(UndoRecord {
                before: p.before,
                after: p.after,
                files: p.files,
                msg_len,
                leaf: p.leaf_before,
                removed: Vec::new(),
                redo_leaf: None,
            });
        }
    }

    /// Undo the last turn that changed files: restore them and rewind the
    /// conversation to before it (a fork; `redo` brings it back).
    pub async fn undo(&mut self) -> Result<Vec<String>, String> {
        let Some((tree, expected, files)) = self.undo.last().map(|r| (r.before.clone(), r.after.clone(), r.files.clone())) else {
            return Err("nothing to undo".into());
        };
        let s = self.snapshots.clone().ok_or("snapshots are off")?;
        tokio::task::spawn_blocking(move || s.restore_checked(&tree, &expected, &files))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
        let mut rec = self.undo.pop().unwrap();
        let cut = rec.msg_len.min(self.messages.len());
        let msgs = self.messages.split_off(cut);
        let ids = self.msg_ids.split_off(cut);
        rec.removed = msgs.into_iter().zip(ids).collect();
        if let Some(sess) = &self.handle.session {
            // A marker on the restored branch, so a resume lands there too.
            let mut s = sess.lock().unwrap();
            rec.redo_leaf = s.leaf.clone();
            s.set_leaf(rec.leaf.clone());
            let result = s.append(EntryBody::Custom {
                kind: "undo".into(),
                data: serde_json::json!({"files": rec.files}),
            });
            drop(s);
            if let Err(error) = result {
                self.handle.session_write_failed(&error);
                return Err(format!(
                    "files were restored, but the session branch could not be recorded: {error}"
                ));
            }
        }
        self.last_ctx = None;
        self.refresh_sent().await;
        let files = rec.files.clone();
        self.redo.push(rec);
        Ok(files)
    }

    pub async fn redo(&mut self) -> Result<Vec<String>, String> {
        let Some((tree, expected, files)) = self.redo.last().map(|r| (r.after.clone(), r.before.clone(), r.files.clone())) else {
            return Err("nothing to redo".into());
        };
        let s = self.snapshots.clone().ok_or("snapshots are off")?;
        tokio::task::spawn_blocking(move || s.restore_checked(&tree, &expected, &files))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
        let mut rec = self.redo.pop().unwrap();
        let removed = std::mem::take(&mut rec.removed);
        let last_id = rec.redo_leaf.take().or_else(|| removed.iter().rev().find_map(|(_, id)| id.clone()));
        for (m, id) in removed {
            self.messages.push(m);
            self.msg_ids.push(id);
        }
        if let (Some(sess), Some(id)) = (&self.handle.session, last_id) {
            let mut s = sess.lock().unwrap();
            s.set_leaf(Some(id));
            let result = s.append(EntryBody::Custom {
                kind: "redo".into(),
                data: serde_json::json!({"files": rec.files}),
            });
            drop(s);
            if let Err(error) = result {
                self.handle.session_write_failed(&error);
                return Err(format!(
                    "files were restored, but the session branch could not be recorded: {error}"
                ));
            }
        }
        self.last_ctx = None;
        self.refresh_sent().await;
        let files = rec.files.clone();
        self.undo.push(rec);
        Ok(files)
    }

    /// Returns whether any tool asked to terminate the turn.
    async fn run_tools(&mut self, msg: &Message, cancel: &CancellationToken) -> bool {
        struct Prepared {
            id: String,
            name: String,
            args: Value,
            part_index: usize,
            ready: Result<Arc<dyn crate::tool::Tool>, String>,
        }
        let mut prepared = Vec::new();
        for (i, p) in msg.parts.iter().enumerate() {
            let Part::ToolCall { id, name, args } = p else {
                continue;
            };
            let mut ready = match self.tools.get(name) {
                None => Err(format!(
                    "Unknown tool `{name}`. Available tools: {}",
                    self.tools.names().join(", ")
                )),
                Some(t) => match validate_args(&t.parameters(), args) {
                    Ok(()) => Ok(t),
                    Err(detail) => Err(format!(
                        "The {name} tool was called with invalid arguments: {detail}.\nPlease rewrite the input so it satisfies the expected schema."
                    )),
                },
            };
            if ready.is_ok() {
                let view = ToolCallView {
                    id,
                    name,
                    args,
                    message: msg,
                    part_index: i,
                };
                for h in self.hooks.clone() {
                    if let ToolGate::Block(why) = h.before_tool(&view).await {
                        ready = Err(why);
                        break;
                    }
                }
            }
            prepared.push(Prepared {
                id: id.clone(),
                name: name.clone(),
                args: args.clone(),
                part_index: i,
                ready,
            });
        }

        if prepared
            .iter()
            .any(|p| matches!(&p.ready, Ok(t) if !t.parallel_safe()))
        {
            self.snapshot_before().await;
        }
        let mut results: Vec<Option<(ToolOutput, u64)>> =
            (0..prepared.len()).map(|_| None).collect();
        // A steer ends tools that only wait; the rest still finish (③).
        let steered = CancellationToken::new();
        let watcher = watch_steers(self.handle.inbox.clone(), steered.clone());
        let mut i = 0;
        while i < prepared.len() {
            // Consecutive read-only calls run together; anything else alone.
            let parallel = matches!(&prepared[i].ready, Ok(t) if t.parallel_safe());
            let mut j = i + 1;
            if parallel {
                while j < prepared.len() && matches!(&prepared[j].ready, Ok(t) if t.parallel_safe())
                {
                    j += 1;
                }
            }
            let mut futs = Vec::new();
            for (k, p) in prepared.iter().enumerate().take(j).skip(i) {
                self.emit(AgentEvent::ToolExecutionStart {
                    id: p.id.clone(),
                    name: p.name.clone(),
                    args: p.args.clone(),
                });
                let ctx = ToolCtx {
                    cwd: self.cwd.clone(),
                    session_id: self.session_id.clone(),
                    call_id: p.id.clone(),
                    cancel: cancel.clone(),
                    steered: steered.clone(),
                    env: self.env.clone(),
                };
                let ready = p.ready.clone();
                let args = p.args.clone();
                futs.push(async move {
                    let t0 = Instant::now();
                    let out = match ready {
                        Err(e) => ToolOutput::err(e),
                        Ok(_) if ctx.cancel.is_cancelled() => ToolOutput::err("Operation aborted"),
                        // A tool that panics fails its call, not the turn.
                        Ok(t) => {
                            use futures::FutureExt;
                            std::panic::AssertUnwindSafe(t.execute(args, &ctx))
                                .catch_unwind()
                                .await
                                .unwrap_or_else(|p| {
                                    let why = p
                                        .downcast_ref::<&str>()
                                        .map(|s| s.to_string())
                                        .or_else(|| p.downcast_ref::<String>().cloned())
                                        .unwrap_or_default();
                                    ToolOutput::err(format!("The tool failed internally: {why}"))
                                })
                        }
                    };
                    (k, out, t0.elapsed().as_millis() as u64)
                });
            }
            for (k, out, ms) in futures::future::join_all(futs).await {
                results[k] = Some((out, ms));
            }
            i = j;
        }
        watcher.abort();

        let mut terminate = false;
        for (p, r) in prepared.iter().zip(results) {
            let (mut out, ms) = r.expect("every call ran");
            let view = ToolCallView {
                id: &p.id,
                name: &p.name,
                args: &p.args,
                message: msg,
                part_index: p.part_index,
            };
            for h in self.hooks.clone() {
                h.after_tool(&view, &mut out).await;
            }
            terminate |= out.terminate;
            self.emit(AgentEvent::ToolExecutionEnd {
                id: p.id.clone(),
                name: p.name.clone(),
                output: out.text.clone(),
                is_error: out.is_error,
                duration_ms: ms,
                metadata: out.metadata.clone(),
            });
            let mut m = Message::tool_result(&p.id, &p.name, out.text, out.is_error);
            for (path, mime) in out.images {
                m.parts.push(Part::Image { path, mime });
            }
            self.push_message(m);
        }
        terminate
    }
}

/// Cancels `token` once a steer is waiting in `inbox`.
fn watch_steers(inbox: Arc<Inbox>, token: CancellationToken) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut rx = inbox.subscribe_steers();
        loop {
            if inbox.has_steers() {
                token.cancel();
                return;
            }
            if rx.changed().await.is_err() {
                return;
            }
        }
    })
}

pub fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        s.chars().take(n).collect::<String>() + "…"
    }
}

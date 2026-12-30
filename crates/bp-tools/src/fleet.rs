//! Subagents in flight, after pi-subagents (tintinweb's and williamcr01's):
//! `task` starts one in the background and returns at once; the parent
//! keeps working and is told when it finishes. A batch started together is
//! reported in one message (or what is done after 30 s, the rest later);
//! the message carries a preview, the full answer is one `task_result`
//! away, and a result already pulled is not announced. Eight run at a time,
//! the rest queue. Children cannot start children, so the queue cannot
//! deadlock.

use crate::agents::{ChildOutcome, Isolation, Progress, Subagents};
use bp_core::{Handle, PendingInput};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Notify, Semaphore};
use tokio_util::sync::CancellationToken;

/// Children running at once; more wait.
pub const MAX_RUNNING: usize = 8;
/// How long a finished agent waits for the rest of its batch.
const BATCH_WAIT: Duration = Duration::from_secs(30);
/// Launches this close together form one batch (one assistant message).
const BATCH_GAP: Duration = Duration::from_secs(3);
/// Characters of each answer in a notification.
const PREVIEW: usize = 600;

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Queued,
    Running,
    Done,
    /// Finished, but cut short (its step limit): the answer may be partial.
    Incomplete,
    Failed,
    Stopped,
}

impl Status {
    pub fn finished(self) -> bool {
        !matches!(self, Status::Queued | Status::Running)
    }
}

/// The checkout and its review surface. Overlap is deliberately conservative:
/// two writers touching a file merit review even when git could merge it.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Worktree {
    pub path: PathBuf,
    pub cwd: PathBuf,
    pub branch: String,
    pub base_head: String,
    #[serde(default)]
    pub removed: bool,
    #[serde(default)]
    pub commits: usize,
    #[serde(default)]
    pub dirty_files: usize,
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(default)]
    pub overlaps: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

impl Worktree {
    pub fn report(&self) -> String {
        if self.removed {
            return format!("\nIsolated worktree {} was clean and removed.", self.branch);
        }
        let mut text = format!("\nIsolated worktree {} at {} (base {}, {} commits, {} uncommitted files). No automatic merge.",
            self.branch, self.path.display(), self.base_head, self.commits, self.dirty_files);
        for (label, paths) in [("Review overlaps with parent or siblings", &self.overlaps), ("Changed", &self.files)] {
            if !paths.is_empty() {
                text.push_str(&format!("\n{label}: {}", paths.iter().take(30).cloned().collect::<Vec<_>>().join(", ")));
                if paths.len() > 30 { text.push_str(&format!(" (+{} more)", paths.len() - 30)); }
            }
        }
        if let Some(w) = &self.warning { text.push_str(&format!("\n{w}")); }
        text
    }
}

/// One subagent as a UI or the model sees it.
#[derive(Debug, Clone, Serialize)]
pub struct RunView {
    pub id: String,
    pub kind: String,
    pub description: String,
    pub status: Status,
    /// What it is doing now ("grep token in src/").
    pub activity: String,
    pub tokens: u64,
    pub elapsed: Duration,
    pub background: bool,
    /// Its session, for resuming.
    pub session: Option<String>,
    pub worktree: Option<Worktree>,
}

struct Run {
    id: String,
    kind: String,
    description: String,
    background: bool,
    batch: u64,
    status: Status,
    queued: Instant,
    began: Option<Instant>,
    ended: Option<Instant>,
    activity: String,
    tokens: u64,
    text: String,
    error: Option<String>,
    session: Option<String>,
    worktree: Option<Worktree>,
    handle: Option<Handle>,
    cancel: CancellationToken,
    delivered: bool,
    pulled: bool,
    /// Hidden from the live panel (finished, and the user moved on).
    dismissed: bool,
}

impl Run {
    fn view(&self) -> RunView {
        let end = self.ended.unwrap_or_else(Instant::now);
        RunView {
            id: self.id.clone(),
            kind: self.kind.clone(),
            description: self.description.clone(),
            status: self.status,
            activity: self.activity.clone(),
            tokens: self.tokens,
            elapsed: end.duration_since(self.began.unwrap_or(self.queued)),
            background: self.background,
            session: self.session.clone(),
            worktree: self.worktree.clone(),
        }
    }
}

/// Where finished background work goes: into the running turn, or as a
/// new turn when the parent is idle.
#[derive(Clone)]
pub struct Delivery {
    pub handle: Handle,
    pub idle: mpsc::UnboundedSender<PendingInput>,
}

#[derive(Default)]
pub struct Fleet {
    runs: Mutex<Vec<Run>>,
    gate: OnceLock<Arc<Semaphore>>,
    changed: Notify,
    delivery: Mutex<Option<Delivery>>,
    batch: Mutex<Option<(u64, Instant)>>,
    next: AtomicU64,
}

/// What a launch gives back.
pub enum Launched {
    /// Running in the background under this id.
    Background(String),
    /// Ran in the foreground: its id and outcome.
    Finished(String, Result<ChildOutcome, String>),
    /// Started in the foreground, moved to the background when a message
    /// arrived for the parent; it reports when done.
    Detached(String),
}

impl Fleet {
    pub fn new() -> Arc<Self> {
        Arc::new(Fleet::default())
    }

    fn gate(&self) -> Arc<Semaphore> {
        self.gate.get_or_init(|| Arc::new(Semaphore::new(MAX_RUNNING))).clone()
    }

    /// Connects finished background work to the parent; starts the
    /// dispatcher. Once per fleet.
    pub fn attach(self: &Arc<Self>, delivery: Delivery) {
        let first = {
            let mut slot = self.delivery.lock().unwrap();
            if slot.is_some() {
                false
            } else {
                *slot = Some(delivery);
                true
            }
        };
        if first {
            let me = Arc::downgrade(self);
            // Holds the fleet only weakly: it ends with the session.
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    let Some(f) = me.upgrade() else { return };
                    f.dispatch();
                }
            });
        }
    }

    /// Disconnect finished-agent delivery from a parent that is shutting
    /// down. Dropping this sender lets the parent's runner channel close.
    pub fn detach(&self) {
        self.delivery.lock().unwrap().take();
    }

    fn batch_for_launch(&self) -> u64 {
        let mut b = self.batch.lock().unwrap();
        let now = Instant::now();
        let id = match *b {
            Some((id, at)) if now.duration_since(at) < BATCH_GAP => id,
            Some((id, _)) => id + 1,
            None => 1,
        };
        *b = Some((id, now));
        id
    }

    /// Starts `prompt` on a `kind` agent (continuing `resume`'s session if
    /// given). In the background it returns at once; in the foreground it
    /// waits, `cancel` stopping it and `steered` moving it to the background.
    #[allow(clippy::too_many_arguments)]
    pub async fn launch(
        self: &Arc<Self>,
        agents: Arc<dyn Subagents>,
        kind: &str,
        description: &str,
        prompt: &str,
        resume: Option<String>,
        parent: &str,
        isolation: Option<Isolation>,
        background: bool,
        parent_cancel: CancellationToken,
        steered: CancellationToken,
    ) -> Launched {
        let id = format!("a{}", self.next.fetch_add(1, Ordering::SeqCst) + 1);
        // Its own token, so a foreground run can outlive the wait.
        let cancel = CancellationToken::new();
        self.runs.lock().unwrap().push(Run {
            id: id.clone(),
            kind: kind.to_string(),
            description: description.to_string(),
            background,
            batch: if background { self.batch_for_launch() } else { 0 },
            status: Status::Queued,
            queued: Instant::now(),
            began: None,
            ended: None,
            activity: "queued".into(),
            tokens: 0,
            text: String::new(),
            error: None,
            session: resume.clone(),
            worktree: None,
            handle: None,
            cancel: cancel.clone(),
            delivered: !background,
            pulled: false,
            dismissed: false,
        });
        self.changed.notify_waiters();
        self.publish(&id);
        let me = self.clone();
        let stop = cancel.clone();
        let (kind, prompt, parent, rid) = (kind.to_string(), prompt.to_string(), parent.to_string(), id.clone());
        let work = async move {
            let permit = tokio::select! {
                p = me.gate().acquire_owned() => p.ok(),
                _ = cancel.cancelled() => None,
            };
            if permit.is_none() {
                me.finish(&rid, Err("stopped before it started".into()), true);
                return Err("stopped before it started".to_string());
            }
            me.update(&rid, |r| {
                r.status = Status::Running;
                r.began = Some(Instant::now());
                r.activity = "starting".into();
            });
            let progress_me = me.clone();
            let progress_id = rid.clone();
            let progress: Arc<dyn Fn(Progress) + Send + Sync> = Arc::new(move |p| {
                if let Progress::Worktree(w) = p {
                    progress_me.record_worktree(&progress_id, w);
                    return;
                }
                progress_me.update(&progress_id, |r| match p {
                    Progress::Started { session, handle } => {
                        r.session = Some(session);
                        r.handle = Some(handle);
                    }
                    Progress::Activity(a) => r.activity = a,
                    Progress::Tokens(t) => r.tokens = t,
                    Progress::Worktree(_) => unreachable!(),
                })
            });
            use futures::FutureExt;
            let run = agents.run(&kind, &prompt, resume.as_deref(), &parent, isolation, cancel.clone(), progress);
            let out = std::panic::AssertUnwindSafe(run).catch_unwind().await.unwrap_or_else(|_| Err("the agent failed internally".into()));
            drop(permit);
            me.finish(&rid, out.clone(), cancel.is_cancelled());
            out
        };
        let mut work = tokio::spawn(work);
        if background {
            return Launched::Background(id);
        }
        let joined = |r: Result<Result<ChildOutcome, String>, tokio::task::JoinError>| r.unwrap_or_else(|e| Err(format!("the agent failed internally: {e}")));
        tokio::select! {
            // An answer ready together with a message is still the answer.
            biased;
            r = &mut work => Launched::Finished(id, joined(r)),
            _ = parent_cancel.cancelled() => {
                stop.cancel();
                Launched::Finished(id, joined(work.await))
            }
            _ = steered.cancelled() => {
                // From here on it is announced as any background run is.
                let batch = self.batch_for_launch();
                self.update(&id, |r| {
                    r.background = true;
                    r.batch = batch;
                    r.delivered = false;
                });
                Launched::Detached(id)
            }
        }
    }

    fn update(&self, id: &str, f: impl FnOnce(&mut Run)) {
        if let Some(r) = self.runs.lock().unwrap().iter_mut().find(|r| r.id == id) {
            f(r);
        }
        self.changed.notify_waiters();
        self.publish(id);
    }

    fn publish(&self, id: &str) {
        let Some(d) = self.delivery.lock().unwrap().clone() else { return };
        if let Some(view) = self.view(id) {
            let _ = d.handle.events.send(bp_types::AgentEvent::Subagent { agent: serde_json::json!(view) });
        }
    }

    fn record_worktree(&self, id: &str, mut wt: Worktree) {
        let mut runs = self.runs.lock().unwrap();
        let Some(i) = runs.iter().position(|r| r.id == id) else { return };
        let session = runs[i].session.clone();
        let files: std::collections::HashSet<_> = wt.files.iter().collect();
        for other in runs.iter_mut().filter(|r| r.id != id && r.session != session) {
            let Some(prev) = &mut other.worktree else { continue };
            for f in prev.files.iter().filter(|p| files.contains(p)) {
                if !wt.overlaps.contains(f) { wt.overlaps.push(f.clone()); }
                if !prev.overlaps.contains(f) { prev.overlaps.push(f.clone()); }
            }
        }
        runs[i].worktree = Some(wt);
        drop(runs);
        self.publish(id);
    }

    pub fn view(&self, id: &str) -> Option<RunView> {
        Self::find(&mut self.runs.lock().unwrap(), id).map(|r| r.view())
    }

    pub fn worktree(&self, id: &str) -> Option<Worktree> {
        Self::find(&mut self.runs.lock().unwrap(), id).and_then(|r| r.worktree.clone())
    }

    /// Reading through a remote UI must not consume the parent's notification.
    pub fn preview(&self, id: &str) -> Result<String, String> {
        Self::find(&mut self.runs.lock().unwrap(), id).map(|r| report(r, None)).ok_or_else(|| format!("no agent {id}"))
    }

    fn finish(&self, id: &str, out: Result<ChildOutcome, String>, stopped: bool) {
        self.update(id, |r| {
            r.ended = Some(Instant::now());
            r.handle = None;
            match out {
                Ok(o) => {
                    r.session = Some(o.session);
                    r.text = o.text;
                    r.tokens = r.tokens.max(o.tokens);
                    r.status = if o.incomplete { Status::Incomplete } else { Status::Done };
                }
                Err(e) => {
                    r.error = Some(e);
                    r.status = if stopped { Status::Stopped } else { Status::Failed };
                }
            }
            r.activity.clear();
        });
    }

    pub fn views(&self) -> Vec<RunView> {
        self.runs.lock().unwrap().iter().map(Run::view).collect()
    }

    pub fn count(&self) -> usize {
        self.runs.lock().unwrap().len()
    }

    /// A cancelled autonomous run must not restart itself by delivering
    /// its pending results as a brand new user message.
    pub fn cancel_pending(&self) {
        for run in self.runs.lock().unwrap().iter_mut() {
            run.delivered = true;
            if !run.status.finished() { run.cancel.cancel(); }
        }
    }

    /// Runs the live panel shows: not yet dismissed.
    pub fn live(&self) -> Vec<RunView> {
        self.runs.lock().unwrap().iter().filter(|r| !r.dismissed).map(Run::view).collect()
    }

    /// The user moved on: finished runs leave the panel.
    pub fn dismiss_finished(&self) {
        for r in self.runs.lock().unwrap().iter_mut() {
            if r.status.finished() {
                r.dismissed = true;
            }
        }
    }

    pub fn any_running(&self) -> bool {
        self.runs.lock().unwrap().iter().any(|r| !r.status.finished())
    }

    /// Background work the parent has not heard about yet.
    pub fn pending(&self) -> bool {
        // The dispatcher marks delivered before sending to the idle channel.
        // Wait until the send finishes before a parent decides to exit.
        let _delivery = self.delivery.lock().unwrap();
        self.runs.lock().unwrap().iter().any(|r| r.background && (!r.status.finished() || (!r.delivered && !r.pulled)))
    }

    /// Resolves an id: a run id (`a3`) or a session id (prefix).
    fn find<'a>(runs: &'a mut [Run], id: &str) -> Option<&'a mut Run> {
        let i = runs.iter().rposition(|r| r.id == id || r.session.as_deref().is_some_and(|s| !id.is_empty() && s.starts_with(id)))?;
        Some(&mut runs[i])
    }

    /// The session a run used, to resume it.
    pub fn session_of(&self, id: &str) -> Option<String> {
        Self::find(&mut self.runs.lock().unwrap(), id).and_then(|r| r.session.clone())
    }

    /// A message into a running agent's turn.
    pub fn steer(&self, id: &str, text: &str) -> Result<(), String> {
        let mut runs = self.runs.lock().unwrap();
        let r = Self::find(&mut runs, id).ok_or_else(|| format!("no agent {id}"))?;
        match (&r.handle, r.status) {
            (Some(h), Status::Running) => {
                if h.steer(PendingInput::new(text)) {
                    Ok(())
                } else {
                    Err(format!("agent {} is finishing and cannot take messages", r.id))
                }
            }
            (_, Status::Queued) => Err(format!("agent {} has not started yet", r.id)),
            _ => Err(format!("agent {} is not running", r.id)),
        }
    }

    pub fn stop(&self, id: &str) -> Result<(), String> {
        let mut runs = self.runs.lock().unwrap();
        let r = Self::find(&mut runs, id).ok_or_else(|| format!("no agent {id}"))?;
        if r.status.finished() {
            return Err(format!("agent {} already finished", r.id));
        }
        r.cancel.cancel();
        Ok(())
    }

    /// Stops everything (the parent session ends).
    pub fn stop_all(&self) {
        for r in self.runs.lock().unwrap().iter() {
            if !r.status.finished() {
                r.cancel.cancel();
            }
        }
    }

    /// Let cancelled children reap their tools and inspect their worktrees.
    pub async fn shutdown(&self) {
        self.stop_all();
        let _ = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let wake = self.changed.notified();
                if !self.any_running() { break; }
                wake.await;
            }
        }).await;
    }

    /// The full result of `id`, waiting for it when `wait` (until `cancel`,
    /// `timeout`, or a message for the parent: `steered`). Marks it pulled
    /// so it is not announced again.
    pub async fn result(&self, id: &str, wait: bool, timeout: Duration, cancel: &CancellationToken, steered: &CancellationToken) -> Result<String, String> {
        let deadline = Instant::now() + timeout;
        loop {
            let wake = self.changed.notified();
            {
                let mut runs = self.runs.lock().unwrap();
                let r = Self::find(&mut runs, id).ok_or_else(|| format!("no agent {id}"))?;
                if r.status.finished() {
                    r.pulled = true;
                    return Ok(report(r, None));
                }
                if !wait {
                    let v = r.view();
                    return Ok(format!(
                        "Agent {} ({}) is {} — {}, {} so far. You will be notified when it finishes; call task_result with wait=true only if you have nothing else to do.",
                        v.id,
                        v.kind,
                        if v.status == Status::Queued { "queued" } else { "still running" },
                        if v.activity.is_empty() { "working".into() } else { v.activity.clone() },
                        secs(v.elapsed)
                    ));
                }
            }
            tokio::select! {
                _ = wake => {}
                _ = cancel.cancelled() => return Err("stopped waiting (the agent keeps running)".into()),
                _ = steered.cancelled() => return Ok(format!("Stopped waiting for {id}: a new message arrived. The agent keeps running and you will be notified when it finishes; read the new message first.")),
                _ = tokio::time::sleep_until(deadline.into()) => return Err(format!("{id} is still running after {}; it keeps going and you will be notified", secs(timeout))),
            }
        }
    }

    /// Sends what is ready: whole batches, or what of a batch is done once
    /// its first answer has waited `BATCH_WAIT`.
    fn dispatch(&self) {
        let delivery = self.delivery.lock().unwrap();
        let Some(d) = delivery.as_ref() else { return };
        let msg = {
            let mut runs = self.runs.lock().unwrap();
            let mut batches: Vec<u64> = runs.iter().filter(|r| r.background && r.status.finished() && !r.delivered && !r.pulled).map(|r| r.batch).collect();
            batches.dedup();
            let mut ready = Vec::new();
            for b in batches {
                let open = runs.iter().any(|r| r.batch == b && r.background && !r.status.finished());
                let oldest = runs.iter().filter(|r| r.batch == b && r.status.finished() && !r.delivered && !r.pulled).filter_map(|r| r.ended).min();
                if !open || oldest.is_some_and(|t| t.elapsed() >= BATCH_WAIT) {
                    for r in runs.iter_mut().filter(|r| r.batch == b && r.background && r.status.finished() && !r.delivered && !r.pulled) {
                        r.delivered = true;
                        ready.push(report(r, Some(PREVIEW)));
                    }
                }
            }
            if ready.is_empty() {
                return;
            }
            let still = runs.iter().filter(|r| r.background && !r.status.finished()).count();
            let tail = if still > 0 { format!("\n{still} other agent(s) still running; you will be notified.") } else { String::new() };
            format!("<task-notification>\n{}\n</task-notification>\nBackground agents you started have reported. Continue with their results; call task_result(id) for an answer cut short above.{tail}", ready.join("\n\n"))
        };
        let p = PendingInput::new(msg);
        match d.handle.try_steer(p) {
            Ok(true) => {}
            Ok(false) => {}
            Err(p) => {
                let _ = d.idle.send(p);
            }
        }
    }
}

fn secs(d: Duration) -> String {
    let s = d.as_secs();
    if s < 60 { format!("{s}s") } else { format!("{}m {}s", s / 60, s % 60) }
}

/// One agent's report: a header line, an honest status, and its answer
/// (cut to `preview` characters when given).
fn report(r: &Run, preview: Option<usize>) -> String {
    let v = r.view();
    let note = match r.status {
        Status::Done => "completed".to_string(),
        Status::Incomplete => "STOPPED AT ITS STEP LIMIT — the answer may be partial; the task may not be finished".to_string(),
        Status::Failed => format!("FAILED: {}", r.error.as_deref().unwrap_or("unknown error")),
        Status::Stopped => "STOPPED BY THE USER — any output is partial; the task was NOT finished".to_string(),
        _ => "running".to_string(),
    };
    let session = v.session.as_deref().map(|s| format!(" · session {s}")).unwrap_or_default();
    let mut out = format!("[agent {} · {} · \"{}\" · {note} · {} · {}k tokens{session}]", v.id, v.kind, v.description, secs(v.elapsed), v.tokens.div_ceil(1000));
    if let Some(wt) = &v.worktree { out.push_str(&wt.report()); }
    let text = r.text.trim();
    if !text.is_empty() {
        let n = text.chars().count();
        match preview {
            Some(max) if n > max => {
                let cut: String = text.chars().take(max).collect();
                out.push_str(&format!("\n{cut}…\n(cut at {max} of {n} characters; task_result(\"{}\") has it all)", v.id));
            }
            _ => out.push_str(&format!("\n{text}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;

    /// Answers after `ms`, with `text`.
    struct Slow(u64);

    #[async_trait]
    impl Subagents for Slow {
        async fn run(&self, _k: &str, prompt: &str, _t: Option<&str>, _p: &str, _isolation: Option<Isolation>, cancel: CancellationToken, progress: Arc<dyn Fn(Progress) + Send + Sync>) -> Result<ChildOutcome, String> {
            progress(Progress::Activity(format!("thinking about {prompt}")));
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(self.0)) => {}
                _ = cancel.cancelled() => return Err("aborted".into()),
            }
            Ok(ChildOutcome { session: format!("s-{prompt}"), text: format!("answer to {prompt}"), tokens: 1500, incomplete: false })
        }
        fn kinds(&self) -> Vec<(String, String)> {
            vec![("explore".into(), "".into())]
        }
    }

    fn attached() -> (Arc<Fleet>, mpsc::UnboundedReceiver<PendingInput>) {
        let f = Fleet::new();
        let (tx, rx) = mpsc::unbounded_channel();
        let agent_handle = bp_core::Handle::detached();
        f.attach(Delivery { handle: agent_handle, idle: tx });
        (f, rx)
    }

    #[tokio::test]
    async fn a_batch_is_reported_once_when_all_are_done() {
        let (f, mut rx) = attached();
        let agents: Arc<dyn Subagents> = Arc::new(Slow(100));
        for p in ["one", "two"] {
            let l = f.launch(agents.clone(), "explore", p, p, None, "parent", None, true, CancellationToken::new(), CancellationToken::new()).await;
            assert!(matches!(l, Launched::Background(_)));
        }
        assert!(f.pending());
        let msg = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap();
        assert!(msg.text.contains("answer to one") && msg.text.contains("answer to two"), "{}", msg.text);
        assert!(tokio::time::timeout(Duration::from_millis(1500), rx.recv()).await.is_err(), "announced twice");
        assert!(!f.pending());
    }

    #[tokio::test]
    async fn a_pulled_result_is_not_announced_and_foreground_waits() {
        let (f, mut rx) = attached();
        let agents: Arc<dyn Subagents> = Arc::new(Slow(50));
        let Launched::Background(id) = f.launch(agents.clone(), "explore", "x", "x", None, "parent", None, true, CancellationToken::new(), CancellationToken::new()).await else { panic!() };
        let full = f.result(&id, true, Duration::from_secs(5), &CancellationToken::new(), &CancellationToken::new()).await.unwrap();
        assert!(full.contains("answer to x"));
        assert!(tokio::time::timeout(Duration::from_millis(1500), rx.recv()).await.is_err());
        let Launched::Finished(_, out) = f.launch(agents, "explore", "y", "y", None, "parent", None, false, CancellationToken::new(), CancellationToken::new()).await else { panic!() };
        assert_eq!(out.unwrap().text, "answer to y");
    }

    #[tokio::test]
    async fn a_message_moves_a_foreground_agent_to_the_background() {
        let (f, mut rx) = attached();
        let agents: Arc<dyn Subagents> = Arc::new(Slow(300));
        let steered = CancellationToken::new();
        let s = steered.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            s.cancel();
        });
        let l = tokio::time::timeout(Duration::from_millis(200), f.launch(agents, "explore", "fg", "fg", None, "parent", None, false, CancellationToken::new(), steered)).await.expect("still waiting after the message");
        assert!(matches!(l, Launched::Detached(_)));
        let msg = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap();
        assert!(msg.text.contains("answer to fg"), "{}", msg.text);
    }

    #[tokio::test]
    async fn a_message_ends_a_wait_for_a_result() {
        let (f, mut rx) = attached();
        let agents: Arc<dyn Subagents> = Arc::new(Slow(300));
        let Launched::Background(id) = f.launch(agents, "explore", "x", "x", None, "parent", None, true, CancellationToken::new(), CancellationToken::new()).await else { panic!() };
        let steered = CancellationToken::new();
        steered.cancel();
        let r = tokio::time::timeout(Duration::from_millis(200), f.result(&id, true, Duration::from_secs(5), &CancellationToken::new(), &steered)).await.expect("still waiting after the message");
        assert!(r.unwrap().contains("keeps running"));
        // Not pulled: it is still announced when done.
        let msg = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap();
        assert!(msg.text.contains("answer to x"), "{}", msg.text);
    }

    #[tokio::test]
    async fn detach_closes_the_parent_delivery_channel() {
        let fleet = Fleet::new();
        let (tx, mut rx) = mpsc::unbounded_channel();
        fleet.attach(Delivery { handle: Handle::detached(), idle: tx });
        fleet.detach();
        assert!(rx.recv().await.is_none());
    }

    #[tokio::test]
    async fn the_gate_queues_and_stop_reports_honestly() {
        let (f, mut rx) = attached();
        let agents: Arc<dyn Subagents> = Arc::new(Slow(60_000));
        let mut ids = Vec::new();
        for i in 0..MAX_RUNNING + 2 {
            if let Launched::Background(id) = f.launch(agents.clone(), "explore", "long", &i.to_string(), None, "parent", None, true, CancellationToken::new(), CancellationToken::new()).await {
                ids.push(id);
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        let v = f.views();
        assert_eq!(v.iter().filter(|r| r.status == Status::Running).count(), MAX_RUNNING);
        assert_eq!(v.iter().filter(|r| r.status == Status::Queued).count(), 2);
        f.stop_all();
        let msg = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap();
        assert!(msg.text.contains("STOPPED BY THE USER"), "{}", msg.text);
    }
}

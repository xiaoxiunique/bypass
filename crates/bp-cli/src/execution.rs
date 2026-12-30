//! Shared headless execution contract. A turn ending, a prompt being
//! delivered, and the task actually passing verification are distinct.

use crate::goal::{self, Goal, SharedGoal};
use bp_core::budget::BudgetSnapshot;
use bp_core::{Agent, PendingInput};
use bp_tools::fleet::{Delivery, Fleet};
use bp_types::{AgentEvent, TurnEndReason, Usage};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Completed,
    Verified,
    NeedsInput,
    GoalUnmet,
    MaxTurns,
    MaxSteps,
    BudgetExceeded,
    BudgetUnknown,
    Aborted,
    Timeout,
    DoomLoop,
    Error,
}

impl Status {
    pub fn code(self) -> i32 {
        match self {
            Self::Completed | Self::Verified => 0,
            Self::Aborted => 130,
            Self::Timeout => 124,
            Self::MaxTurns | Self::MaxSteps => 3,
            Self::BudgetExceeded | Self::BudgetUnknown => 4,
            Self::NeedsInput | Self::GoalUnmet => 5,
            Self::Error | Self::DoomLoop => 1,
        }
    }

    pub fn from_turn(reason: TurnEndReason) -> Self {
        match reason {
            TurnEndReason::Stop => Self::Completed,
            TurnEndReason::MaxSteps => Self::MaxSteps,
            TurnEndReason::Aborted => Self::Aborted,
            TurnEndReason::Error => Self::Error,
            TurnEndReason::DoomLoop => Self::DoomLoop,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Verification {
    pub command: String,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub timeout_secs: u64,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct End {
    pub status: Status,
    pub reason: String,
    pub verification: Option<Verification>,
}

impl End {
    pub fn new(status: Status, reason: impl Into<String>) -> Self {
        Self { status, reason: reason.into(), verification: None }
    }

    pub fn turn(reason: TurnEndReason) -> Self {
        let status = Status::from_turn(reason);
        let why = match reason {
            TurnEndReason::Stop => "model finished",
            TurnEndReason::MaxSteps => "step limit reached",
            TurnEndReason::Aborted => "interrupted",
            TurnEndReason::Error => "turn failed",
            TurnEndReason::DoomLoop => "repeated tool calls",
        };
        Self::new(status, why)
    }

    pub fn check_budget(mut self, budget: &BudgetSnapshot) -> Self {
        if budget.exceeded {
            if budget.unpriced_requests > 0 {
                self.status = Status::BudgetUnknown;
                self.reason = "price or usage unavailable for a capped run".into();
            } else {
                self.status = Status::BudgetExceeded;
                self.reason = "budget cap reached".into();
            }
        }
        self
    }
}

/// Idle child completions belong to this run. In particular, do not report
/// success or run the verification command before a late writer finishes.
pub struct Background {
    pub fleet: Arc<Fleet>,
    pub idle: mpsc::UnboundedReceiver<PendingInput>,
    pub cancel: CancellationToken,
    pub timeout: Option<Duration>,
}

impl Background {
    pub fn attach(agent: &Agent, fleet: Arc<Fleet>) -> Self {
        let (tx, idle) = mpsc::unbounded_channel();
        fleet.attach(Delivery { handle: agent.handle(), idle: tx });
        Self { fleet, idle, cancel: CancellationToken::new(), timeout: None }
    }

    pub async fn next(&mut self, agent: &Agent) -> Result<Option<PendingInput>, End> {
        let stop = agent.env.budget.stop_token();
        loop {
            if self.cancel.is_cancelled() || stop.is_cancelled() {
                return Err(End::turn(TurnEndReason::Aborted));
            }
            if !self.fleet.pending() {
                return Ok(self.idle.try_recv().ok());
            }
            tokio::select! {
                p = self.idle.recv() => return p.map(Some).ok_or_else(|| End::new(Status::Error, "child delivery stopped")),
                _ = self.cancel.cancelled() => {}
                _ = stop.cancelled() => {}
                // A side task can pull a result instead of triggering a notification.
                _ = tokio::time::sleep(Duration::from_millis(500)) => {}
            }
        }
    }
}

/// Interpreted only for explicit headless and scheduled user prompts. An
/// arbitrary RPC message remains text until its host requests goal.start.
pub fn prompt(text: &str) -> Result<(PendingInput, Option<Goal>), String> {
    let goal = if let Some(c) = text.strip_prefix("/goal ") {
        Some(Goal::parse(c.trim())?)
    } else {
        text.strip_prefix("/auto ").map(str::trim).filter(|s| !s.is_empty()).map(Goal::auto)
    };
    let first = goal.as_ref().map(Goal::initial_prompt).unwrap_or_else(|| text.to_string());
    Ok((PendingInput::new(first), goal))
}

pub fn shared_goal(goal: Option<Goal>) -> SharedGoal {
    Arc::new(Mutex::new(goal))
}

/// Capture run-local totals from cumulative counters even when several
/// turns, models or children contribute to one answer.
pub struct Start {
    at: Instant,
    client_id: String,
    turns: u64,
    steps: u64,
    children: usize,
    budget: BudgetSnapshot,
    prior_tree: Option<String>,
}

impl Start {
    pub fn new(agent: &Agent, fleet: &Fleet, client_id: String) -> Self {
        let (turns, steps) = agent.counters();
        Self { at: Instant::now(), client_id, turns, steps, children: fleet.count(), budget: agent.env.budget.snapshot(),
            prior_tree: agent.changes().last().map(|c| c.after.clone()) }
    }

    pub fn finish(self, agent: &Agent, fleet: &Fleet, end: End) -> Value {
        let (turns, steps) = agent.counters();
        let b = agent.env.budget.snapshot();
        let before = self.budget.usage;
        let usage = Usage {
            input: b.usage.input - before.input, output: b.usage.output - before.output,
            cache_read: b.usage.cache_read - before.cache_read, cache_write: b.usage.cache_write - before.cache_write,
            reasoning: b.usage.reasoning - before.reasoning,
        };
        let changes: BTreeSet<_> = agent.changes().iter().rev()
            .take_while(|c| Some(&c.after) != self.prior_tree.as_ref()).flat_map(|c| &c.files).collect();
        let mut worktrees = Vec::new();
        let mut children = Vec::new();
        for view in fleet.views().into_iter().skip(self.children) {
            children.push(json!({"agent_id":view.id,"session_id":view.session,"kind":view.kind,"status":view.status}));
            if let Some(w) = view.worktree {
                let mut wt = json!(w);
                wt["agent_id"] = json!(view.id);
                wt["session_id"] = json!(view.session);
                worktrees.push(wt);
            }
        }
        let mut report = json!({
            "session_id": agent.session_id, "client_id": self.client_id, "cwd":agent.cwd,
            "duration_ms": self.at.elapsed().as_millis() as u64,
            "turns": turns - self.turns, "steps": steps - self.steps,
            "subagents": children.len(), "children":children, "worktrees": worktrees,
            "cost_usd": b.spent_usd - self.budget.spent_usd, "total_cost_usd": b.spent_usd,
            "requests": b.requests - self.budget.requests, "unpriced_requests": b.unpriced_requests - self.budget.unpriced_requests,
            "usage": usage, "files_changed": changes.len(), "files": changes,
            "exit_code": end.status.code(), "status": end.status, "reason": end.reason, "verification": end.verification,
        });
        let h = agent.handle();
        if !h.recording_failed() { h.append_custom("run_result", report.clone()); }
        if h.recording_failed() {
            report["status"] = json!("error");
            report["exit_code"] = json!(1);
            report["reason"] = json!("session could not be saved");
        }
        h.emit(AgentEvent::RunResult { result: report.clone() });
        report
    }
}

pub async fn run(agent: &mut Agent, input: PendingInput, goal: &SharedGoal, bg: &mut Background) -> Value {
    run_inner(agent, input, goal, bg, false).await
}

/// Recheck a saved pursuit before asking the worker to repeat anything.
pub async fn resume(agent: &mut Agent, input: PendingInput, goal: &SharedGoal, bg: &mut Background) -> Value {
    run_inner(agent, input, goal, bg, true).await
}

async fn run_inner(agent: &mut Agent, input: PendingInput, goal: &SharedGoal, bg: &mut Background, recheck: bool) -> Value {
    let start = Start::new(agent, &bg.fleet, input.client_id.clone());
    agent.handle().set_parent_cancel(bg.cancel.clone());
    if let Some(g) = goal.lock().unwrap().as_mut() {
        g.cancel = bg.cancel.child_token();
        g.paused = false;
        g.announce(&agent.handle(), "start", None, None);
        if !recheck { g.record_run(&agent.handle(), &input); }
    }
    let timeout = bg.timeout;
    let stop = bg.cancel.clone();
    let children = bg.fleet.clone();
    let end = {
        let work = async {
            let first = if recheck {
                bp_core::agent::TurnOutcome { reason: TurnEndReason::Stop, usage: Default::default(), steps: 0 }
            } else {
                agent.run_until_idle(input).await
            };
            goal::pursue_inner(agent, goal, first, &mut || None, !recheck, bg).await
        };
        tokio::pin!(work);
        match timeout {
            Some(limit) => tokio::select! {
                end = &mut work => end,
                _ = tokio::time::sleep(limit) => {
                    stop.cancel();
                    children.cancel_pending();
                    // Let the command kill its process group and close its
                    // pending calls instead of dropping it mid-write.
                    let mut end = work.await;
                    end.status = Status::Timeout;
                    end.reason = format!("run timed out after {}s", limit.as_secs());
                    end
                }
            },
            None => work.await,
        }
    };
    agent.settle_title().await;
    let end = end.check_budget(&agent.env.budget.snapshot());
    if end.status.code() != 0 {
        bg.fleet.cancel_pending();
        bg.fleet.shutdown().await;
        while bg.idle.try_recv().is_ok() {}
    }
    agent.handle().set_parent_cancel(CancellationToken::new());
    start.finish(agent, &bg.fleet, end)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bp_core::testkit::{self, Mock};

    async fn execute(text: &str, limit: Option<f64>, steps: u32) -> (Mock, Value) {
        let dir = tempfile::tempdir().unwrap();
        let m = Mock::default();
        m.respond_with(|_| testkit::text("done"));
        let mut agent = Agent::new(bp_core::AgentSetup {
            model: testkit::model(&m.serve().await), cwd: dir.path().into(), system: "test".into(), thinking: None,
            tools: Default::default(), hooks: vec![Arc::new(bp_tools::smart::MaxSteps { max: steps })],
            session: None, messages: vec![], env: Default::default(), instant_interrupt: true,
            retry: Default::default(), client: reqwest::Client::new(), compaction: Default::default(),
            small_model: None, message_ids: vec![], snapshots: None, title_prompt: None,
        });
        agent.env.budget.set_limit(limit);
        let mut bg = Background::attach(&agent, Fleet::new());
        let (input, goal) = prompt(text).unwrap();
        let report = run(&mut agent, input, &shared_goal(goal), &mut bg).await;
        (m, report)
    }

    #[tokio::test]
    async fn verify_is_a_real_gate_and_step_limits_never_look_successful() {
        let (m, rep) = execute("/goal --verify 'exit 7' --max-turns 2", None, 0).await;
        assert_eq!(rep["status"], "max_turns");
        assert_eq!(rep["exit_code"], 3);
        assert_eq!(rep["turns"], 2);
        assert_eq!(rep["verification"]["exit_code"], 7);
        assert!(m.requests()[1].to_string().contains("exit 7"));
        let (_, rep) = execute("/goal --verify true", None, 0).await;
        assert_eq!(rep["status"], "verified");
        assert_eq!(rep["verification"]["exit_code"], 0);
        let (m, rep) = execute("/goal --verify true", None, 1).await;
        assert_eq!(rep["status"], "max_steps");
        assert_ne!(rep["exit_code"], 0);
        assert_eq!(m.requests().len(), 1);
        assert!(rep["verification"].is_null());
    }

    #[tokio::test]
    async fn budget_covers_judges_and_blocks_the_next_turn() {
        let model = testkit::model("http://localhost");
        let price = model.info.price.as_ref().unwrap();
        let usd = price.cost(&Usage { input: 10, output: 2, ..Default::default() });
        let (m, r) = execute("/goal --max-turns 5 keep trying", Some(usd * 1.5), 0).await;
        assert_eq!(m.requests().len(), 2);
        assert_eq!(r["requests"], 2);
        assert_eq!(r["status"], "budget_exceeded");
        assert_eq!(r["exit_code"], 4);
    }
}

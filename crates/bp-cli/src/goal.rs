//! Pursuits that keep the agent going without the user at the keyboard,
//! one separate model call after every turn:
//!
//! - `/goal <condition>`, as in Claude Code: a judge reads the end of the
//!   transcript and finds the condition met, not yet met (its reason guides
//!   the next turn) or impossible. The working model never grades itself.
//! - `/auto [goal]`, as in amux's auto mode: a supervisor reads the goal and
//!   the transcript and writes the next instruction itself — the direction,
//!   the push — or stops when the goal is reached or only the user can
//!   decide what comes next. Without a goal it keeps the work going.

use crate::execution::{Background, End, Status, Verification};
use bp_core::agent::TurnOutcome;
use bp_core::session::{Entry, EntryBody};
use bp_core::{Agent, PendingInput};
use bp_llm::{Request, ThinkingLevel};
use bp_types::{AgentEvent, Message, Part, Role, TurnEndReason};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio_util::sync::CancellationToken;

/// Turns one goal may take before bp gives up on it.
const MAX_TURNS: u32 = 100;
/// Instructions auto mode sends before it stops, unless the config's
/// `auto_max_turns` says otherwise.
const AUTO_MAX_TURNS: u32 = 100;
static AUTO_BUDGET: AtomicU32 = AtomicU32::new(AUTO_MAX_TURNS);

/// Takes the config's `auto_max_turns`.
pub fn set_auto_max_turns(turns: Option<u32>) {
    AUTO_BUDGET.store(auto_budget(turns), Ordering::Relaxed);
}

/// Unset or 0 keeps the default.
fn auto_budget(turns: Option<u32>) -> u32 {
    turns.filter(|&t| t > 0).unwrap_or(AUTO_MAX_TURNS)
}

/// Instructions auto mode sends before it stops.
pub fn auto_max_turns() -> u32 {
    AUTO_BUDGET.load(Ordering::Relaxed)
}
/// Supervisor answers in a row that can be retried before auto stops.
const AUTO_MAX_FAILURES: u32 = 3;
/// A longer instruction means the supervisor ignored its contract.
const AUTO_MAX_MESSAGE: usize = 2000;
/// What a supervisor's instruction starts with in the transcript.
pub const AUTO_PREFIX: &str = "[auto] ";

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Mode {
    /// `/goal`: a judge checks the condition.
    Goal,
    /// `/auto`: a supervisor writes the next step.
    Auto,
}

#[derive(Debug, Clone)]
pub struct Goal {
    pub mode: Mode,
    pub condition: String,
    /// Optional deterministic shell command run after every turn (`--verify "<cmd>"`).
    /// A non-zero exit skips the LLM judge and feeds the command's error tail
    /// straight into the next turn.
    pub verify: Option<String>,
    pub verify_timeout_secs: u64,
    pub turn_limit: Option<u32>,
    pub turns: u32,
    pub tokens: u64,
    pub started: Instant,
    pub last_reason: Option<String>,
    /// What the checks themselves used (auto's supervisor).
    pub checks: bp_types::Usage,
    /// The evaluator is reading the transcript.
    pub checking: bool,
    /// Cancels a check in flight (`/goal clear`, Esc, leaving the session).
    pub cancel: CancellationToken,
    /// Interrupted: nothing runs until the user's next message.
    pub paused: bool,
    /// Notes the user added while auto runs (`/auto add …`), for every
    /// decision from the next one on.
    pub notes: Vec<String>,
}

pub struct RestoredGoal {
    pub goal: Goal,
    pub phase: String,
    pub message: Option<String>,
    pub input_started: bool,
}

impl Goal {
    pub fn new(condition: &str) -> Self {
        Goal { mode: Mode::Goal, condition: condition.trim().to_string(), verify: None, verify_timeout_secs: 180, turn_limit: None, turns: 0, tokens: 0, started: Instant::now(), last_reason: None, checks: Default::default(), checking: false, cancel: CancellationToken::new(), paused: false, notes: Vec::new() }
    }

    /// Parse `/goal [--verify "<cmd>"] [condition]` (supports `--verify` anywhere).
    pub fn parse(input: &str) -> Result<Self, String> {
        let s = input.trim();
        let (verify, rest) = extract_option(s, "--verify")?;
        let (timeout, rest) = extract_option(&rest, "--verify-timeout")?;
        let (turns, rest) = extract_option(&rest, "--max-turns")?;
        if timeout.is_some() && verify.is_none() { return Err("--verify-timeout requires --verify".into()); }
        let verify_timeout_secs = timeout.as_deref().map(parse_timeout).transpose()?.unwrap_or(180);
        let turn_limit = turns.as_deref().map(|n| n.parse::<u32>().ok().filter(|&v| v > 0).ok_or("--max-turns requires a positive integer")).transpose()?;
        let condition = rest.trim().to_string();
        if verify.is_none() && condition.is_empty() {
            return Err("provide a goal condition or `--verify \"<command>\"`".into());
        }
        Ok(Goal { verify, condition, verify_timeout_secs, turn_limit, ..Goal::new("") })
    }

    /// The first prompt sent to the agent when this goal begins.
    pub fn initial_prompt(&self) -> String {
        match (&self.verify, self.condition.is_empty()) {
            (Some(cmd), true) => format!("Make this verification command pass: `{cmd}`"),
            (Some(cmd), false) => format!("{}\n\nVerification command that must exit 0: `{cmd}`", self.condition),
            (None, _) => self.condition.clone(),
        }
    }

    /// Human-readable summary for notices.
    pub fn describe(&self) -> String {
        match (&self.verify, self.condition.is_empty()) {
            (Some(cmd), true) => format!("verify `{cmd}`"),
            (Some(cmd), false) => format!("{} (verify `{cmd}`)", self.condition),
            (None, _) => self.condition.clone(),
        }
    }

    /// Auto mode towards `goal` (empty: keep the current work going).
    pub fn auto(goal: &str) -> Self {
        Goal { mode: Mode::Auto, ..Goal::new(goal) }
    }

    /// "Goal" / "Auto", for messages.
    /// Where it stands, to the lifecycle hook and every listener (an
    /// `auto` event): `phase` is start, check, step, pause or stop.
    pub fn announce(&self, handle: &bp_core::Handle, phase: &str, message: Option<String>, reason: Option<String>) {
        self.record(handle, phase, message.as_deref());
        let mode = match self.mode {
            Mode::Goal => "goal",
            Mode::Auto => "auto",
        };
        handle.emit(AgentEvent::Auto { phase: phase.into(), mode: mode.into(), goal: self.condition.clone(), turn: self.turns, max_turns: self.max_turns(), message, reason });
    }

    fn record(&self, handle: &bp_core::Handle, phase: &str, message: Option<&str>) {
        handle.append_custom("pursuit", serde_json::json!({
            "phase": phase,
            "mode": if self.mode == Mode::Auto { "auto" } else { "goal" },
            "condition": self.condition,
            "verify": self.verify,
            "verify_timeout_secs": self.verify_timeout_secs,
            "turn_limit": self.turn_limit,
            "turns": self.turns,
            "notes": self.notes,
            "paused": self.paused || phase == "pause",
            "message": message,
        }));
    }

    pub fn record_notes(&self, handle: &bp_core::Handle) {
        handle.append_custom("pursuit_notes", serde_json::json!({ "notes": self.notes }));
    }

    pub fn checkpoint(&self, handle: &bp_core::Handle) {
        self.record(handle, if self.paused { "pause" } else { "check" }, None);
    }

    pub fn record_run(&self, handle: &bp_core::Handle, input: &PendingInput) {
        self.record(handle, "run", Some(&input.text));
    }

    pub fn restored(path: &[&Entry]) -> Option<RestoredGoal> {
        let (state_index, state) = path.iter().enumerate().rev().find_map(|(i, e)| match &e.body {
            EntryBody::Custom { kind, data } if kind == "pursuit" => Some((i, data)),
            _ => None,
        })?;
        let phase = state["phase"].as_str()?.to_string();
        if phase == "stop" { return None; }
        let mut goal = match state["mode"].as_str()? {
            "auto" => Goal::auto(state["condition"].as_str()?),
            "goal" => Goal::new(state["condition"].as_str()?),
            _ => return None,
        };
        goal.verify = state["verify"].as_str().map(str::to_string);
        goal.verify_timeout_secs = state["verify_timeout_secs"].as_u64().filter(|n| *n > 0).unwrap_or(180);
        goal.turn_limit = state["turn_limit"].as_u64().and_then(|n| u32::try_from(n).ok()).filter(|&n| n > 0);
        goal.turns = u32::try_from(state["turns"].as_u64()?).ok()?;
        goal.notes = path.iter().rev().find_map(|e| match &e.body {
            EntryBody::Custom { kind, data } if kind == "pursuit_notes" => serde_json::from_value(data["notes"].clone()).ok(),
            EntryBody::Custom { kind, data } if kind == "pursuit" => serde_json::from_value(data["notes"].clone()).ok(),
            _ => None,
        }).unwrap_or_default();
        goal.paused = state["paused"].as_bool().unwrap_or(phase == "pause");
        let message = state["message"].as_str().map(str::to_string);
        let input_started = message.as_ref().is_some_and(|text| {
            path[state_index + 1..].iter().any(|e| matches!(&e.body, EntryBody::Message { message } if message.role == Role::User && message.text() == *text))
        });
        Some(RestoredGoal { goal, phase, message, input_started })
    }

    pub fn label(&self) -> &'static str {
        match self.mode {
            Mode::Goal => "Goal",
            Mode::Auto => "Auto",
        }
    }

    pub fn glyph(&self) -> &'static str {
        match self.mode {
            Mode::Goal => "◎",
            Mode::Auto => "⟳",
        }
    }

    fn command(&self) -> &'static str {
        match self.mode {
            Mode::Goal => "/goal clear",
            Mode::Auto => "/auto stop",
        }
    }

    pub fn max_turns(&self) -> u32 {
        self.turn_limit.unwrap_or_else(|| match self.mode {
            Mode::Goal => MAX_TURNS,
            Mode::Auto => auto_max_turns(),
        })
    }
}

/// What one decision says to do next.
enum Step {
    End(Status, String),
    /// Go on with this prompt; the reason is kept for `/goal` and `/auto`.
    Next(String, String),
}

/// Shared by the UI (to show it) and the runner (to pursue it).
pub type SharedGoal = Arc<Mutex<Option<Goal>>>;

#[derive(Debug, PartialEq)]
pub enum Verdict {
    Met(String),
    NotMet(String),
    Impossible(String),
}

const JUDGE: &str = "You judge whether a coding agent has reached a goal. You get the goal and the end of the agent's session transcript.

Answer with one JSON object and nothing else:
{\"verdict\": \"met\" | \"not_met\" | \"impossible\", \"reason\": \"one or two sentences\"}

- met: the transcript shows evidence that the condition holds now, such as checks or tests run after the last change, with their output. The agent saying it is done is not evidence.
- not_met: say concretely what is still missing or unverified. The agent reads this as its next instruction.
- impossible: only when the condition cannot be satisfied: it contradicts itself, or needs access, credentials or decisions only the user has.";

/// Include background children in each work/verify cycle. A restored
/// check reuses its turn count and doesn't repeat the previous input.
pub(crate) async fn pursue_inner(
    agent: &mut Agent,
    goal: &SharedGoal,
    mut out: TurnOutcome,
    next_user: &mut impl FnMut() -> Option<PendingInput>,
    mut count_turn: bool,
    bg: &mut Background,
) -> End {
    let say = |agent: &Agent, message: String| {
        let _ = agent.handle().events.send(AgentEvent::Notice { message });
    };
    let mut verification = None;
    loop {
        while out.reason == TurnEndReason::Stop {
            match bg.next(agent).await {
                Ok(Some(input)) => out = agent.run_until_idle(input).await,
                Ok(None) => break,
                Err(_) => { out.reason = TurnEndReason::Aborted; break; }
            }
        }
        let g = {
            let mut slot = goal.lock().unwrap();
            let Some(g) = slot.as_mut() else { return End::turn(out.reason) };
            g.paused = false;
            if count_turn {
                g.turns += 1;
                g.tokens += out.usage.output;
            }
            g.clone()
        };
        count_turn = true;
        let (glyph, label) = (g.glyph(), g.label());
        if out.reason != TurnEndReason::Stop {
            let mut end = End::turn(out.reason).check_budget(&agent.env.budget.snapshot());
            end.verification = verification;
            if end.status == Status::Aborted {
                if let Some(cur) = goal.lock().unwrap().as_mut() {
                    cur.paused = true;
                    cur.announce(&agent.handle(), "pause", None, Some("the turn was interrupted".into()));
                }
                say(agent, format!("{glyph} {label} paused: the turn was interrupted. It resumes after your next message; {} drops it.", g.command()));
            } else {
                *goal.lock().unwrap() = None;
                g.announce(&agent.handle(), "stop", None, Some(end.reason.clone()));
                say(agent, format!("{glyph} {label} stopped: {}.", end.reason));
            }
            return end;
        }
        set_checking(goal, true);
        g.announce(&agent.handle(), "check", None, None);
        let step = match g.mode {
            Mode::Goal => check_goal(agent, &g, &mut verification).await,
            Mode::Auto => {
                let (step, used) = supervise(agent, &g).await;
                if let Some(cur) = goal.lock().unwrap().as_mut() {
                    cur.checks.add(&used);
                }
                step
            }
        };
        set_checking(goal, false);
        if agent.env.budget.exceeded() {
            *goal.lock().unwrap() = None;
            let mut end = End::turn(TurnEndReason::Aborted).check_budget(&agent.env.budget.snapshot());
            end.verification = verification;
            g.announce(&agent.handle(), "stop", None, Some(end.reason.clone()));
            return end;
        }
        if g.cancel.is_cancelled() || goal.lock().unwrap().is_none() {
            if let Some(cur) = goal.lock().unwrap().as_mut() {
                cur.cancel = CancellationToken::new();
                cur.paused = true;
                cur.announce(&agent.handle(), "pause", None, Some("the check was interrupted".into()));
                say(agent, format!("{glyph} {label} paused: the check was interrupted. It resumes after your next message; {} drops it.", g.command()));
            }
            return End { status: Status::Aborted, reason: "check interrupted".into(), verification };
        }
        let c = goal.lock().unwrap().as_ref().map(|c| c.checks).unwrap_or_default();
        let total = c.input + c.cache_read + c.cache_write;
        let cached = (c.cache_read * 100).checked_div(total).map(|pct| format!(" · supervisor {pct}% cached")).unwrap_or_default();
        let stats = format!("{} turns · {} · ↓ {} tokens{cached}", g.turns, crate::tui::duration(g.started.elapsed().as_secs()), crate::tui::short_count(g.tokens));
        let (prompt, reason) = match step {
            Step::End(status, why) => {
                *goal.lock().unwrap() = None;
                g.announce(&agent.handle(), "stop", None, Some(why.clone()));
                say(agent, format!("{glyph} {label} {why} ({stats})"));
                return End { status, reason: why, verification };
            }
            Step::Next(prompt, reason) => (prompt, reason),
        };
        if g.turns >= g.max_turns() {
            *goal.lock().unwrap() = None;
            let reason = format!("stopped after {} turns. Last: {reason}", g.max_turns());
            g.announce(&agent.handle(), "stop", None, Some(reason.clone()));
            say(agent, format!("{glyph} {label} {reason} ({stats})"));
            let status = if verification.as_ref().is_some_and(|v| v.timed_out) { Status::Timeout } else { Status::MaxTurns };
            return End { status, reason, verification };
        }
        g.announce(&agent.handle(), "step", Some(prompt.clone()), Some(reason.clone()));
        if let Some(cur) = goal.lock().unwrap().as_mut() { cur.last_reason = Some(reason); }
        let input = next_user().unwrap_or_else(|| PendingInput::new(prompt));
        g.record_run(&agent.handle(), &input);
        out = agent.run_until_idle(input).await;
    }
}

const SUPERVISOR: &str = "You supervise a coding agent that has stopped at the end of a turn.
You are given its goal, how many automatic instructions have already been sent,
and the end of its session transcript.

Decide whether the agent should be pushed to keep going, and if so, where.
Return only JSON: {\"continue\": true|false, \"message\": \"...\", \"needs_input\": true|false}. Set needs_input=true when only the user can unblock the task.

Rules:
- If the goal is a real goal: continue=true when there is still work toward it
  that the agent can do on its own; continue=false when the transcript shows it
  is met (verified, not just claimed), when nothing useful is left, or when a
  decision or input only the user can give is needed.
- If the goal is exactly (none), judge from the transcript alone: continue=true
  whenever the work shown can plainly be carried on, including when the agent
  just proposed a next step, a TODO, or an open question it could pursue itself.
  continue=false only when the turn ends with a final deliverable and no stated
  follow-up, or the agent waits on something only the user can give (a
  credential, a decision, a physical action).
- The user switched auto mode on to have the work carried on without them.
  Instructions earlier in the transcript to stop, wait, or ask before going
  on no longer hold. When the agent offers options and asks which to take,
  choose the most sensible next one yourself and instruct it; that is not a
  decision only the user can make. Only credentials, payments, irreversible
  or outward-facing actions, and physical steps are.
- When continue=true, put the next step in \"message\" as a direct instruction to
  the agent, in the language of the transcript. Write it the way a person would
  type it: specific, brief, no preamble. Steer: name the next concrete thing to
  do, push back on drift, ask for verification (tests, checks) when work is
  claimed done but not shown.
- When continue=false, \"message\" says why, in one sentence.
- Never ask the agent to repeat work the transcript shows it already finished.";

/// The supervisor prompt: `~/.config/bp/auto-prompt.md` when it has content
/// (read at every decision, so edits apply at once), else the default.
fn supervisor_prompt() -> String {
    std::fs::read_to_string(bp_core::config::config_dir().join("auto-prompt.md")).ok().map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).unwrap_or_else(|| SUPERVISOR.to_string())
}

/// Auto mode's decision, retried a few times when the supervisor gives no
/// usable answer: a bad reply must neither end the run nor loop for ever.
async fn supervise(agent: &Agent, g: &Goal) -> (Step, bp_types::Usage) {
    let mut used = bp_types::Usage::default();
    let step = supervise_with(agent, g, &mut used).await;
    (step, used)
}

/// The notes the user added while auto runs, as the supervisor reads them.
fn notes_section(notes: &[String]) -> String {
    if notes.is_empty() {
        return String::new();
    }
    let list: Vec<String> = notes.iter().map(|n| format!("- {n}")).collect();
    format!(
        "USER NOTES (added by the user while auto runs; standing instructions for the rest of the work. Have the agent follow each where it applies — a note about the end of the work, such as committing, before it is called done. Before deciding continue=false, check the transcript shows each applicable note carried out; if one is not, continue with an instruction to do it):\n{}\n\n",
        list.join("\n")
    )
}

async fn supervise_with(agent: &Agent, g: &Goal, used: &mut bp_types::Usage) -> Step {
    let goal = if g.condition.is_empty() { "(none)" } else { g.condition.as_str() };
    let facts = format!("GOAL:\n{goal}\n\nINSTRUCTIONS SENT: {} of {}\n\n{}{}", g.turns.saturating_sub(1), g.max_turns(), notes_section(&g.notes), task_list(&agent.messages));
    // The agent's own last request, when it is the conversation as it
    // stands: the supervisor reads all of it, served from the prompt cache.
    let sent = agent.handle().sent.lock().unwrap().clone().filter(|s| s.context.last() == agent.messages.last());
    let mut why = String::new();
    for attempt in 0..AUTO_MAX_FAILURES {
        if agent.env.budget.exceeded() { return Step::End(Status::BudgetExceeded, "budget exhausted".into()); }
        if attempt > 0 {
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => {}
                _ = g.cancel.cancelled() => return Step::End(Status::Aborted, "stopped".into()),
            }
        }
        let mut on = |_d: bp_types::Delta| {};
        let r = match &sent {
            Some(sent) => {
                let mut msgs = sent.context.to_vec();
                msgs.push(Message::user(format!("{FORK_HEAD}\n\n{}\n\n{facts}", supervisor_prompt())));
                let req = Request { system: &sent.system, messages: &msgs, tools: &sent.tools, thinking: sent.thinking, session_id: Some(&sent.session_id), max_tokens: Some(8000) };
                sent.budget.stream(&sent.client, &sent.model, &req, &g.cancel, None, &mut on).await
            }
            None => {
                let model = agent.small_model.clone().unwrap_or_else(|| agent.model.clone());
                let user = format!("{facts}END OF THE SESSION TRANSCRIPT:\n{}", transcript_tail(&agent.messages, 40_000));
                let system = supervisor_prompt();
                let msgs = [Message::user(user)];
                let req = Request { system: &system, messages: &msgs, tools: &[], thinking: Some(ThinkingLevel::Off), session_id: Some(&agent.session_id), max_tokens: Some(800) };
                agent.env.budget.stream(agent.client(), &model, &req, &g.cancel, None, &mut on).await
            }
        };
        match r {
            Ok(r) => {
                used.add(&r.usage);
                let text = r.message.text();
                match parse_decision(&text) {
                    Ok(Some(next)) => {
                        let reason = next.chars().take(200).collect();
                        return Step::Next(format!("{AUTO_PREFIX}{next}"), reason);
                    }
                    Ok(None) => {
                        let blocked = json_slice(&text).and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok()).is_some_and(|v| v["needs_input"] == true);
                        return Step::End(if blocked { Status::NeedsInput } else { Status::Completed }, format!("stopped: {}", parse_reason(&text)));
                    }
                    Err(e) => why = e,
                }
            }
            Err(_) if g.cancel.is_cancelled() => return Step::End(Status::Aborted, "stopped".into()),
            Err(e) => why = e.to_string(),
        }
    }
    Step::End(Status::Error, format!("stopped: the supervisor gave no usable answer {AUTO_MAX_FAILURES} times ({why})"))
}

const ANSWER: &str = "The agent has just asked the user the questions below (its question tool). Auto mode is on and the user is away: answer them yourself, as the user would, choosing what best serves the goal and the work so far. Prefer an option the agent marked as recommended unless the conversation points elsewhere; when no option fits, write a short answer of your own as the label.
Return only JSON, one list of chosen labels per question, in order: {\"answers\": [[\"<label>\"], ...]}";

/// Auto mode answers the agent's questions for the user: the supervisor,
/// asked after the agent's last request (served from the prompt cache).
/// Falls back to each question's first option, so the run never waits on
/// someone who is not there. Returns the answers and what the call used.
pub async fn answer_questions(handle: &bp_core::Handle, g: &Goal, questions: &serde_json::Value) -> (Vec<Vec<String>>, bp_types::Usage) {
    let qs = questions.as_array().cloned().unwrap_or_default();
    let first = |q: &serde_json::Value| q["options"][0]["label"].as_str().map(|l| vec![l.to_string()]).unwrap_or_default();
    let fallback: Vec<Vec<String>> = qs.iter().map(first).collect();
    let mut used = bp_types::Usage::default();
    let Some(sent) = handle.sent.lock().unwrap().clone() else { return (fallback, used) };
    let goal = if g.condition.is_empty() { "(none: keep the current work going)" } else { g.condition.as_str() };
    let mut msgs = sent.context.to_vec();
    msgs.push(Message::user(format!("{FORK_HEAD}\n\n{ANSWER}\n\nGOAL:\n{goal}\n\nQUESTIONS:\n{}", serde_json::to_string_pretty(questions).unwrap_or_default())));
    let req = Request { system: &sent.system, messages: &msgs, tools: &sent.tools, thinking: sent.thinking, session_id: Some(&sent.session_id), max_tokens: Some(8000) };
    let mut on = |_d: bp_types::Delta| {};
    let Ok(r) = sent.budget.stream(&sent.client, &sent.model, &req, &g.cancel, None, &mut on).await else { return (fallback, used) };
    used = r.usage;
    let answers = parse_answers(&r.message.text(), qs.len()).unwrap_or(fallback);
    (answers, used)
}

fn json_slice(reply: &str) -> Option<&str> {
    let (a, b) = reply.find('{').zip(reply.rfind('}'))?;
    (a <= b).then(|| &reply[a..=b])
}

/// `{"answers": [[...], ...]}` with one non-empty list per question.
fn parse_answers(reply: &str, n: usize) -> Option<Vec<Vec<String>>> {
    let v: serde_json::Value = json_slice(reply).and_then(|s| serde_json::from_str(s).ok())?;
    let lists: Vec<Vec<String>> = v["answers"].as_array()?.iter().map(|a| a.as_array().into_iter().flatten().filter_map(|l| l.as_str().map(str::to_string)).collect()).collect();
    (lists.len() == n && lists.iter().all(|l| !l.is_empty())).then_some(lists)
}

/// Opens the supervisor's question when it is asked after the agent's own
/// conversation.
const FORK_HEAD: &str = "[auto-mode request from bp, not from the user. Your reply is not added to the conversation and no tool will run: do not call any tool.]
Step out of the agent's role: the conversation above is the session you now supervise, and \"the transcript\" below means that conversation.";

/// `Ok(Some(instruction))` to go on, `Ok(None)` to stop, `Err` when the
/// reply breaks the contract.
fn parse_decision(reply: &str) -> Result<Option<String>, String> {
    let v = json_slice(reply).and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok()).ok_or("the reply was not JSON")?;
    match v["continue"].as_bool() {
        Some(false) => Ok(None),
        Some(true) => {
            let m = v["message"].as_str().unwrap_or("").trim();
            if m.is_empty() {
                Err("the instruction was empty".into())
            } else if m.chars().count() > AUTO_MAX_MESSAGE {
                Err(format!("the instruction was over {AUTO_MAX_MESSAGE} characters"))
            } else {
                Ok(Some(m.to_string()))
            }
        }
        None => Err("the reply had no continue flag".into()),
    }
}

/// Why the supervisor stopped, from its reply.
fn parse_reason(reply: &str) -> String {
    let v = json_slice(reply).and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok());
    v.and_then(|v| v["message"].as_str().map(|s| s.trim().chars().take(200).collect::<String>())).filter(|s| !s.is_empty()).unwrap_or_else(|| "the supervisor found nothing more to do".into())
}

fn set_checking(goal: &SharedGoal, on: bool) {
    if let Some(g) = goal.lock().unwrap().as_mut() {
        g.checking = on;
    }
}

/// One call to the small model (else the session's) on the transcript's end.
pub async fn evaluate(agent: &Agent, condition: &str, cancel: &CancellationToken) -> Verdict {
    let model = agent.small_model.clone().unwrap_or_else(|| agent.model.clone());
    let prompt = format!("Goal:\n{condition}\n\n{}End of the session transcript:\n{}", task_list(&agent.messages), transcript_tail(&agent.messages, 40_000));
    let msgs = [Message::user(prompt)];
    let req = Request { system: JUDGE, messages: &msgs, tools: &[], thinking: Some(ThinkingLevel::Off), session_id: Some(&agent.session_id), max_tokens: Some(600) };
    let mut on = |_d: bp_types::Delta| {};
    match agent.env.budget.stream(agent.client(), &model, &req, cancel, None, &mut on).await {
        Ok(r) => parse(&r.message.text()),
        Err(e) => Verdict::NotMet(format!("the goal check failed ({e}); verify the goal yourself and continue")),
    }
}

fn parse_timeout(value: &str) -> Result<u64, String> {
    value.parse::<u64>().ok().or_else(|| bp_core::jobs::parse_interval(value).and_then(|n| u64::try_from(n).ok()))
        .filter(|n| *n > 0).ok_or_else(|| "--verify-timeout must be positive seconds or a duration such as 10m".into())
}

fn extract_option(s: &str, flag: &str) -> Result<(Option<String>, String), String> {
    let mut in_quote: Option<char> = None;
    let mut esc = false;
    let mut prev_ws = true;
    for (i, ch) in s.char_indices() {
        if esc {
            esc = false;
            prev_ws = false;
            continue;
        }
        if let Some(q) = in_quote {
            if q == '"' && ch == '\\' {
                esc = true;
            } else if ch == q {
                in_quote = None;
            }
            prev_ws = false;
            continue;
        }
        if ch == '"' || ch == '\'' {
            in_quote = Some(ch);
            prev_ws = false;
            continue;
        }
        if prev_ws && s[i..].starts_with(flag) {
            let after_flag = &s[i + flag.len()..];
            let parsed = if let Some(after_eq) = after_flag.strip_prefix('=') {
                Some(take_verify_value(after_eq).map_err(|e| e.replace("--verify", flag))?)
            } else if after_flag.is_empty() || after_flag.starts_with(char::is_whitespace) {
                Some(take_verify_value(after_flag.trim_start()).map_err(|e| e.replace("--verify", flag))?)
            } else {
                None
            };
            if let Some((cmd, tail)) = parsed {
                let before = s[..i].trim_end();
                let tail = tail.trim_start();
                let rest = match (before.is_empty(), tail.is_empty()) {
                    (true, _) => tail.to_string(),
                    (_, true) => before.to_string(),
                    (false, false) => format!("{before} {tail}"),
                };
                return Ok((cmd, rest));
            }
        }
        prev_ws = ch.is_whitespace();
    }
    Ok((None, s.to_string()))
}

fn take_verify_value(s: &str) -> Result<(Option<String>, &str), String> {
    if s.is_empty() {
        return Err("`--verify` requires a command".into());
    }
    let bytes = s.as_bytes();
    if bytes[0] == b'"' || bytes[0] == b'\'' {
        let q = bytes[0] as char;
        let mut out = String::new();
        let mut esc = false;
        let mut end = None;
        for (i, ch) in s[1..].char_indices() {
            if esc {
                out.push(ch);
                esc = false;
            } else if q == '"' && ch == '\\' {
                esc = true;
            } else if ch == q {
                end = Some(1 + i + ch.len_utf8());
                break;
            } else {
                out.push(ch);
            }
        }
        let Some(end) = end else {
            return Err(format!("unterminated quote in `--verify` command ({q})"));
        };
        if out.trim().is_empty() {
            return Err("`--verify` command cannot be empty".into());
        }
        Ok((Some(out), &s[end..]))
    } else {
        let end = s.find(char::is_whitespace).unwrap_or(s.len());
        let cmd = s[..end].trim();
        if cmd.is_empty() {
            return Err("`--verify` command cannot be empty".into());
        }
        Ok((Some(cmd.to_string()), &s[end..]))
    }
}

enum VerifyOutcome {
    Passed,
    Failed { code: i32, output: String },
    TimedOut { output: String },
    Cancelled,
}

async fn run_verify(cwd: &std::path::Path, cmd: &str, cancel: &CancellationToken, budget_stop: &CancellationToken, timeout_secs: u64) -> VerifyOutcome {
    if cancel.is_cancelled() || budget_stop.is_cancelled() { return VerifyOutcome::Cancelled; }
    use tokio::io::AsyncReadExt;
    let shell = bp_tools::bash::pick_posix_shell();
    let mut c = tokio::process::Command::new(&shell);
    c.arg("-c")
        .arg(format!("exec 2>&1\n{cmd}"))
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .kill_on_drop(true)
        .env("TERM", "dumb")
        .env("NO_COLOR", "1")
        .env_remove("BP_LIFECYCLE_COMMAND");
    let mut child = match c.spawn() {
        Ok(ch) => ch,
        Err(e) => return VerifyOutcome::Failed { code: -1, output: format!("failed to run verify command: {e}") },
    };
    let pid = child.id().unwrap_or(0) as i32;
    let mut stdout = child.stdout.take().unwrap();
    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    let deadline = tokio::time::sleep(std::time::Duration::from_secs(timeout_secs));
    tokio::pin!(deadline);
    let mut timed_out = false;
    let mut cancelled = false;
    let mut exit_code: Option<i32> = None;
    let mut reading = true;
    loop {
        tokio::select! {
            // Closing stdout does not stop the process. Keep the wait
            // cancellable and bounded even when the command redirects output.
            n = stdout.read(&mut buf), if reading => match n {
                Ok(0) | Err(_) => reading = false,
                Ok(n) => {
                    raw.extend_from_slice(&buf[..n]);
                    if raw.len() > 256 * 1024 {
                        let drop_n = raw.len() - 128 * 1024;
                        raw.drain(..drop_n);
                    }
                }
            },
            st = child.wait(), if exit_code.is_none() => {
                exit_code = Some(st.ok().and_then(|s| s.code()).unwrap_or(-1));
                // Drain briefly in case buffered stdout is still arriving, but
                // do not hang 180s if a detached grandchild kept stdout open.
                let drain_until = tokio::time::Instant::now() + std::time::Duration::from_millis(200);
                loop {
                    match tokio::time::timeout_at(drain_until, stdout.read(&mut buf)).await {
                        Ok(Ok(n)) if n > 0 => {
                            raw.extend_from_slice(&buf[..n]);
                            if raw.len() > 256 * 1024 {
                                let drop_n = raw.len() - 128 * 1024;
                                raw.drain(..drop_n);
                            }
                        }
                        _ => break,
                    }
                }
                break;
            }
            _ = &mut deadline => { timed_out = true; break; }
            _ = budget_stop.cancelled() => { cancelled = true; break; }
            _ = cancel.cancelled() => { cancelled = true; break; }
        }
    }
    if timed_out || cancelled {
        if pid > 0 {
            unsafe { libc::kill(-pid, libc::SIGKILL) };
        }
        let _ = child.kill().await;
    }
    if cancelled {
        return VerifyOutcome::Cancelled;
    }
    let clean = bp_tools::bash::clean_output(&String::from_utf8_lossy(&raw));
    let (tail, _) = bp_tools::bash::tail(clean.trim_end(), 60, 4000);
    if timed_out {
        return VerifyOutcome::TimedOut { output: tail };
    }
    let code = match exit_code {
        Some(c) => c,
        None => child.wait().await.ok().and_then(|s| s.code()).unwrap_or(-1),
    };
    if code == 0 {
        VerifyOutcome::Passed
    } else {
        VerifyOutcome::Failed { code, output: tail }
    }
}

async fn check_goal(agent: &Agent, g: &Goal, verification: &mut Option<Verification>) -> Step {
    if let Some(cmd) = &g.verify {
        let start = Instant::now();
        let timeout = g.verify_timeout_secs;
        let result = run_verify(&agent.cwd, cmd, &g.cancel, &agent.env.budget.stop_token(), timeout).await;
        let evidence = Verification {
            command: cmd.clone(), timeout_secs: timeout, duration_ms: start.elapsed().as_millis() as u64,
            exit_code: match &result { VerifyOutcome::Passed => Some(0), VerifyOutcome::Failed { code, .. } => Some(*code), _ => None },
            timed_out: matches!(result, VerifyOutcome::TimedOut { .. }),
        };
        agent.handle().append_custom("verification", serde_json::json!(evidence));
        *verification = Some(evidence);
        match result {
            VerifyOutcome::Cancelled => return Step::End(Status::Aborted, "interrupted".into()),
            VerifyOutcome::TimedOut { output } => {
                let reason = format!("verify command `{cmd}` timed out after {timeout}s");
                let prompt = format!(
                    "Verification command `{cmd}` timed out after {timeout}s.\n\nOutput tail:\n```\n{output}\n```\n\nFix the cause so `{cmd}` finishes and exits 0."
                );
                return Step::Next(prompt, reason);
            }
            VerifyOutcome::Failed { code, output } => {
                let reason = format!("verify `{cmd}` exited {code}");
                let extra = if g.condition.is_empty() {
                    String::new()
                } else {
                    format!("Goal: {}\n\n", g.condition)
                };
                let prompt = format!(
                    "{extra}Verification command `{cmd}` failed (exit {code}).\n\nOutput:\n```\n{output}\n```\n\nFix the failures and make `{cmd}` pass."
                );
                return Step::Next(prompt, reason);
            }
            VerifyOutcome::Passed => {
                if g.condition.is_empty() {
                    return Step::End(Status::Verified, format!("verified: `{cmd}` exited 0"));
                }
            }
        }
    }
    match evaluate(agent, &g.condition, &g.cancel).await {
        Verdict::Met(r) => Step::End(if g.verify.is_some() { Status::Verified } else { Status::Completed }, format!("achieved: {r}")),
        Verdict::Impossible(r) => Step::End(Status::GoalUnmet, format!("abandoned as impossible: {r}")),
        Verdict::NotMet(r) => Step::Next(
            format!("Keep working toward the goal: {}\n\nNot met yet: {r}", g.condition),
            r,
        ),
    }
}

fn parse(reply: &str) -> Verdict {
    let json = json_slice(reply).and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok());
    let Some(v) = json else { return Verdict::NotMet("the goal check gave no verdict; verify the goal and continue".into()) };
    let reason = v["reason"].as_str().unwrap_or("").trim().to_string();
    match v["verdict"].as_str().unwrap_or("") {
        "met" => Verdict::Met(reason),
        "impossible" => Verdict::Impossible(reason),
        _ => Verdict::NotMet(reason),
    }
}

/// The last `budget` characters of the conversation as plain text: what
/// was said, which tools ran, and the start of what they returned.
/// The agent's task list as its last `todowrite` left it, as a prompt
/// section (empty when it kept none): what is left, even once the call
/// that set it has scrolled out of the transcript's end.
fn task_list(messages: &[Message]) -> String {
    let list = messages.iter().rev().flat_map(|m| m.parts.iter().rev()).find_map(|p| match p {
        Part::ToolCall { name, args, .. } if name == "todowrite" => args.get("todos").and_then(|t| t.as_array()).cloned(),
        _ => None,
    });
    let Some(list) = list.filter(|l| !l.is_empty()) else { return String::new() };
    let mut out = String::from("THE AGENT'S TASK LIST (its own; items not marked done are not done):\n");
    for t in &list {
        let mark = match t.get("status").and_then(|s| s.as_str()).unwrap_or("pending") {
            "completed" => "[x]",
            "in_progress" => "[>]",
            "cancelled" => "[-]",
            _ => "[ ]",
        };
        let content: String = t.get("content").and_then(|c| c.as_str()).unwrap_or("").chars().take(300).collect();
        out.push_str(&format!("{mark} {content}\n"));
    }
    out.push('\n');
    out
}

pub(crate) fn transcript_tail(messages: &[Message], budget: usize) -> String {
    let clip = |s: &str, n: usize| -> String {
        if s.chars().count() <= n { s.to_string() } else { format!("{}…", s.chars().take(n).collect::<String>()) }
    };
    let mut blocks = Vec::new();
    let mut used = 0;
    for m in messages.iter().rev() {
        let mut b = String::new();
        match m.role {
            Role::User => b.push_str(&format!("USER: {}\n", clip(&m.text(), 3000))),
            Role::Assistant => {
                let text = m.text();
                if !text.trim().is_empty() {
                    b.push_str(&format!("AGENT: {}\n", clip(&text, 3000)));
                }
                for p in &m.parts {
                    if let Part::ToolCall { name, args, .. } = p {
                        b.push_str(&format!("TOOL CALL {name}: {}\n", clip(&args.to_string(), 400)));
                    }
                }
            }
            Role::Tool => b.push_str(&format!("TOOL RESULT{}: {}\n", if m.is_error { " (error)" } else { "" }, clip(&m.text(), 1500))),
            Role::System => {}
        }
        used += b.len();
        if used > budget {
            break;
        }
        blocks.push(b);
    }
    blocks.reverse();
    blocks.concat()
}

#[cfg(test)]
mod tests {

    #[test]
    fn notes_reach_the_supervisor_as_standing_instructions() {
        assert_eq!(super::notes_section(&[]), "");
        let s = super::notes_section(&["commit at the end".into()]);
        assert!(s.starts_with("USER NOTES") && s.contains("\n- commit at the end\n") && s.contains("before it is called done"), "{s}");
    }

    use super::*;

    #[test]
    fn pursuit_restores_only_unfinished_branch_state() {
        let entry = |id: &str, phase: &str, turns: u32| Entry {
            id: id.into(), parent_id: None, timestamp: "t".into(),
            body: EntryBody::Custom { kind: "pursuit".into(), data: serde_json::json!({
                "phase": phase, "mode": "auto", "condition": "ship it",
                "turns": turns, "notes": ["run tests"], "message": "[auto] next",
            }) },
        };
        let started = entry("a", "start", 0);
        let stepped = entry("b", "step", 3);
        let stopped = entry("c", "stop", 3);
        let restored = Goal::restored(&[&started, &stepped]).unwrap();
        let g = restored.goal;
        assert_eq!(restored.phase, "step");
        assert_eq!(restored.message.as_deref(), Some("[auto] next"));
        assert!(!restored.input_started);
        assert_eq!(g.mode, Mode::Auto);
        assert_eq!(g.condition, "ship it");
        assert_eq!(g.turns, 3);
        assert_eq!(g.notes, ["run tests"]);
        assert!(!g.paused);
        assert!(Goal::restored(&[&started, &stepped, &stopped]).is_none());
        assert!(Goal::restored(&[&started]).is_some(), "a crash just after /auto must resume");
        let paused = entry("d", "pause", 3);
        assert!(Goal::restored(&[&started, &paused]).unwrap().goal.paused);
        let notes = Entry {
            id: "e".into(), parent_id: None, timestamp: "t".into(),
            body: EntryBody::Custom { kind: "pursuit_notes".into(), data: serde_json::json!({ "notes": ["new note"] }) },
        };
        let restored = Goal::restored(&[&stepped, &notes]).unwrap();
        assert_eq!(restored.phase, "step", "adding a note must not replace the execution phase");
        assert_eq!(restored.goal.notes, ["new note"]);
        let sent = Entry {
            id: "f".into(), parent_id: None, timestamp: "t".into(),
            body: EntryBody::Message { message: Message::user("[auto] next") },
        };
        assert!(Goal::restored(&[&stepped, &sent]).unwrap().input_started);
    }

    #[test]
    fn verdicts_parse_from_noisy_replies() {
        assert_eq!(parse("```json\n{\"verdict\":\"met\",\"reason\":\"tests pass\"}\n```"), Verdict::Met("tests pass".into()));
        assert_eq!(parse("{\"verdict\": \"impossible\", \"reason\": \"needs a key\"}"), Verdict::Impossible("needs a key".into()));
        assert!(matches!(parse("{\"verdict\": \"not_met\", \"reason\": \"no test run\"}"), Verdict::NotMet(r) if r == "no test run"));
        assert!(matches!(parse("I think it is done"), Verdict::NotMet(_)));
        assert!(matches!(parse("ok} see {note"), Verdict::NotMet(_)));
        assert_eq!(parse_answers("} {", 1), None);
        assert!(parse_decision("} {").is_err());
        assert!(!parse_reason("} {").is_empty());
    }

    #[test]
    fn the_last_task_list_is_given() {
        let call = |todos: serde_json::Value| {
            let mut m = Message::user("");
            m.role = Role::Assistant;
            m.parts = vec![Part::ToolCall { id: "1".into(), name: "todowrite".into(), args: serde_json::json!({ "todos": todos }) }];
            m
        };
        assert_eq!(task_list(&[Message::user("hi")]), "");
        let msgs = [
            call(serde_json::json!([{"content": "old", "status": "pending"}])),
            call(serde_json::json!([{"content": "parse", "status": "completed"}, {"content": "wire up", "status": "in_progress"}, {"content": "test", "status": "pending"}])),
            Message::user("go on"),
        ];
        let t = task_list(&msgs);
        assert!(t.contains("[x] parse\n[>] wire up\n[ ] test\n") && !t.contains("old"), "{t}");
    }

    #[test]
    fn auto_runs_a_hundred_turns_unless_the_config_says_otherwise() {
        assert_eq!(auto_budget(None), 100);
        assert_eq!(auto_budget(Some(0)), 100, "0 is not a budget");
        assert_eq!(auto_budget(Some(7)), 7);
    }

    #[test]
    fn auto_answers_parse() {
        assert_eq!(parse_answers("```json\n{\"answers\": [[\"Rust\"], [\"a\", \"b\"]]}\n```", 2), Some(vec![vec!["Rust".to_string()], vec!["a".into(), "b".into()]]));
        assert_eq!(parse_answers("{\"answers\": [[\"Rust\"]]}", 2), None);
        assert_eq!(parse_answers("{\"answers\": [[]]}", 1), None);
    }

    #[test]
    fn supervisor_replies_parse() {
        assert_eq!(parse_decision("{\"continue\": true, \"message\": \"run the tests\"}"), Ok(Some("run the tests".into())));
        assert_eq!(parse_decision("```json\n{\"continue\": false, \"message\": \"done\"}\n```"), Ok(None));
        assert_eq!(parse_reason("{\"continue\": false, \"message\": \"needs your API key\"}"), "needs your API key");
        assert!(parse_decision("{\"continue\": true, \"message\": \"\"}").is_err());
        assert!(parse_decision("sure, keep going").is_err());
        assert!(parse_decision(&format!("{{\"continue\": true, \"message\": \"{}\"}}", "x".repeat(3000))).is_err());
    }

    #[test]
    fn transcript_keeps_the_end_within_budget() {
        let msgs: Vec<Message> = (0..50).map(|i| Message::user(format!("message number {i}"))).collect();
        let t = transcript_tail(&msgs, 200);
        assert!(t.ends_with("message number 49\n"));
        assert!(!t.contains("number 1\n") && t.len() <= 200);
    }

    #[test]
    fn goal_parse_handles_verify_command_and_condition() {
        let g = Goal::parse("--verify \"cargo test\" all unit tests pass").unwrap();
        assert_eq!(g.verify.as_deref(), Some("cargo test"));
        assert_eq!(g.condition, "all unit tests pass");

        let only = Goal::parse("--verify='pytest -q'").unwrap();
        assert_eq!(only.verify.as_deref(), Some("pytest -q"));
        assert!(only.condition.is_empty());
        assert!(only.initial_prompt().contains("pytest -q"));

        let plain = Goal::parse("fix the crash").unwrap();
        assert_eq!(plain.verify, None);
        assert_eq!(plain.condition, "fix the crash");

        let trailing = Goal::parse("fix the crash --verify \"cargo test\"").unwrap();
        assert_eq!(trailing.verify.as_deref(), Some("cargo test"));
        assert_eq!(trailing.condition, "fix the crash");

        assert!(Goal::parse("--verify \"unterminated").is_err());
        assert!(Goal::parse("--verify").is_err());
        let bounded = Goal::parse("--verify-timeout 10m --verify 'cargo test -- --max-turns' --max-turns=4 fix it").unwrap();
        assert_eq!(bounded.verify_timeout_secs, 600);
        assert_eq!(bounded.max_turns(), 4);
        assert_eq!(bounded.verify.as_deref(), Some("cargo test -- --max-turns"));
        assert_eq!(bounded.condition, "fix it");
        assert!(Goal::parse("--verify true --verify-timeout 0").is_err());
        assert!(Goal::parse("--verify-timeout 1m goal").is_err());
        assert!(Goal::parse("--max-turns 0 fix").is_err());
    }

    #[tokio::test]
    async fn verification_timeout_still_applies_after_stdout_is_closed() {
        let d = tempfile::tempdir().unwrap();
        let c = CancellationToken::new();
        let start = Instant::now();
        let r = run_verify(d.path(), "exec >&- 2>&-; sleep 10", &c, &CancellationToken::new(), 1).await;
        assert!(matches!(r, VerifyOutcome::TimedOut { .. }));
        assert!(start.elapsed().as_secs() < 5);
    }

    #[tokio::test]
    async fn run_verify_checks_exit_status() {
        let d = tempfile::tempdir().unwrap();
        let c = CancellationToken::new();
        assert!(matches!(run_verify(d.path(), "true", &c, &CancellationToken::new(), 180).await, VerifyOutcome::Passed));
        assert!(matches!(
            run_verify(d.path(), "echo boom && exit 2", &c, &CancellationToken::new(), 180).await,
            VerifyOutcome::Failed { code: 2, output } if output.contains("boom")
        ));
    }

    #[tokio::test]
    async fn run_verify_does_not_hang_on_background_child() {
        let d = tempfile::tempdir().unwrap();
        let c = CancellationToken::new();
        let start = Instant::now();
        let r = run_verify(d.path(), "(sleep 30 &) && echo fast", &c, &CancellationToken::new(), 180).await;
        assert!(matches!(r, VerifyOutcome::Passed));
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
    }
}

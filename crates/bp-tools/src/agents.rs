//! todowrite, task (sub-agents) and question — the tools that reach beyond
//! one tool call: session state, child agents, the user.

use async_trait::async_trait;
use bp_core::tool::{arg_bool, arg_opt_str, arg_str};
use bp_core::{Tool, ToolCtx, ToolOutput};
use bp_types::{AgentEvent, SessionState};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::{broadcast, oneshot};

pub const TITLE_PROMPT: &str = include_str!("../prompts/title.txt");
pub const EXPLORE_PROMPT: &str = include_str!("../prompts/explore.txt");

pub const EXPLORE_DESCRIPTION: &str = "Fast agent specialized for exploring codebases. Use this when you need to quickly find files by patterns (eg. \"src/components/**/*.tsx\"), search code for keywords (eg. \"API endpoints\"), or answer questions about the codebase (eg. \"how do API endpoints work?\"). When calling this agent, specify the desired thoroughness level: \"quick\" for basic searches, \"medium\" for moderate exploration, or \"very thorough\" for comprehensive analysis across multiple locations and naming conventions.";
/// The oracle's system prompt: a second opinion, read-only, independent.
pub const ORACLE_PROMPT: &str = "You are the oracle: a senior engineer whom another coding agent, working with a user, asks for a second opinion. You are read-only: you can read and search files, run commands that change nothing, and search the web; you change nothing.

You get the agent's question and the end of its conversation. Think it through on your own — do not simply agree with the agent, and check its claims against the code. Answer directly: the diagnosis or recommendation first, then the evidence (file:line, quotes, sources), then the risks or alternatives worth weighing. If the question rests on a wrong premise, say so. Be concise; the agent acts on what you say.";

/// The `oracle` agent type as offered (`model`: who answers).
pub fn oracle_description(model: &str) -> String {
    format!("A second opinion from {model}, a stronger model than you, read-only (it reads and searches files and searches the web). Ask it when you are stuck on a hard bug, before a design decision that is costly to undo, or to review a plan or a finished change. Put the question and what you have tried in the prompt; it also sees the end of your conversation. It is slower and costs more than you: ask sparingly, with run_in_background false when you need the answer to go on.")
}

pub const FORK_DESCRIPTION: &str = "A fork of yourself: it starts from your whole conversation so far (read from the prompt cache, so cheaply), and knows everything you know — the research done, the user's conventions, the plan. Use it once the work is understood, to split it into parallel parts with different responsibilities (one implements a part, one writes the tests, one reviews), giving each only its part in the prompt: no background to repeat. Several forks started together share that prefix. It has your tools except task, question and todowrite. Each of its steps re-reads your whole context, so for long, independent searches prefer explore.";
pub const GENERAL_DESCRIPTION: &str = "General-purpose agent for researching complex questions and executing multi-step tasks. Use this agent to execute multiple units of work in parallel.";

/// The session's todo list, owned by todowrite.
#[derive(Default)]
pub struct Todos {
    pub items: Mutex<Vec<Value>>,
}

pub struct TodoTool {
    pub todos: Arc<Todos>,
}

#[async_trait]
impl Tool for TodoTool {
    fn name(&self) -> &str {
        "todowrite"
    }
    fn description(&self) -> String {
        include_str!("../desc/todowrite.txt").to_string()
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "todos": {
                    "type": "array",
                    "description": "The updated todo list",
                    "items": {
                        "type": "object",
                        "properties": {
                            "content": {"type": "string", "description": "Brief description of the task"},
                            "status": {"type": "string", "enum": ["pending", "in_progress", "completed", "cancelled"], "description": "Current status of the task"},
                            "priority": {"type": "string", "enum": ["high", "medium", "low"], "description": "Priority level of the task"}
                        },
                        "required": ["content", "status", "priority"]
                    }
                }
            },
            "required": ["todos"]
        })
    }
    async fn execute(&self, args: Value, _ctx: &ToolCtx) -> ToolOutput {
        let Some(list) = args.get("todos").and_then(Value::as_array) else {
            return ToolOutput::err("`todos` must be an array");
        };
        *self.todos.items.lock().unwrap() = list.clone();
        let open = list.iter().filter(|t| t.get("status").and_then(Value::as_str) != Some("completed")).count();
        let mut o = ToolOutput::ok(serde_json::to_string_pretty(list).unwrap_or_default());
        o.metadata = json!({"open": open, "todos": list});
        o
    }
}

/// What a child agent ended with.
#[derive(Debug, Clone)]
pub struct ChildOutcome {
    pub session: String,
    pub text: String,
    pub tokens: u64,
    /// Cut short by its step limit.
    pub incomplete: bool,
}

/// What a running child reports, for the live panel and steering.
pub enum Progress {
    Started { session: String, handle: bp_core::Handle },
    Worktree(crate::fleet::Worktree),
    /// What it is doing now, in a few words.
    Activity(String),
    Tokens(u64),
}

/// What the task tool needs from the app: run a child agent.
#[async_trait]
pub trait Subagents: Send + Sync {
    /// Run `prompt` in a child session of `parent_session` (or continue
    /// session `resume`), reporting progress as it goes.
    #[allow(clippy::too_many_arguments)]
    async fn run(
        &self,
        kind: &str,
        prompt: &str,
        resume: Option<&str>,
        parent_session: &str,
        isolation: Option<Isolation>,
        cancel: tokio_util::sync::CancellationToken,
        progress: Arc<dyn Fn(Progress) + Send + Sync>,
    ) -> Result<ChildOutcome, String>;
    /// `(name, description)` of the agent types on offer.
    fn kinds(&self) -> Vec<(String, String)>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Isolation {
    Shared,
    Worktree,
}

pub struct TaskTool {
    pub agents: Arc<dyn Subagents>,
    pub fleet: Arc<crate::fleet::Fleet>,
}

#[async_trait]
impl Tool for TaskTool {
    fn name(&self) -> &str {
        "task"
    }
    fn description(&self) -> String {
        let list: Vec<String> = self.agents.kinds().into_iter().map(|(n, d)| format!("- {n}: {d}")).collect();
        format!("{}\nAvailable agent types and the tools they have access to:\n{}", include_str!("../desc/task.txt").trim_end(), list.join("\n"))
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "description": {"type": "string", "description": "A short (3-5 words) description of the task"},
                "prompt": {"type": "string", "description": "The task for the agent to perform"},
                "subagent_type": {"type": "string", "description": "The type of specialized agent to use for this task"},
                "isolation": {"type": "string", "enum": ["shared", "worktree"], "description": "Use worktree for independent parallel edits from Git HEAD. No uncommitted parent files, no automatic merge. Default shared unless the session or agent requires worktree. Omit when resuming."},
                "task_id": {"type": "string", "description": "Only to continue an earlier agent: its id (a3) or session. A finished one resumes its session with this prompt; a running one receives the prompt as a message mid-run."},
                "run_in_background": {"type": "boolean", "description": "Default true: returns at once and you are notified when it finishes. false waits for the answer, for a result you need before anything else."}
            },
            "required": ["description", "prompt", "subagent_type"]
        })
    }
    fn parallel_safe(&self) -> bool {
        // Several agents at once is the point of the tool.
        true
    }
    async fn execute(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let (prompt, kind) = match (arg_str(&args, "prompt"), arg_str(&args, "subagent_type")) {
            (Ok(p), Ok(k)) => (p.to_string(), k.to_string()),
            (Err(e), _) | (_, Err(e)) => return ToolOutput::err(e),
        };
        let description = arg_opt_str(&args, "description").unwrap_or("task").to_string();
        let task_id = arg_opt_str(&args, "task_id").filter(|t| !t.is_empty());
        let isolation = match args.get("isolation") {
            Some(v) => match serde_json::from_value(v.clone()) {
                Ok(i) => Some(i),
                Err(_) => return ToolOutput::err("isolation must be shared or worktree"),
            },
            None => None,
        };
        // A running agent takes the prompt as a message.
        if let Some(id) = task_id {
            if self.fleet.views().iter().any(|r| (r.id == id || r.session.as_deref() == Some(id)) && !r.status.finished()) {
                if isolation.is_some() {
                    return ToolOutput::err("omit isolation when messaging a running agent");
                }
                return match self.fleet.steer(id, &prompt) {
                    Ok(()) => ToolOutput::ok(format!("Message delivered to running agent {id}. Its result will be reported when it finishes.")),
                    Err(e) => ToolOutput::err(e),
                };
            }
        }
        if !self.agents.kinds().iter().any(|(n, _)| *n == kind) {
            return ToolOutput::err(format!("Unknown agent type `{kind}`. Available: {}", self.agents.kinds().into_iter().map(|(n, _)| n).collect::<Vec<_>>().join(", ")));
        }
        let resume = task_id.map(|t| self.fleet.session_of(t).unwrap_or_else(|| t.to_string()));
        let background = arg_bool(&args, "run_in_background").unwrap_or(true);
        match self.fleet.launch(self.agents.clone(), &kind, &description, &prompt, resume, &ctx.session_id, isolation, background, ctx.cancel.clone(), ctx.steered.clone()).await {
            crate::fleet::Launched::Background(id) => {
                let mut o = ToolOutput::ok(format!(
                    "Agent {id} ({kind}) started in the background. You will be notified when it finishes; do NOT poll or wait for it. Continue with work that does not depend on it, or end your turn if there is none. Its result arrives as a <task-notification>; task_result(\"{id}\") gives the full answer."
                ));
                o.metadata = json!({"agent": id, "subagent": kind, "background": true});
                o
            }
            crate::fleet::Launched::Detached(id) => {
                let mut o = ToolOutput::ok(format!(
                    "A new message arrived while you waited for agent {id} ({kind}), so it moved to the background and keeps working. Read the new message first. Its result arrives as a <task-notification> when it finishes; task_result(\"{id}\") gives the full answer."
                ));
                o.metadata = json!({"agent": id, "subagent": kind, "background": true});
                o
            }
            crate::fleet::Launched::Finished(id, Ok(out)) => {
                let state = if out.incomplete { "incomplete (stopped at its step limit)" } else { "completed" };
                let wt = self.fleet.worktree(&id);
                let note = wt.as_ref().map(|w| w.report()).unwrap_or_default();
                let mut o = ToolOutput::ok(format!("<task id=\"{id}\" session=\"{}\" state=\"{state}\">{note}\n<task_result>\n{}\n</task_result>\n</task>", out.session, out.text));
                o.metadata = json!({"agent": id, "task_id": out.session, "tokens": out.tokens, "subagent": kind, "worktree": wt});
                o
            }
            crate::fleet::Launched::Finished(id, Err(e)) => {
                let wt = self.fleet.worktree(&id);
                let note = wt.as_ref().map(|w| w.report()).unwrap_or_default();
                let mut o = ToolOutput::err(format!("Agent {id} failed: {e}{note}"));
                o.metadata = json!({"agent": id, "worktree": wt});
                o
            }
        }
    }
}

/// The full answer of a background agent, optionally waiting for it.
pub struct TaskResultTool {
    pub fleet: Arc<crate::fleet::Fleet>,
}

#[async_trait]
impl Tool for TaskResultTool {
    fn name(&self) -> &str {
        "task_result"
    }
    fn description(&self) -> String {
        "Get the full result of a background agent started with `task`, by its id (a3). Finished agents' results also arrive on their own as a <task-notification>, with a preview; use this for the full text, or with wait=true when you have nothing else to do until it is done.".into()
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "id": {"type": "string", "description": "The agent's id, as returned by task"},
                "wait": {"type": "boolean", "description": "Wait for it to finish (up to 5 minutes). Default false: the state now."}
            },
            "required": ["id"]
        })
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    async fn execute(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let id = match arg_str(&args, "id") {
            Ok(i) => i.to_string(),
            Err(e) => return ToolOutput::err(e),
        };
        let wait = arg_bool(&args, "wait").unwrap_or(false);
        match self.fleet.result(&id, wait, std::time::Duration::from_secs(300), &ctx.cancel, &ctx.steered).await {
            Ok(t) => {
                let mut o = ToolOutput::ok(t);
                o.metadata = json!({"agent":id,"worktree":self.fleet.worktree(&id)});
                o
            }
            Err(e) => ToolOutput::err(e),
        }
    }
}

/// Bridges the question tool to whatever UI is attached.
#[derive(Default)]
pub struct Questions {
    events: OnceLock<broadcast::Sender<AgentEvent>>,
    pending: Mutex<HashMap<String, PendingQuestion>>,
    closed: std::sync::atomic::AtomicBool,
}

struct PendingQuestion {
    questions: Value,
    tx: oneshot::Sender<Vec<Vec<String>>>,
}

impl Questions {
    pub fn snapshot(&self) -> Vec<Value> {
        self.pending.lock().unwrap().iter().map(|(id, p)| json!({"id":id,"questions":p.questions})).collect()
    }

    pub fn attach(&self, events: broadcast::Sender<AgentEvent>) {
        let _ = self.events.set(events);
    }

    /// The UI's answers, one list of chosen labels per question.
    pub fn answer(&self, id: &str, answers: Vec<Vec<String>>) -> bool {
        match self.pending.lock().unwrap().remove(id) {
            Some(q) => q.tx.send(answers).is_ok(),
            None => false,
        }
    }

    pub fn dismiss(&self, id: &str) -> bool {
        self.pending.lock().unwrap().remove(id).is_some()
    }

    /// Permanently close this bridge (e.g. RPC stdin reached EOF), dismissing
    /// any pending questions and preventing new ones from blocking.
    pub fn close(&self) -> usize {
        self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
        self.pending.lock().unwrap().drain().count()
    }
}

pub struct QuestionTool {
    pub bridge: Arc<Questions>,
}

#[async_trait]
impl Tool for QuestionTool {
    fn name(&self) -> &str {
        "question"
    }
    fn description(&self) -> String {
        include_str!("../desc/question.txt").to_string()
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "questions": {
                    "type": "array",
                    "description": "Questions to ask",
                    "items": {
                        "type": "object",
                        "properties": {
                            "question": {"type": "string", "description": "The question to ask"},
                            "header": {"type": "string", "description": "Very short label (max 12 chars)"},
                            "options": {
                                "type": "array",
                                "items": {"type": "object", "properties": {"label": {"type": "string"}, "description": {"type": "string"}}, "required": ["label"]}
                            },
                            "multiple": {"type": "boolean", "description": "Allow selecting more than one option"}
                        },
                        "required": ["question", "options"]
                    }
                }
            },
            "required": ["questions"]
        })
    }
    async fn execute(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let Some(qs) = args.get("questions").and_then(Value::as_array).cloned() else {
            return ToolOutput::err("`questions` must be an array");
        };
        let Some(events) = self.bridge.events.get() else {
            return ToolOutput::err("No user interface is attached to answer questions; decide yourself and state your assumption.");
        };
        let id = ctx.call_id.clone();
        let (tx, rx) = oneshot::channel();
        {
            let mut map = self.bridge.pending.lock().unwrap();
            if self.bridge.closed.load(std::sync::atomic::Ordering::SeqCst) {
                return ToolOutput::err("The input stream closed before the question could be asked.");
            }
            map.insert(id.clone(), PendingQuestion { questions: Value::Array(qs.clone()), tx });
        }
        let _ = events.send(AgentEvent::State { state: SessionState::Waiting, message: Some("waiting for your answer".into()) });
        if events.send(AgentEvent::Question { id: id.clone(), questions: Value::Array(qs.clone()) }).is_err() {
            self.bridge.pending.lock().unwrap().remove(&id);
            return ToolOutput::err("No user interface is listening to answer questions; decide yourself and state your assumption.");
        }
        let (answers, cancelled) = tokio::select! {
            a = rx => (a.ok(), false),
            _ = ctx.cancel.cancelled() => (None, true),
        };
        self.bridge.pending.lock().unwrap().remove(&id);
        let _ = events.send(AgentEvent::QuestionAnswered { id });
        if !cancelled {
            let _ = events.send(AgentEvent::State { state: SessionState::Running, message: None });
        }
        let Some(answers) = answers else {
            return if cancelled {
                ToolOutput::err("The turn was cancelled before the question was answered.")
            } else {
                ToolOutput::err("The user dismissed the question.")
            };
        };
        let formatted: Vec<String> = qs
            .iter()
            .enumerate()
            .map(|(i, q)| {
                let text = q.get("question").and_then(Value::as_str).unwrap_or("");
                let a = answers.get(i).filter(|a| !a.is_empty()).map(|a| a.join(", ")).unwrap_or_else(|| "Unanswered".into());
                format!("\"{text}\"=\"{a}\"")
            })
            .collect();
        ToolOutput::ok(format!("User has answered your questions: {}. You can now continue with the user's answers in mind.", formatted.join(", ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bp_core::tool::RunEnv;

    fn ctx() -> ToolCtx {
        ToolCtx { cwd: "/".into(), session_id: "s".into(), call_id: "q1".into(), cancel: Default::default(), steered: Default::default(), env: Arc::new(RunEnv::default()) }
    }

    #[tokio::test]
    async fn question_round_trip() {
        let bridge = Arc::new(Questions::default());
        let (tx, mut rx) = broadcast::channel(16);
        bridge.attach(tx);
        let t = QuestionTool { bridge: bridge.clone() };
        let b = bridge.clone();
        tokio::spawn(async move {
            while let Ok(ev) = rx.recv().await {
                if let AgentEvent::Question { id, .. } = ev {
                    b.answer(&id, vec![vec!["Rust".into()]]);
                }
            }
        });
        let o = t.execute(json!({"questions": [{"question": "Which language?", "options": [{"label": "Rust"}, {"label": "Go"}]}]}), &ctx()).await;
        assert_eq!(o.text, "User has answered your questions: \"Which language?\"=\"Rust\". You can now continue with the user's answers in mind.");
    }

    #[tokio::test]
    async fn dismissed_question_returns_to_the_agent() {
        let bridge = Arc::new(Questions::default());
        let (tx, mut rx) = broadcast::channel(16);
        bridge.attach(tx);
        let t = QuestionTool { bridge: bridge.clone() };
        let b = bridge.clone();
        tokio::spawn(async move {
            while let Ok(ev) = rx.recv().await {
                if let AgentEvent::Question { id, .. } = ev {
                    assert!(b.dismiss(&id));
                    break;
                }
            }
        });
        let o = t.execute(json!({"questions": [{"question": "Continue?", "options": [{"label": "Yes"}]}]}), &ctx()).await;
        assert!(o.is_error && o.text.contains("dismissed"), "{}", o.text);
    }

    #[tokio::test]
    async fn question_without_a_ui_tells_the_model() {
        let t = QuestionTool { bridge: Arc::new(Questions::default()) };
        let o = t.execute(json!({"questions": []}), &ctx()).await;
        assert!(o.is_error);
    }

    #[tokio::test]
    async fn todos_replace_and_count() {
        let todos = Arc::new(Todos::default());
        let t = TodoTool { todos: todos.clone() };
        let o = t.execute(json!({"todos": [{"content": "a", "status": "completed", "priority": "high"}, {"content": "b", "status": "pending", "priority": "low"}]}), &ctx()).await;
        assert_eq!(o.metadata["open"], 1);
        assert_eq!(todos.items.lock().unwrap().len(), 2);
    }
}

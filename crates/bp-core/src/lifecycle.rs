//! Lifecycle hooks: run a command for each lifecycle event, with the event
//! as JSON on stdin. This is how amux learns bp's state without guessing
//! from the terminal. amux injects `BP_LIFECYCLE_COMMAND` at launch
//! rather than writing bp's config, as it does for every agent.
//!
//! Fire-and-forget: a 2 s timeout per call, failures only logged, never on
//! the agent loop's path. Calls run in order on one background task.

use crate::hooks::Hooks;
use async_trait::async_trait;
use bp_types::{AgentEvent, Role, SessionState};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

pub const EVENTS: &[&str] = &["SessionStart", "UserPromptSubmit", "PreToolUse", "Waiting", "Stop", "Error", "SessionEnd", "AutoStart", "AutoCheck", "AutoStep", "AutoPause", "AutoStop"];

const TIMEOUT: Duration = Duration::from_secs(2);
const HEARTBEAT: Duration = Duration::from_secs(2);

pub struct Lifecycle {
    tx: mpsc::UnboundedSender<(Vec<String>, String, Option<tokio::sync::oneshot::Sender<()>>)>,
    commands: BTreeMap<String, Vec<String>>,
    session_id: String,
    cwd: PathBuf,
    last_tool_beat: Mutex<Option<Instant>>,
    turn_id: Mutex<Option<String>>,
    /// The turn's latest assistant text and the tools it ran, sent with Stop so a hook can show the answer (amux hands long ones to Peek) or see what the turn already did.
    last_text: Mutex<String>,
    tools_used: Mutex<Vec<String>>,
}

impl Lifecycle {
    /// `None` when no lifecycle hook is configured.
    ///
    /// `prefix` (from `BP_LIFECYCLE_COMMAND`, set per launch by amux) gets
    /// every event as its last argument; `commands` (config `[hooks]`) maps
    /// single events to their own argv and wins for the events it names.
    pub fn new(prefix: Option<Vec<String>>, commands: BTreeMap<String, Vec<String>>, session_id: String, cwd: PathBuf) -> Option<Self> {
        let mut all: BTreeMap<String, Vec<String>> = BTreeMap::new();
        if let Some(prefix) = prefix.filter(|p| !p.is_empty()) {
            for e in EVENTS {
                let mut argv = prefix.clone();
                argv.push((*e).to_string());
                all.insert((*e).to_string(), argv);
            }
        }
        all.extend(commands);
        let commands: BTreeMap<_, _> = all.into_iter().filter(|(k, v)| EVENTS.contains(&k.as_str()) && !v.is_empty()).collect();
        if commands.is_empty() {
            return None;
        }
        let (tx, mut rx) = mpsc::unbounded_channel::<(Vec<String>, String, Option<tokio::sync::oneshot::Sender<()>>)>();
        tokio::spawn(async move {
            while let Some((argv, payload, done)) = rx.recv().await {
                if !argv.is_empty() {
                    run(&argv, &payload).await;
                }
                if let Some(tx) = done {
                    let _ = tx.send(());
                }
            }
        });
        Some(Lifecycle { tx, commands, session_id, cwd, last_tool_beat: Mutex::new(None), turn_id: Mutex::new(None), last_text: Mutex::new(String::new()), tools_used: Mutex::new(Vec::new()) })
    }

    pub fn fire(&self, event: &str, state: Option<SessionState>, tool: Option<&str>, message: Option<&str>) {
        self.fire_with(event, state, tool, message, None);
    }

    /// Wait for already-queued hooks (e.g. `SessionEnd`) to finish, bounded
    /// by `TIMEOUT` so exit can never hang.
    pub async fn flush(&self) {
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        if self.tx.send((Vec::new(), String::new(), Some(done_tx))).is_ok() {
            let _ = tokio::time::timeout(TIMEOUT + Duration::from_millis(500), done_rx).await;
        }
    }

    /// `auto`: the `/goal` or `/auto` details of an Auto* event.
    fn fire_with(&self, event: &str, state: Option<SessionState>, tool: Option<&str>, message: Option<&str>, extra: Option<serde_json::Value>) {
        let Some(argv) = self.commands.get(event) else { return };
        let mut payload = json!({
            "session_id": self.session_id,
            "cwd": self.cwd,
            "event": event,
            "state": state,
            "turn_id": *self.turn_id.lock().unwrap(),
            "tool": tool,
            "message": message,
            "timestamp": crate::session::now(),
            "t": chrono::Utc::now().timestamp_millis(),
        });
        if let Some(serde_json::Value::Object(extra)) = extra {
            for (k, v) in extra {
                payload[k] = v;
            }
        }
        let _ = self.tx.send((argv.clone(), payload.to_string(), None));
    }
}

async fn run(argv: &[String], payload: &str) {
    use tokio::io::AsyncWriteExt;
    let mut cmd = tokio::process::Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("lifecycle hook {:?} failed to start: {e}", argv[0]);
            return;
        }
    };
    let mut stdin = child.stdin.take();
    let work = async {
        if let Some(mut s) = stdin.take() {
            let _ = s.write_all(payload.as_bytes()).await;
            drop(s);
        }
        child.wait().await
    };
    match tokio::time::timeout(TIMEOUT, work).await {
        Ok(Ok(s)) if !s.success() => tracing::warn!("lifecycle hook {:?} exited {s}", argv[0]),
        Ok(Err(e)) => tracing::warn!("lifecycle hook {:?}: {e}", argv[0]),
        Err(_) => {
            drop(stdin);
            let _ = child.kill().await;
            tracing::warn!("lifecycle hook {:?} timed out", argv[0]);
        }
        _ => {}
    }
}

#[async_trait]
impl Hooks for Lifecycle {
    fn on_event(&self, ev: &AgentEvent) {
        match ev {
            AgentEvent::TurnStart { turn_id } => {
                *self.turn_id.lock().unwrap() = Some(turn_id.clone());
            }
            AgentEvent::UserMessage { .. } => {
                self.last_text.lock().unwrap().clear();
                self.tools_used.lock().unwrap().clear();
                self.fire("UserPromptSubmit", Some(SessionState::Running), None, None)
            }
            AgentEvent::MessageEnd { message } if message.role == Role::Assistant => {
                let text = message.text();
                if !text.trim().is_empty() {
                    *self.last_text.lock().unwrap() = text;
                }
            }
            AgentEvent::ToolExecutionStart { name, .. } => {
                {
                    let mut tools = self.tools_used.lock().unwrap();
                    if !tools.contains(name) {
                        tools.push(name.clone());
                    }
                }
                let mut last = self.last_tool_beat.lock().unwrap();
                if last.is_none_or(|t| t.elapsed() >= HEARTBEAT) {
                    *last = Some(Instant::now());
                    drop(last);
                    self.fire("PreToolUse", Some(SessionState::Running), Some(name), None);
                }
            }
            AgentEvent::State { state: SessionState::Waiting, message } => {
                self.fire("Waiting", Some(SessionState::Waiting), None, message.as_deref())
            }
            AgentEvent::State { state: SessionState::Idle, .. } => {
                let extra = json!({"last_assistant_message": self.last_text.lock().unwrap().clone(), "tools_used": self.tools_used.lock().unwrap().clone()});
                self.fire_with("Stop", Some(SessionState::Idle), None, None, Some(extra))
            }
            AgentEvent::State { state: SessionState::Failed, message } => {
                self.fire("Error", Some(SessionState::Failed), None, message.as_deref())
            }
            // While the judge decides, the session is still at work, though
            // the turn before it ended with Stop.
            AgentEvent::Auto { phase, mode, goal, turn, max_turns, message, reason } => {
                let (event, state) = match phase.as_str() {
                    "start" => ("AutoStart", SessionState::Running),
                    "check" => ("AutoCheck", SessionState::Running),
                    "step" => ("AutoStep", SessionState::Running),
                    "pause" => ("AutoPause", SessionState::Idle),
                    _ => ("AutoStop", SessionState::Idle),
                };
                let auto = json!({"mode": mode, "goal": goal, "turn": turn, "max_turns": max_turns, "message": message, "reason": reason});
                self.fire_with(event, Some(state), None, reason.as_deref(), Some(json!({"auto": auto})));
            }
            _ => {}
        }
    }
}

/// `BP_LIFECYCLE_COMMAND`: a JSON array argv prefix.
pub fn prefix_from_env() -> Option<Vec<String>> {
    let v = std::env::var("BP_LIFECYCLE_COMMAND").ok()?;
    serde_json::from_str::<Vec<String>>(&v).ok().filter(|p| !p.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn prefix_wires_every_event_and_config_overrides_one() {
        let mut cfg = BTreeMap::new();
        cfg.insert("Stop".to_string(), vec!["notify".to_string()]);
        let l = Lifecycle::new(Some(vec!["amux".into(), "hook-event".into(), "bp".into()]), cfg, "s".into(), "/".into()).unwrap();
        assert_eq!(l.commands["UserPromptSubmit"], ["amux", "hook-event", "bp", "UserPromptSubmit"]);
        assert_eq!(l.commands["Stop"], ["notify"]);
        assert_eq!(l.commands.len(), EVENTS.len());
    }

    #[tokio::test]
    async fn payload_reaches_the_command_on_stdin() {
        let d = tempfile::tempdir().unwrap();
        let out = d.path().join("got.json");
        let script = format!("cat > {}", out.display());
        let l = Lifecycle::new(Some(vec!["sh".into(), "-c".into(), script, "x".into()]), BTreeMap::new(), "sid".into(), "/tmp".into()).unwrap();
        l.fire("Stop", Some(SessionState::Idle), None, None);
        for _ in 0..50 {
            if out.exists() && std::fs::metadata(&out).map(|m| m.len() > 0).unwrap_or(false) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
        assert_eq!(v["session_id"], "sid");
        assert_eq!(v["event"], "Stop");
        assert!(v["t"].as_i64().unwrap() > 0);
    }

    #[tokio::test]
    async fn stop_carries_the_final_answer_and_the_tools_of_the_turn() {
        use bp_types::{Message, Part};
        let d = tempfile::tempdir().unwrap();
        let out = d.path().join("got.json");
        let script = format!("[ \"$1\" = Stop ] && cat > {}", out.display());
        let l = Lifecycle::new(Some(vec!["sh".into(), "-c".into(), script, "x".into()]), BTreeMap::new(), "sid".into(), "/tmp".into()).unwrap();
        l.on_event(&AgentEvent::UserMessage { client_id: None, text: "old".into(), images: vec![] });
        l.on_event(&AgentEvent::ToolExecutionStart { id: "1".into(), name: "bash".into(), args: json!({}) });
        l.on_event(&AgentEvent::UserMessage { client_id: None, text: "go".into(), images: vec![] });
        l.on_event(&AgentEvent::MessageEnd { message: Message::assistant(vec![Part::Text { text: "let me look".into() }]) });
        l.on_event(&AgentEvent::ToolExecutionStart { id: "2".into(), name: "read".into(), args: json!({}) });
        l.on_event(&AgentEvent::ToolExecutionStart { id: "3".into(), name: "peek_preview".into(), args: json!({}) });
        l.on_event(&AgentEvent::ToolExecutionStart { id: "4".into(), name: "read".into(), args: json!({}) });
        l.on_event(&AgentEvent::MessageEnd { message: Message::user("tool output") });
        l.on_event(&AgentEvent::MessageEnd { message: Message::assistant(vec![Part::Text { text: "# Done\n\nall good".into() }]) });
        l.on_event(&AgentEvent::State { state: SessionState::Idle, message: None });
        for _ in 0..50 {
            if std::fs::metadata(&out).map(|m| m.len() > 0).unwrap_or(false) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
        assert_eq!(v["last_assistant_message"], "# Done\n\nall good");
        assert_eq!(v["tools_used"], json!(["read", "peek_preview"]), "this turn's tools, once each, bash from the earlier turn gone");
    }

    #[tokio::test]
    async fn an_auto_step_goes_out_as_autostep_with_its_details() {
        let d = tempfile::tempdir().unwrap();
        let out = d.path().join("got.json");
        // `$1` is the event name the prefix appends.
        let script = format!("[ \"$1\" = AutoStep ] && cat > {}", out.display());
        let l = Lifecycle::new(Some(vec!["sh".into(), "-c".into(), script, "x".into()]), BTreeMap::new(), "sid".into(), "/tmp".into()).unwrap();
        l.on_event(&AgentEvent::Auto { phase: "check".into(), mode: "auto".into(), goal: "ship".into(), turn: 2, max_turns: 100, message: None, reason: None });
        l.on_event(&AgentEvent::Auto { phase: "step".into(), mode: "auto".into(), goal: "ship".into(), turn: 2, max_turns: 100, message: Some("run the tests".into()), reason: Some("not verified".into()) });
        for _ in 0..50 {
            if std::fs::metadata(&out).map(|m| m.len() > 0).unwrap_or(false) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
        assert_eq!((v["event"].as_str(), v["state"].as_str()), (Some("AutoStep"), Some("running")));
        assert_eq!(v["auto"], serde_json::json!({"mode": "auto", "goal": "ship", "turn": 2, "max_turns": 100, "message": "run the tests", "reason": "not verified"}));
    }
}

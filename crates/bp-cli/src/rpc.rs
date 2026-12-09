//! RPC mode: JSONL commands in, responses and events out (Pi's protocol,
//! with Codex's steer/queue semantics). Generic over the transport so the
//! per-session unix socket can reuse it.

use bp_core::{Agent, Handle, PendingInput};
use bp_types::AgentEvent;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

/// Work that needs the agent itself, done between turns.
enum Job {
    Prompt(PendingInput),
    Call { cmd: Value, reply: oneshot::Sender<Result<Value, String>> },
}

pub fn response(id: &Value, command: &str, r: Result<Value, String>) -> Value {
    match r {
        Ok(data) => json!({"id": id, "type": "response", "command": command, "success": true, "data": data}),
        Err(e) => json!({"id": id, "type": "response", "command": command, "success": false, "error": e}),
    }
}

pub fn pending_from(cmd: &Value) -> Result<PendingInput, String> {
    let text = cmd.get("message").and_then(Value::as_str).ok_or("missing `message`")?;
    let mut p = PendingInput::new(text);
    if let Some(id) = cmd.get("client_id").and_then(Value::as_str) {
        p.client_id = id.to_string();
    }
    if let Some(imgs) = cmd.get("images").and_then(Value::as_array) {
        for i in imgs.iter().filter_map(Value::as_str) {
            p.images.push((i.to_string(), mime_for(i)));
        }
    }
    Ok(p)
}

fn mime_for(path: &str) -> String {
    match path.rsplit('.').next().map(str::to_ascii_lowercase).as_deref() {
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        _ => "image/png",
    }
    .to_string()
}

/// Commands answered from the handle alone, so they work mid-turn.
pub fn handle_cmd(h: &Handle, kind: &str, cmd: &Value) -> Option<Result<Value, String>> {
    Some(match kind {
        "steer" => {
            if !h.is_running() {
                return Some(Err("NoActiveTurn".into()));
            }
            match pending_from(cmd) {
                Ok(p) => {
                    let id = p.client_id.clone();
                    if h.steer(p) {
                        Ok(json!({"client_id": id}))
                    } else {
                        Ok(json!({"client_id": id, "rejected": true}))
                    }
                }
                Err(e) => Err(e),
            }
        }
        "queue" | "follow_up" => pending_from(cmd).map(|p| {
            let id = p.client_id.clone();
            h.queue(p);
            json!({"client_id": id})
        }),
        "queue_list" => {
            let s = h.inbox.snapshot();
            Ok(json!({"steers": s.steers, "rejected": s.rejected, "queued": s.queued}))
        }
        "queue_remove" => {
            let id = cmd.get("client_id").and_then(Value::as_str).unwrap_or("");
            match h.inbox.remove(id) {
                Some(p) => {
                    h.mark_pending(&p.client_id, "dropped");
                    h.emit_pending();
                    Ok(json!({"client_id": p.client_id, "message": p.text}))
                }
                None => Err(format!("no pending message {id}")),
            }
        }
        "queue_pop_last" => match h.inbox.pop_last() {
            Some(p) => {
                h.mark_pending(&p.client_id, "restored");
                h.emit_pending();
                Ok(json!({"client_id": p.client_id, "message": p.text}))
            }
            None => Err("queue is empty".into()),
        },
        "abort" => {
            h.abort();
            Ok(json!({}))
        }
        "get_state" => Ok(json!({"state": h.state(), "running": h.is_running()})),
        _ => return None,
    })
}

async fn agent_call(agent: &mut Agent, cmd: &Value) -> Result<Value, String> {
    let kind = cmd.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "get_messages" => Ok(serde_json::to_value(&agent.messages).map_err(|e| e.to_string())?),
        "set_thinking" => {
            let l = cmd.get("level").and_then(Value::as_str).ok_or("missing `level`")?;
            agent.set_thinking(bp_llm::ThinkingLevel::parse(l).ok_or_else(|| format!("unknown level {l}"))?);
            Ok(json!({"thinking": agent.model.info.effective_thinking(agent.thinking).as_str()}))
        }
        "set_model" => {
            let spec = cmd.get("model").and_then(Value::as_str).ok_or("missing `model`")?;
            let cfg = bp_core::Config::load(&agent.cwd).map_err(|e| e.to_string())?;
            let reg = bp_core::config::registry().map_err(|e| e.to_string())?;
            agent.set_model(cfg.resolve_model(spec, &reg).map_err(|e| e.to_string())?);
            Ok(json!({"model": agent.model.label()}))
        }
        "get_model" => Ok(json!({"model": agent.model.label(), "thinking": agent.model.info.effective_thinking(agent.thinking).as_str()})),
        other => Err(format!("unknown command {other:?}")),
    }
}

/// `answer`: the UI's choices for a pending `question` (one list of labels per question).
fn answer(questions: Option<&bp_tools::agents::Questions>, cmd: &Value) -> Result<Value, String> {
    let q = questions.ok_or("questions are not available")?;
    let id = cmd.get("question_id").and_then(Value::as_str).ok_or("missing `question_id`")?;
    let answers: Vec<Vec<String>> = serde_json::from_value(cmd.get("answers").cloned().unwrap_or(Value::Null)).map_err(|e| format!("bad `answers`: {e}"))?;
    if q.answer(id, answers) {
        Ok(json!({}))
    } else {
        Err(format!("no pending question {id}"))
    }
}

fn dismiss(questions: Option<&bp_tools::agents::Questions>, cmd: &Value) -> Result<Value, String> {
    let q = questions.ok_or("questions are not available")?;
    let id = cmd.get("question_id").and_then(Value::as_str).ok_or("missing `question_id`")?;
    if q.dismiss(id) {
        Ok(json!({}))
    } else {
        Err(format!("no pending question {id}"))
    }
}

/// Serve until the input closes. Returns once the agent is idle.
/// `questions`: the `question` tool's bridge, answered by the `answer` command.
pub async fn serve<R, W>(mut agent: Agent, reader: R, writer: W, fleet: Option<std::sync::Arc<bp_tools::fleet::Fleet>>, questions: Option<std::sync::Arc<bp_tools::agents::Questions>>)
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let h = agent.handle();
    let session_id = agent.session_id.clone();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Value>();
    // First line: which session this is, so whoever runs us can --resume it.
    let _ = out_tx.send(json!({"type": "session_info", "session_id": session_id}));
    // One writer: responses and events never interleave mid-line.
    let writer_task = tokio::spawn(async move {
        let mut w = writer;
        while let Some(v) = out_rx.recv().await {
            let mut line = serde_json::to_string(&v).unwrap_or_default();
            line.push('\n');
            if w.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            let _ = w.flush().await;
        }
    });
    let forwarder = {
        let mut rx = h.subscribe();
        let out = out_tx.clone();
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(ev) => {
                        if out.send(serde_json::to_value(&ev).unwrap_or_default()).is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                }
            }
        })
    };
    let (job_tx, mut job_rx) = mpsc::unbounded_channel::<Job>();
    // Background subagents report as a new turn when the agent is idle.
    if let Some(f) = &fleet {
        let (idle_tx, mut idle_rx) = mpsc::unbounded_channel::<bp_core::PendingInput>();
        f.attach(bp_tools::fleet::Delivery { handle: h.clone(), idle: idle_tx.clone() });
        // So do background commands that end on their own.
        bp_tools::terminals::global().attach(&session_id, bp_tools::fleet::Delivery { handle: h.clone(), idle: idle_tx });
        let jobs = job_tx.clone();
        tokio::spawn(async move {
            while let Some(p) = idle_rx.recv().await {
                if jobs.send(Job::Prompt(p)).is_err() {
                    break;
                }
            }
        });
    }
    let runner = tokio::spawn(async move {
        while let Some(job) = job_rx.recv().await {
            match job {
                Job::Prompt(p) => {
                    agent.run_until_idle(p).await;
                    let _ = agent.handle().events.send(AgentEvent::State { state: agent.handle().state(), message: Some("settled".into()) });
                }
                Job::Call { cmd, reply } => {
                    let _ = reply.send(agent_call(&mut agent, &cmd).await);
                }
            }
        }
    });

    let mut lines = BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let line = line.trim_end_matches('\r').trim();
        if line.is_empty() {
            continue;
        }
        let cmd: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => {
                let _ = out_tx.send(response(&Value::Null, "parse", Err(format!("invalid JSON: {e}"))));
                continue;
            }
        };
        let id = cmd.get("id").cloned().unwrap_or(Value::Null);
        let kind = cmd.get("type").and_then(Value::as_str).unwrap_or("").to_string();
        if kind == "prompt" {
            // Codex's turn/start: busy means steer.
            let r = pending_from(&cmd).map(|p| {
                let cid = p.client_id.clone();
                match h.try_steer(p) {
                    Ok(steered) => json!({"client_id": cid, "steered": steered}),
                    Err(p) => {
                        let _ = job_tx.send(Job::Prompt(p));
                        json!({"client_id": cid})
                    }
                }
            });
            let _ = out_tx.send(response(&id, &kind, r));
            continue;
        }
        if kind == "answer" {
            let _ = out_tx.send(response(&id, &kind, answer(questions.as_deref(), &cmd)));
            continue;
        }
        if kind == "dismiss" {
            let _ = out_tx.send(response(&id, &kind, dismiss(questions.as_deref(), &cmd)));
            continue;
        }
        if let Some(r) = handle_cmd(&h, &kind, &cmd) {
            let _ = out_tx.send(response(&id, &kind, r));
            continue;
        }
        let (tx, rx) = oneshot::channel();
        let _ = job_tx.send(Job::Call { cmd: cmd.clone(), reply: tx });
        let out = out_tx.clone();
        tokio::spawn(async move {
            let r = rx.await.unwrap_or_else(|_| Err("agent stopped".into()));
            let _ = out.send(response(&id, &kind, r));
        });
    }
    if let Some(q) = &questions {
        if q.close() > 0 {
            h.abort();
        }
    }
    if let Some(f) = &fleet {
        f.detach();
        bp_tools::terminals::global().detach(&session_id);
    }
    drop(job_tx);
    let _ = runner.await;
    // Let the last events reach the writer before closing it.
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    forwarder.abort();
    drop(out_tx);
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), writer_task).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use bp_core::testkit::{self, slow_text, text, user_texts, Mock};
    use bp_core::{AgentSetup, RetryPolicy, ToolRegistry};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::AsyncBufReadExt;

    async fn agent(m: &Mock) -> Agent {
        agent_with(m, ToolRegistry::new()).await
    }

    async fn agent_with(m: &Mock, tools: ToolRegistry) -> Agent {
        let url = m.serve().await;
        Agent::new(AgentSetup {
            model: testkit::model(&url),
            thinking: None,
            cwd: std::env::temp_dir(),
            system: "sys".into(),
            tools,
            hooks: vec![],
            session: None,
            messages: vec![],
            env: Arc::new(Default::default()),
            instant_interrupt: true,
            retry: RetryPolicy::default(),
            client: reqwest::Client::new(),
            compaction: Default::default(),
            small_model: None,
            message_ids: vec![],
            snapshots: None,
            title_prompt: None,
        })
    }

    #[tokio::test]
    async fn prompt_then_steer_over_rpc() {
        let m = Mock::default();
        m.push(slow_text(&["a", "b", "c", "d"], Duration::from_millis(150)));
        m.push(text("steered answer"));
        let a = agent(&m).await;
        let (client, server) = tokio::io::duplex(1 << 16);
        let (sr, sw) = tokio::io::split(server);
        let (cr, mut cw) = tokio::io::split(client);
        let srv = tokio::spawn(serve(a, sr, sw, None, None));
        let mut lines = tokio::io::BufReader::new(cr).lines();
        cw.write_all(b"{\"id\":1,\"type\":\"prompt\",\"message\":\"start\"}\n").await.unwrap();
        let mut sent_steer = false;
        let mut saw_steer_response = false;
        let mut answers = Vec::new();
        while let Ok(Ok(Some(l))) = tokio::time::timeout(Duration::from_secs(5), lines.next_line()).await {
            let v: Value = serde_json::from_str(&l).unwrap();
            if v["type"] == "message_update" && !sent_steer {
                sent_steer = true;
                cw.write_all(b"{\"id\":2,\"type\":\"steer\",\"message\":\"change course\"}\n").await.unwrap();
            }
            if v["type"] == "response" && v["id"] == 2 {
                assert_eq!(v["success"], true, "{v}");
                saw_steer_response = true;
            }
            if v["type"] == "message_end" {
                answers.push(v["message"]["parts"][0]["text"].as_str().unwrap_or("").to_string());
            }
            if v["type"] == "state" && v["message"] == "settled" {
                break;
            }
        }
        assert!(saw_steer_response);
        assert_eq!(answers, ["steered answer"]);
        assert_eq!(user_texts(&m.requests()[1]), ["start", "change course"]);
        drop(cw);
        let _ = tokio::time::timeout(Duration::from_secs(3), srv).await;
    }

    #[tokio::test]
    async fn steer_when_idle_is_rejected_and_queue_list_works() {
        let m = Mock::default();
        let a = agent(&m).await;
        let (client, server) = tokio::io::duplex(1 << 16);
        let (sr, sw) = tokio::io::split(server);
        let (cr, mut cw) = tokio::io::split(client);
        tokio::spawn(serve(a, sr, sw, None, None));
        let mut lines = tokio::io::BufReader::new(cr).lines();
        cw.write_all(b"{\"id\":1,\"type\":\"steer\",\"message\":\"x\"}\n{\"id\":2,\"type\":\"queue\",\"message\":\"later\"}\n{\"id\":3,\"type\":\"queue_list\"}\n").await.unwrap();
        let mut got = std::collections::BTreeMap::new();
        while got.len() < 3 {
            let l = tokio::time::timeout(Duration::from_secs(5), lines.next_line()).await.unwrap().unwrap().unwrap();
            let v: Value = serde_json::from_str(&l).unwrap();
            if v["type"] == "response" {
                got.insert(v["id"].as_i64().unwrap(), v);
            }
        }
        assert_eq!(got[&1]["error"], "NoActiveTurn");
        assert_eq!(got[&3]["data"]["queued"][0]["text"], "later");
    }

    #[tokio::test]
    async fn eof_stops_rpc_when_subagent_delivery_is_attached() {
        let m = Mock::default();
        let a = agent(&m).await;
        let fleet = bp_tools::fleet::Fleet::new();
        let reader = tokio::io::empty();
        let writer = tokio::io::sink();
        tokio::time::timeout(Duration::from_secs(1), serve(a, reader, writer, Some(fleet), None))
            .await
            .expect("RPC stayed alive after EOF");
    }

    #[tokio::test]
    async fn rpc_starts_with_session_info() {
        let m = Mock::default();
        let a = agent(&m).await;
        let (client, server) = tokio::io::duplex(1 << 16);
        let (sr, sw) = tokio::io::split(server);
        let (cr, _cw) = tokio::io::split(client);
        tokio::spawn(serve(a, sr, sw, None, None));
        let mut lines = tokio::io::BufReader::new(cr).lines();
        let l = tokio::time::timeout(Duration::from_secs(5), lines.next_line()).await.unwrap().unwrap().unwrap();
        let first: Value = serde_json::from_str(&l).unwrap();
        assert_eq!(first["type"], "session_info");
        assert!(first["session_id"].is_string(), "{first}");
    }

    #[tokio::test]
    async fn question_is_answered_over_rpc() {
        let m = Mock::default();
        m.push(testkit::call("q1", "question", json!({"questions": [{"question": "选哪个", "options": [{"label": "A"}, {"label": "B"}]}]})));
        m.push(text("done"));
        let bridge = Arc::new(bp_tools::agents::Questions::default());
        let mut tools = ToolRegistry::new();
        tools.add(Arc::new(bp_tools::agents::QuestionTool { bridge: bridge.clone() }));
        let a = agent_with(&m, tools).await;
        bridge.attach(a.handle().events.clone());
        let (client, server) = tokio::io::duplex(1 << 16);
        let (sr, sw) = tokio::io::split(server);
        let (cr, mut cw) = tokio::io::split(client);
        let srv = tokio::spawn(serve(a, sr, sw, None, Some(bridge)));
        let mut lines = tokio::io::BufReader::new(cr).lines();
        cw.write_all(b"{\"id\":1,\"type\":\"prompt\",\"message\":\"ask me\"}\n").await.unwrap();
        let mut answered = None;
        while let Ok(Ok(Some(l))) = tokio::time::timeout(Duration::from_secs(5), lines.next_line()).await {
            let v: Value = serde_json::from_str(&l).unwrap();
            if v["type"] == "question" {
                assert_eq!(v["id"], "q1");
                cw.write_all(b"{\"id\":2,\"type\":\"answer\",\"question_id\":\"q1\",\"answers\":[[\"A\"]]}\n").await.unwrap();
            }
            if v["type"] == "response" && v["id"] == 2 {
                answered = Some(v["success"].clone());
            }
            if v["type"] == "state" && v["message"] == "settled" {
                break;
            }
        }
        assert_eq!(answered, Some(json!(true)));
        assert!(m.requests()[1].to_string().contains("A"), "the tool result carries the answer");
        drop(cw);
        let _ = tokio::time::timeout(Duration::from_secs(3), srv).await;
    }

    #[tokio::test]
    async fn answer_without_a_question_fails() {
        let m = Mock::default();
        let a = agent(&m).await;
        let bridge = Arc::new(bp_tools::agents::Questions::default());
        bridge.attach(a.handle().events.clone());
        let (client, server) = tokio::io::duplex(1 << 16);
        let (sr, sw) = tokio::io::split(server);
        let (cr, mut cw) = tokio::io::split(client);
        tokio::spawn(serve(a, sr, sw, None, Some(bridge)));
        let mut lines = tokio::io::BufReader::new(cr).lines();
        cw.write_all(b"{\"id\":3,\"type\":\"answer\",\"question_id\":\"nope\",\"answers\":[[\"A\"]]}\n").await.unwrap();
        loop {
            let l = tokio::time::timeout(Duration::from_secs(5), lines.next_line()).await.unwrap().unwrap().unwrap();
            let v: Value = serde_json::from_str(&l).unwrap();
            if v["type"] == "response" && v["id"] == 3 {
                assert_eq!(v["success"], false);
                assert_eq!(v["error"], "no pending question nope");
                break;
            }
        }
    }

    #[tokio::test]
    async fn eof_with_pending_question_does_not_deadlock() {
        let m = Mock::default();
        m.push(testkit::call("q1", "question", json!({"questions": [{"question": "pick", "options": [{"label": "A"}]}]})));
        let bridge = Arc::new(bp_tools::agents::Questions::default());
        let mut tools = ToolRegistry::new();
        tools.add(Arc::new(bp_tools::agents::QuestionTool { bridge: bridge.clone() }));
        let a = agent_with(&m, tools).await;
        bridge.attach(a.handle().events.clone());
        let (client, server) = tokio::io::duplex(1 << 16);
        let (sr, sw) = tokio::io::split(server);
        let (cr, mut cw) = tokio::io::split(client);
        let srv = tokio::spawn(serve(a, sr, sw, None, Some(bridge)));
        let mut lines = tokio::io::BufReader::new(cr).lines();
        cw.write_all(b"{\"id\":1,\"type\":\"prompt\",\"message\":\"ask me\"}\n").await.unwrap();
        while let Ok(Ok(Some(l))) = tokio::time::timeout(Duration::from_secs(5), lines.next_line()).await {
            let v: Value = serde_json::from_str(&l).unwrap();
            if v["type"] == "question" {
                break;
            }
        }
        cw.shutdown().await.unwrap();
        drop(cw);
        tokio::time::timeout(Duration::from_secs(3), srv)
            .await
            .expect("RPC deadlocked on EOF with a pending question")
            .unwrap();
    }
}

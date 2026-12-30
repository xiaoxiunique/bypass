//! RPC mode: JSONL commands in, responses and events out (Pi's protocol,
//! with Codex's steer/queue semantics). Generic over the transport so the
//! per-session unix socket can reuse it.

use bp_core::{Agent, Handle, PendingInput};
use serde_json::{json, Value};
mod server;
pub use server::serve_stdio;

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
    if let Some(images) = cmd.get("images").filter(|v| !v.is_null()) {
        for image in images.as_array().ok_or("images must be an array")? {
            let (path, mime) = match image {
                Value::String(path) => (path.as_str(), mime_for(path)),
                Value::Array(pair) if pair.len() == 2 => (
                    pair[0].as_str().ok_or("expected an image path")?,
                    pair[1].as_str().filter(|m| m.starts_with("image/") && m.len() > 6).ok_or("expected image MIME type")?.to_string(),
                ),
                _ => return Err("each image must be a path or [path, mime]".into()),
            };
            if path.is_empty() { return Err("empty image path".into()); }
            p.images.push((path.to_string(), mime));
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
        "steer" => pending_from(cmd).and_then(|p| {
            let id = p.client_id.clone();
            match h.try_steer(p) {
                Ok(true) => Ok(json!({"client_id":id})),
                Ok(false) => Ok(json!({"client_id":id, "rejected":true})),
                Err(_) => Err("NoActiveTurn".into()),
            }
        }),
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

async fn agent_call(agent: &mut Agent, fleet: &bp_tools::fleet::Fleet, cmd: &Value) -> Result<Value, String> {
    let kind = cmd.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "get_messages" => Ok(serde_json::to_value(&agent.messages).map_err(|e| e.to_string())?),
        "agent.diff" => {
            let id = cmd["agent_id"].as_str().ok_or("missing agent_id")?;
            let (diff, truncated) = crate::worktree::preview(fleet, id).await?;
            Ok(json!({"diff":diff,"truncated":truncated,"worktree":fleet.worktree(id)}))
        }
        "compact" | "session.compact" => {
            let (before, after) = agent.compact("manual").await?;
            Ok(json!({"tokens_before":before,"tokens_after":after}))
        }
        "undo" => Ok(json!({"files": agent.undo().await?})),
        "redo" => Ok(json!({"files": agent.redo().await?})),
        "diff.list" => {
            let changes: Vec<_> = agent.changes().iter().enumerate().map(|(index,c)|
                json!({"index":index,"files":c.files,"before":c.before,"after":c.after})
            ).collect();
            Ok(json!({"changes":changes}))
        }
        "diff.show" => {
            let index = match cmd.get("index") {
                None => agent.changes().len().saturating_sub(1),
                Some(i) => i.as_u64().ok_or("invalid diff index")? as usize,
            };
            let change = agent.changes().get(index).ok_or("no such diff")?;
            let (before, after) = (change.before.clone(), change.after.clone());
            let snapshots = agent.snapshots.clone().ok_or("snapshots are off")?;
            let files = change.files.clone();
            let diff = tokio::task::spawn_blocking(move || snapshots.diff(&before, &after, &files))
                .await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())?;
            Ok(json!({"index": index,"files": change.files, "diff":diff}))
        }
        "diff.restore" => {
            let last = agent.changes().last().ok_or("nothing to restore")?;
            if cmd.get("index").is_some_and(|i| i.as_u64() != Some((agent.changes().len() - 1) as u64))
                || cmd.get("after").is_some_and(|id| id.as_str() != Some(&last.after)) {
                return Err("the latest diff changed; refresh diff.list".into());
            }
            let files = serde_json::from_value(cmd["files"].clone()).map_err(|_| "expected files: string[]")?;
            Ok(json!({"files": agent.restore_files(files).await?}))
        }
        "session.list" => {
            let cwd = (cmd["all"] != true).then(|| agent.cwd.clone());
            let limit = cmd["limit"].as_u64().unwrap_or(50).clamp(1, 500) as usize;
            let rows = tokio::task::spawn_blocking(move || {
                bp_core::index::sync()?;
                bp_core::index::list(cwd.as_deref(), false, limit)
            }).await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())?;
            Ok(json!({"sessions":rows}))
        }
        "session.fork" => {
            let source = bp_core::session::find_by_id(&agent.session_id).ok_or("fork requires a saved session")?;
            let title = cmd["title"].as_str().filter(|t| !t.trim().is_empty()).map(str::to_owned)
                .unwrap_or_else(|| format!("Fork of {}", crate::sessions::short_id(&agent.session_id)));
            let cwd = agent.cwd.clone();
            let id = tokio::task::spawn_blocking(move || crate::setup::fork_session(&source, &cwd, Some(&title), None))
                .await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())?;
            Ok(json!({"session_id":id,"forked_from":agent.session_id}))
        }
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

fn positive(v: &Value, name: &str) -> Result<u64, String> {
    v.as_u64().filter(|n| *n > 0).ok_or_else(|| format!("{name} must be a positive integer"))
}

fn goal_from(cmd: &Value) -> Result<crate::goal::Goal, String> {
    use crate::goal::Goal;
    let condition = cmd.get("condition").or_else(|| cmd.get("goal")).or_else(|| cmd.get("message"))
        .map(|v| v.as_str().ok_or("expected a goal string")).transpose()?.unwrap_or("").trim();
    let verify = cmd.get("verify").map(|v| v.as_str().map(str::trim).filter(|v| !v.is_empty()).ok_or("expected a verification command")).transpose()?;
    if condition.is_empty() && verify.is_none() { return Err("provide condition or verify".into()); }
    let mut g = match cmd.get("mode").map(|v| v.as_str().unwrap_or("")) {
        None | Some("goal") => Goal::new(condition),
        Some("auto") if verify.is_none() => Goal::auto(condition),
        _ => return Err("expected mode goal or auto (verify requires goal)".into()),
    };
    g.verify = verify.map(str::to_owned);
    if let Some(timeout) = cmd.get("verify_timeout_secs") {
        if verify.is_none() { return Err("verify_timeout_secs requires verify".into()); }
        g.verify_timeout_secs = positive(timeout, "verify_timeout_secs")?;
    }
    if let Some(n) = cmd.get("max_turns") {
        g.turn_limit = Some(u32::try_from(positive(n, "max_turns")?).map_err(|_| "max_turns too large")?);
    }
    Ok(g)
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

#[cfg(test)]
mod tests {
    use super::*;
    use super::server::serve;
    use bp_core::testkit::{self, slow_text, text, user_texts, Mock};
    use bp_core::{AgentSetup, RetryPolicy, ToolRegistry};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    #[test]
    fn accepts_both_image_formats_without_silently_dropping_a_bad_image() {
        let input = pending_from(&json!({"message":"read","images":["a.jpg",["b","image/webp"]]})).unwrap();
        assert_eq!(input.images, vec![("a.jpg".into(),"image/jpeg".into()), ("b".into(),"image/webp".into())]);
        for bad in [json!([["x"]]), json!([true]), json!([["x","text/plain"]]), json!("x")] {
            assert!(pending_from(&json!({"message":"read","images":bad})).is_err());
        }
    }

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

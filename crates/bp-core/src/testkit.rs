//! A scripted chat-completions server for tests: each request pops the next
//! scripted response and streams it as SSE, with optional delays, and the
//! request bodies are kept for assertions.

use bp_llm::models::{detect_compat, Registry};
use bp_llm::{Model, Provider};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[derive(Clone, Debug)]
pub enum Step {
    /// One `data:` chunk.
    Chunk(Value),
    Sleep(Duration),
    /// Answer with this status and body instead of a stream.
    Status(u16, String),
}

pub type Script = Vec<Step>;

type Responder = Arc<dyn Fn(&Value) -> Script + Send + Sync>;

#[derive(Clone, Default)]
pub struct Mock {
    scripts: Arc<Mutex<VecDeque<Script>>>,
    pub requests: Arc<Mutex<Vec<Value>>>,
    /// Answers requests by content when no script is queued.
    responder: Arc<Mutex<Option<Responder>>>,
}

impl Mock {
    pub fn push(&self, s: Script) {
        self.scripts.lock().unwrap().push_back(s);
    }

    pub fn respond_with(&self, f: impl Fn(&Value) -> Script + Send + Sync + 'static) {
        *self.responder.lock().unwrap() = Some(Arc::new(f));
    }

    pub fn requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }

    /// Start serving; returns the base URL.
    pub async fn serve(&self) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let me = self.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { return };
                let me = me.clone();
                tokio::spawn(async move {
                    let Some(body) = read_request(&mut sock).await else { return };
                    me.requests.lock().unwrap().push(body.clone());
                    let queued = me.scripts.lock().unwrap().pop_front();
                    let responder = me.responder.lock().unwrap().clone();
                    let script = match (queued, responder) {
                        (Some(s), _) => s,
                        (None, Some(f)) => f(&body),
                        (None, None) => text("(no script)"),
                    };
                    if let Some(Step::Status(code, b)) = script.first() {
                        let resp = format!("HTTP/1.1 {code} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{b}", b.len());
                        let _ = sock.write_all(resp.as_bytes()).await;
                        return;
                    }
                    let _ = sock
                        .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n")
                        .await;
                    for step in script {
                        match step {
                            Step::Chunk(v) => {
                                if sock.write_all(format!("data: {v}\n\n").as_bytes()).await.is_err() {
                                    return;
                                }
                                let _ = sock.flush().await;
                            }
                            Step::Sleep(d) => tokio::time::sleep(d).await,
                            Step::Status(..) => {}
                        }
                    }
                    let _ = sock.write_all(b"data: [DONE]\n\n").await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        format!("http://{addr}/v1")
    }
}

async fn read_request(sock: &mut tokio::net::TcpStream) -> Option<Value> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];
    let header_end;
    loop {
        let n = sock.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = p + 4;
            break;
        }
    }
    let head = String::from_utf8_lossy(&buf[..header_end]).to_ascii_lowercase();
    let len: usize = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:").map(|v| v.trim().parse().unwrap_or(0)))
        .unwrap_or(0);
    while buf.len() < header_end + len {
        let n = sock.read(&mut tmp).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    serde_json::from_slice(&buf[header_end..]).ok()
}

/// A plain text answer.
pub fn text(t: &str) -> Script {
    vec![
        Step::Chunk(json!({"choices":[{"delta":{"content": t}}]})),
        Step::Chunk(json!({"choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":2}})),
    ]
}

/// A text answer that reports `prompt_tokens` of context used.
pub fn text_usage(t: &str, prompt_tokens: u64) -> Script {
    vec![
        Step::Chunk(json!({"choices":[{"delta":{"content": t}}]})),
        Step::Chunk(json!({"choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":prompt_tokens,"completion_tokens":2}})),
    ]
}

/// A text answer with no usage reported.
pub fn bare_text(t: &str) -> Script {
    vec![
        Step::Chunk(json!({"choices":[{"delta":{"content": t}}]})),
        Step::Chunk(json!({"choices":[{"delta":{},"finish_reason":"stop"}]})),
    ]
}

pub fn is_summary_request(body: &Value) -> bool {
    let last = body["messages"].as_array().and_then(|m| m.last()).map(|m| m["content"].to_string()).unwrap_or_default();
    body["messages"][0]["content"].as_str().is_some_and(|c| c.starts_with("You are a context summarization agent")) || last.contains("[Context compaction, requested by bp")
}

/// Text streamed slowly, piece by piece.
pub fn slow_text(pieces: &[&str], gap: Duration) -> Script {
    let mut s = Vec::new();
    for p in pieces {
        s.push(Step::Chunk(json!({"choices":[{"delta":{"content": p}}]})));
        s.push(Step::Sleep(gap));
    }
    s.push(Step::Chunk(json!({"choices":[{"delta":{},"finish_reason":"stop"}]})));
    s
}

/// One tool call.
pub fn call(id: &str, name: &str, args: Value) -> Script {
    vec![
        Step::Chunk(json!({"choices":[{"delta":{"reasoning_content":"thinking"}}]})),
        Step::Chunk(json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":id,"type":"function","function":{"name":name,"arguments":args.to_string()}}]}}]})),
        Step::Chunk(json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":20,"completion_tokens":5}})),
    ]
}

pub fn status(code: u16, body: &str) -> Script {
    vec![Step::Status(code, body.into())]
}

pub fn model(base_url: &str) -> Model {
    let (info, _) = Registry::builtin().resolve("deepseek-v4.1-flash");
    Model {
        provider: Provider { name: "mock".into(), base_url: base_url.into(), api_key: Some("k".into()), headers: Default::default(), api: Default::default(), codex_client: false },
        compat: detect_compat("mock", base_url, "deepseek-v4.1-flash"),
        info,
    }
}

/// The user texts of a request body, in order.
pub fn user_texts(body: &Value) -> Vec<String> {
    body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| m["role"] == "user")
        .map(|m| m["content"].as_str().map(str::to_string).unwrap_or_else(|| m["content"].to_string()))
        .collect()
}

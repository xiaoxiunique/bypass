//! Anthropic Messages (`/v1/messages`), as Claude Code speaks it.
//!
//! The prompt cache is explicit here: breakpoints (`cache_control`) go on
//! the system prompt's fixed part, the last tool, and the last two user
//! turns — the four the API allows — so each request reads what the
//! previous one wrote, and a new session reads the fixed part an earlier
//! one wrote, whatever directory or day it starts in.
//! Thinking comes back signed and is handed back as it came (a thinking
//! part whose signature is `SIGNATURE_PREFIX` + the signature), which tool
//! use with thinking requires.

use crate::chat_compat::{
    parse_retry_after, LlmError, Model, Request, Response, FIRST_BYTE, STREAM_IDLE,
};
use crate::json_repair::parse_lenient;
use crate::models::{ThinkingFormat, ThinkingLevel};
use bp_types::{Delta, Message, Part, RawToolCall, Role, StopReason, Usage};
use futures::StreamExt;
use serde_json::{json, Map, Value};
use tokio_util::sync::CancellationToken;

/// A thinking part's signature from Anthropic, and a redacted one's data.
pub const SIGNATURE_PREFIX: &str = "anthropic:";
pub const REDACTED_PREFIX: &str = "anthropic-redacted:";
/// Where the per-session part of a system prompt starts (bp-core's
/// environment block opens with it): working directory, date, instructions.
/// What comes before is the same for every session of a model.
pub const ENV_HEAD: &str = "You are powered by the model named";

pub fn messages_url(base: &str) -> String {
    let b = base.trim_end_matches('/');
    if b.ends_with("/messages") {
        b.to_string()
    } else if b.ends_with("/v1") {
        format!("{b}/messages")
    } else {
        format!("{b}/v1/messages")
    }
}

fn cached() -> Value {
    json!({"type": "ephemeral"})
}

/// The request body. Public for tests.
pub fn build_body(model: &Model, req: &Request) -> Value {
    let info = &model.info;
    let thinking = info.effective_thinking(req.thinking);
    let mut body = Map::new();
    body.insert("model".into(), json!(info.id));
    let mut max_tokens = req
        .max_tokens
        .unwrap_or_else(|| info.max_output.min(32_000));
    if !req.system.is_empty() {
        // The breakpoint closes the fixed part, so other sessions share it;
        // the rest is cached by the user-turn breakpoints after it.
        let blocks = match req.system.find(ENV_HEAD) {
            Some(i) if i > 0 => json!([
                {"type": "text", "text": &req.system[..i], "cache_control": cached()},
                {"type": "text", "text": &req.system[i..]}
            ]),
            _ => json!([{"type": "text", "text": req.system, "cache_control": cached()}]),
        };
        body.insert("system".into(), blocks);
    }
    let mut messages = convert_messages(model, req);
    // Breakpoints on the last two user turns: this request writes the
    // newest, the next one reads it.
    let users: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| m["role"] == "user")
        .map(|(i, _)| i)
        .rev()
        .take(2)
        .collect();
    for i in users {
        if let Some(last) = messages[i]["content"]
            .as_array_mut()
            .and_then(|c| c.last_mut())
        {
            last["cache_control"] = cached();
        }
    }
    body.insert(
        "messages".into(),
        Value::Array(std::mem::take(&mut messages)),
    );
    if !req.tools.is_empty() {
        let mut tools: Vec<Value> = req.tools.iter().map(|t| json!({"name": t.name, "description": t.description, "input_schema": t.parameters})).collect();
        if let Some(last) = tools.last_mut() {
            last["cache_control"] = cached();
        }
        body.insert("tools".into(), Value::Array(tools));
    }
    if info.reasoning && thinking != ThinkingLevel::Off {
        let wire = info
            .thinking_levels
            .get(&thinking)
            .cloned()
            .unwrap_or_else(|| thinking.as_str().to_string());
        if model.compat.thinking_format == ThinkingFormat::AnthropicAdaptive {
            // Newer models omit the thinking text unless asked for its
            // summary (the signature alone comes back).
            body.insert(
                "thinking".into(),
                json!({"type": "adaptive", "display": "summarized"}),
            );
            body.insert("output_config".into(), json!({"effort": wire}));
        } else {
            let budget: u64 = wire.parse().unwrap_or(8_000);
            // The budget must leave room for the answer.
            max_tokens = max_tokens.max(budget + 4_096);
            body.insert(
                "thinking".into(),
                json!({"type": "enabled", "budget_tokens": budget}),
            );
        }
    }
    body.insert("max_tokens".into(), json!(max_tokens));
    body.insert("stream".into(), json!(true));
    Value::Object(body)
}

/// Tool ids Anthropic accepts: letters, digits, `_` and `-`.
fn tool_id(id: &str) -> String {
    let s: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if s.is_empty() {
        "toolu_0".into()
    } else {
        s
    }
}

/// Messages alternate user / assistant: tool results are user content,
/// and consecutive turns of one role merge.
fn convert_messages(model: &Model, req: &Request) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let mut push = |role: &str, blocks: Vec<Value>| {
        if blocks.is_empty() {
            return;
        }
        match out.last_mut() {
            Some(last) if last["role"] == role => last["content"]
                .as_array_mut()
                .expect("content")
                .extend(blocks),
            _ => out.push(json!({"role": role, "content": blocks})),
        }
    };
    for m in req.messages {
        match m.role {
            Role::System | Role::User => {
                let mut blocks = Vec::new();
                for p in &m.parts {
                    match p {
                        Part::Text { text } if !text.trim().is_empty() => blocks.push(json!({"type": "text", "text": text})),
                        Part::Image { path, mime } if model.info.vision => match crate::read_image(path) {
                            Ok(bytes) => blocks.push(json!({"type": "image", "source": {"type": "base64", "media_type": mime, "data": crate::chat_compat::base64(&bytes)}})),
                            Err(e) => blocks.push(json!({"type": "text", "text": format!("[image {path} unreadable: {e}]")})),
                        },
                        Part::Image { path, .. } => blocks.push(json!({"type": "text", "text": crate::image_note(path)})),
                        _ => {}
                    }
                }
                push("user", blocks);
            }
            Role::Assistant => {
                // Another model's thinking is history, not ours to hand
                // back signed: plain text instead.
                let foreign = m.meta.model.as_deref().is_some_and(|x| x != model.info.id);
                let mut blocks = Vec::new();
                for p in &m.parts {
                    match p {
                        Part::Thinking { text, signature } => {
                            let sig = signature.as_deref().unwrap_or("");
                            if let (false, Some(s)) = (foreign, sig.strip_prefix(SIGNATURE_PREFIX))
                            {
                                blocks.push(
                                    json!({"type": "thinking", "thinking": text, "signature": s}),
                                );
                            } else if let (false, Some(d)) =
                                (foreign, sig.strip_prefix(REDACTED_PREFIX))
                            {
                                blocks.push(json!({"type": "redacted_thinking", "data": d}));
                            } else if !text.trim().is_empty() && foreign {
                                blocks.push(json!({"type": "text", "text": text}));
                            }
                        }
                        Part::Text { text } if !text.trim().is_empty() => {
                            blocks.push(json!({"type": "text", "text": text}))
                        }
                        Part::ToolCall { id, name, args } => {
                            let input = if args.is_object() {
                                args.clone()
                            } else {
                                json!({})
                            };
                            blocks.push(json!({"type": "tool_use", "id": tool_id(id), "name": name, "input": input}));
                        }
                        _ => {}
                    }
                }
                push("assistant", blocks);
            }
            Role::Tool => {
                let (text, images) = crate::tool_text(model, m);
                // Text alone stays a string, as before: an image is the only
                // reason to change how a result is written.
                let content = if images.is_empty() {
                    json!(text)
                } else {
                    let mut blocks = vec![json!({"type": "text", "text": text})];
                    for (path, mime) in images {
                        blocks.push(match crate::read_image(path) {
                            Ok(bytes) => json!({"type": "image", "source": {"type": "base64", "media_type": mime, "data": crate::chat_compat::base64(&bytes)}}),
                            Err(e) => json!({"type": "text", "text": format!("[image {path} unreadable: {e}]")}),
                        });
                    }
                    Value::Array(blocks)
                };
                let mut r = json!({"type": "tool_result", "tool_use_id": tool_id(m.tool_call_id.as_deref().unwrap_or("")), "content": content});
                if m.is_error {
                    r["is_error"] = json!(true);
                }
                push("user", vec![r]);
            }
        }
    }
    // The conversation must open with the user.
    if out.first().is_some_and(|m| m["role"] == "assistant") {
        out.insert(
            0,
            json!({"role": "user", "content": [{"type": "text", "text": "(continued)"}]}),
        );
    }
    out
}

/// One content block as it streams in.
enum Block {
    Text(String),
    Thinking {
        text: String,
        signature: String,
    },
    Redacted(String),
    Tool {
        id: String,
        name: String,
        json: String,
        slot: usize,
    },
}

/// Accumulates one streamed message, its blocks by index.
#[derive(Default)]
pub struct Assembler {
    blocks: Vec<(u64, Block)>,
    calls: usize,
    usage: Usage,
    stop: Option<String>,
    done: bool,
}

impl Assembler {
    fn block(&mut self, index: u64) -> Option<&mut Block> {
        self.blocks
            .iter_mut()
            .find(|(i, _)| *i == index)
            .map(|(_, b)| b)
    }

    pub fn feed(&mut self, ev: &Value, on: &mut dyn FnMut(Delta)) -> Result<(), LlmError> {
        let index = ev["index"].as_u64().unwrap_or(0);
        match ev["type"].as_str().unwrap_or("") {
            "message_start" => {
                let u = &ev["message"]["usage"];
                let n = |k: &str| u[k].as_u64().unwrap_or(0);
                self.usage.input = n("input_tokens");
                self.usage.cache_read = n("cache_read_input_tokens");
                self.usage.cache_write = n("cache_creation_input_tokens");
            }
            "content_block_start" => {
                let b = &ev["content_block"];
                let block = match b["type"].as_str() {
                    Some("thinking") => Block::Thinking {
                        text: String::new(),
                        signature: String::new(),
                    },
                    Some("redacted_thinking") => {
                        Block::Redacted(b["data"].as_str().unwrap_or("").to_string())
                    }
                    Some("tool_use") => {
                        let (id, name) = (
                            b["id"].as_str().unwrap_or("").to_string(),
                            b["name"].as_str().unwrap_or("").to_string(),
                        );
                        let slot = self.calls;
                        self.calls += 1;
                        on(Delta::ToolCall {
                            index: slot,
                            id: Some(id.clone()),
                            name: Some(name.clone()),
                            args: String::new(),
                        });
                        Block::Tool {
                            id,
                            name,
                            json: String::new(),
                            slot,
                        }
                    }
                    _ => Block::Text(String::new()),
                };
                self.blocks.push((index, block));
            }
            "content_block_delta" => {
                let d = &ev["delta"];
                match (d["type"].as_str(), self.block(index)) {
                    (Some("text_delta"), Some(Block::Text(t))) => {
                        let s = d["text"].as_str().unwrap_or("");
                        t.push_str(s);
                        on(Delta::Text {
                            text: s.to_string(),
                        });
                    }
                    (Some("thinking_delta"), Some(Block::Thinking { text, .. })) => {
                        let s = d["thinking"].as_str().unwrap_or("");
                        text.push_str(s);
                        on(Delta::Thinking {
                            text: s.to_string(),
                        });
                    }
                    (Some("signature_delta"), Some(Block::Thinking { signature, .. })) => {
                        signature.push_str(d["signature"].as_str().unwrap_or(""))
                    }
                    (Some("input_json_delta"), Some(Block::Tool { json, slot, .. })) => {
                        let s = d["partial_json"].as_str().unwrap_or("");
                        json.push_str(s);
                        let slot = *slot;
                        on(Delta::ToolCall {
                            index: slot,
                            id: None,
                            name: None,
                            args: s.to_string(),
                        });
                    }
                    _ => {}
                }
            }
            "message_delta" => {
                if let Some(s) = ev["delta"]["stop_reason"].as_str() {
                    self.stop = Some(s.to_string());
                }
                let u = &ev["usage"];
                if let Some(o) = u["output_tokens"].as_u64() {
                    self.usage.output = o;
                }
                if let Some(t) = u
                    .pointer("/output_tokens_details/thinking_tokens")
                    .and_then(Value::as_u64)
                {
                    self.usage.reasoning = t;
                }
            }
            "message_stop" => self.done = true,
            "error" => {
                let err = &ev["error"];
                let msg = err["message"]
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| err.to_string());
                return Err(crate::chat_compat::classify_stream_error(err, msg));
            }
            _ => {}
        }
        Ok(())
    }

    pub fn finish(self, model: &Model) -> Result<Response, LlmError> {
        if !self.done && self.stop.is_none() {
            return Err(LlmError::Stream("stream ended before message_stop".into()));
        }
        let mut parts = Vec::new();
        let mut bad = Vec::new();
        let mut n_calls = 0;
        for (_, b) in self.blocks {
            match b {
                Block::Text(t) if !t.is_empty() => parts.push(Part::Text { text: t }),
                Block::Text(_) => {}
                Block::Thinking { text, signature } => parts.push(Part::Thinking {
                    text,
                    signature: (!signature.is_empty())
                        .then(|| format!("{SIGNATURE_PREFIX}{signature}")),
                }),
                Block::Redacted(data) => parts.push(Part::Thinking {
                    text: String::new(),
                    signature: Some(format!("{REDACTED_PREFIX}{data}")),
                }),
                Block::Tool { id, name, json, .. } => {
                    n_calls += 1;
                    let args = if json.trim().is_empty() {
                        Some(json!({}))
                    } else {
                        parse_lenient(&json)
                    };
                    match args {
                        Some(a) if a.is_object() && !name.is_empty() => {
                            parts.push(Part::ToolCall { id, name, args: a })
                        }
                        _ => bad.push(RawToolCall {
                            id,
                            name,
                            arguments: json,
                        }),
                    }
                }
            }
        }
        let stop = match self.stop.as_deref() {
            Some("max_tokens") => StopReason::Length,
            Some("refusal") => {
                return Err(LlmError::Refused(
                    "the model declined to answer (stop_reason refusal)".into(),
                ))
            }
            _ if n_calls > 0 => StopReason::ToolUse,
            _ => StopReason::Stop,
        };
        let mut message = Message::assistant(parts);
        message.meta.provider = Some(model.provider.name.clone());
        message.meta.model = Some(model.info.id.clone());
        message.meta.api = Some("anthropic-messages".into());
        message.meta.usage = Some(self.usage);
        message.meta.stop_reason = Some(stop);
        Ok(Response {
            message,
            usage: self.usage,
            stop,
            bad_calls: bad,
        })
    }

    fn progress(&self) -> usize {
        self.blocks
            .iter()
            .map(|(_, b)| match b {
                Block::Text(t) => t.len(),
                Block::Thinking { text, .. } => text.len(),
                Block::Tool { name, json, .. } => name.len() + json.len(),
                Block::Redacted(r) => r.len(),
            })
            .sum()
    }

    fn preview(&self) -> (String, usize) {
        let mut text = String::new();
        let mut n = 0;
        for (_, b) in &self.blocks {
            match b {
                Block::Text(t) => {
                    text.push_str(t);
                    n += t.len();
                }
                Block::Thinking { text: t, .. } => n += t.len(),
                Block::Tool { json, .. } => n += json.len(),
                Block::Redacted(_) => {}
            }
        }
        (text.chars().take(200).collect(), n)
    }
}

/// Stream one message; the same contract as `chat_compat::stream`. The key
/// goes as `x-api-key`; a provider that wants a bearer token carries its
/// own `Authorization` header instead.
pub async fn stream(
    client: &reqwest::Client,
    model: &Model,
    req: &Request<'_>,
    cancel: &CancellationToken,
    preempt: Option<&CancellationToken>,
    on: &mut (dyn FnMut(Delta) + Send),
) -> Result<Response, LlmError> {
    let body = build_body(model, req);
    crate::dump(&body);
    let raw_body = serde_json::to_vec(&body).unwrap_or_default();
    crate::note_request_bytes(raw_body.len());
    let mut rb = client
        .post(messages_url(&model.provider.base_url))
        .header("content-type", "application/json")
        .body(raw_body)
        .header("anthropic-version", "2023-06-01")
        .header("anthropic-beta", "interleaved-thinking-2025-05-14")
        .header("accept", "text/event-stream");
    if let Some(k) = model.provider.api_key.as_deref().filter(|k| !k.is_empty()) {
        rb = rb.header("x-api-key", k);
    }
    rb = crate::opencode_headers(rb, model, req.session_id);
    for (k, v) in &model.provider.headers {
        rb = rb.header(k.as_str(), v.as_str());
    }
    let never = CancellationToken::new();
    let preempt = preempt.unwrap_or(&never);
    if cancel.is_cancelled() {
        return Err(LlmError::Aborted);
    }
    let resp = tokio::select! {
        r = rb.send() => r.map_err(|e| LlmError::Network(e.to_string()))?,
        _ = tokio::time::sleep(FIRST_BYTE) => return Err(LlmError::Stalled(FIRST_BYTE.as_secs())),
        _ = cancel.cancelled() => return Err(LlmError::Aborted),
        _ = preempt.cancelled() => return Err(LlmError::Preempted { text_preview: String::new(), output_chars: 0 }),
    };
    let status = resp.status();
    if !status.is_success() {
        let retry_after = parse_retry_after(resp.headers());
        let text = crate::chat_compat::read_error_body(resp, cancel, preempt).await?;
        if crate::chat_compat::is_overflow_status(status.as_u16(), &text) {
            return Err(LlmError::ContextOverflow(text));
        }
        return Err(LlmError::Http {
            status: status.as_u16(),
            body: text.chars().take(2000).collect(),
            retry_after,
        });
    }
    let mut asm = Assembler::default();
    let mut bytes = resp.bytes_stream();
    let mut buf: Vec<u8> = Vec::new();
    let mut progress = 0usize;
    let started = std::time::Instant::now();
    let mut quiet_since: Option<std::time::Instant> = None;
    loop {
        let (stall_limit, stall_elapsed) = if let Some(q) = quiet_since {
            (crate::chat_compat::STREAM_STALL, q.elapsed())
        } else if progress == 0 {
            (STREAM_IDLE, started.elapsed())
        } else {
            (crate::chat_compat::STREAM_STALL, std::time::Duration::ZERO)
        };
        let check_stall = quiet_since.is_some() || progress == 0;
        let next = tokio::select! {
            n = tokio::time::timeout(STREAM_IDLE, bytes.next()) => n,
            _ = tokio::time::sleep(stall_limit.saturating_sub(stall_elapsed)), if check_stall => {
                return Err(LlmError::Stalled(stall_limit.as_secs()));
            }
            _ = cancel.cancelled() => return Err(LlmError::Aborted),
            _ = preempt.cancelled() => {
                let (text_preview, output_chars) = asm.preview();
                return Err(LlmError::Preempted { text_preview, output_chars });
            }
        };
        match next {
            Err(_) => return Err(LlmError::Stream("stream idle for too long".into())),
            Ok(None) => break,
            Ok(Some(Err(e))) => return Err(LlmError::Network(e.to_string())),
            Ok(Some(Ok(b))) => buf.extend_from_slice(&b),
        }
        feed_lines(&mut buf, &mut asm, on)?;
        let said = asm.progress();
        if said > progress {
            progress = said;
            quiet_since = None;
        } else if progress > 0 {
            quiet_since.get_or_insert_with(std::time::Instant::now);
        }
        if asm.done {
            break;
        }
    }
    if !asm.done && !buf.is_empty() {
        buf.push(b'\n');
        feed_lines(&mut buf, &mut asm, on)?;
    }
    asm.finish(model)
}

fn feed_lines(
    buf: &mut Vec<u8>,
    asm: &mut Assembler,
    on: &mut dyn FnMut(Delta),
) -> Result<(), LlmError> {
    while let Some(nl) = buf.iter().position(|&b| b == b'\n') {
        let line: Vec<u8> = buf.drain(..=nl).collect();
        let line = String::from_utf8_lossy(&line);
        let trimmed = line.trim();
        let data = if let Some(d) = trimmed.strip_prefix("data:") {
            d.trim()
        } else if trimmed.starts_with('{') {
            trimmed
        } else {
            continue;
        };
        if let Ok(v) = serde_json::from_str::<Value>(data) {
            asm.feed(&v, on)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat_compat::{Provider, ToolSpec};
    use crate::models::{Api, Registry};

    fn model(id: &str) -> Model {
        let (info, compat) = Registry::builtin().resolve(id);
        let mut c = crate::models::Compat::default();
        if let Some(o) = &compat {
            c.apply(o);
        }
        Model {
            provider: Provider {
                name: "work".into(),
                base_url: "https://relay.example".into(),
                api_key: None,
                headers: Default::default(),
                api: Api::Anthropic,
                codex_client: false,
            },
            compat: c,
            info,
        }
    }

    #[test]
    fn signed_thinking_text_and_calls_assemble() {
        let mut a = Assembler::default();
        let mut deltas = Vec::new();
        for ev in [
            json!({"type": "message_start", "message": {"usage": {"input_tokens": 3, "cache_read_input_tokens": 5383, "cache_creation_input_tokens": 16}}}),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "plan"}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "SIG"}}),
            json!({"type": "content_block_start", "index": 1, "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 1, "delta": {"type": "text_delta", "text": "Reading."}}),
            json!({"type": "content_block_start", "index": 2, "content_block": {"type": "tool_use", "id": "toolu_1", "name": "read", "input": {}}}),
            json!({"type": "content_block_delta", "index": 2, "delta": {"type": "input_json_delta", "partial_json": "{\"filePath\":"}}),
            json!({"type": "content_block_delta", "index": 2, "delta": {"type": "input_json_delta", "partial_json": "\"a\"}"}}),
            json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 40}}),
            json!({"type": "message_stop"}),
        ] {
            a.feed(&ev, &mut |d| deltas.push(d)).unwrap();
        }
        let r = a.finish(&model("claude-opus-5-5")).unwrap();
        assert_eq!(r.stop, StopReason::ToolUse);
        assert_eq!(
            r.usage,
            Usage {
                input: 3,
                output: 40,
                cache_read: 5383,
                cache_write: 16,
                reasoning: 0
            }
        );
        match &r.message.parts[..] {
            [Part::Thinking { text, signature }, Part::Text { text: t }, Part::ToolCall { id, args, .. }] =>
            {
                assert_eq!(
                    (text.as_str(), signature.as_deref(), t.as_str(), id.as_str()),
                    ("plan", Some("anthropic:SIG"), "Reading.", "toolu_1")
                );
                assert_eq!(args["filePath"], "a");
            }
            other => panic!("{other:?}"),
        }
        let mut b = Assembler::default();
        assert!(matches!(b.feed(&json!({"type": "error", "error": {"type": "invalid_request_error", "message": "prompt is too long: 250000 tokens"}}), &mut |_| {}), Err(LlmError::ContextOverflow(_))));
    }

    #[test]
    fn a_tool_results_image_rides_inside_the_tool_result() {
        let path = std::env::temp_dir().join(format!("bp-anthropic-tool-image-{}.png", std::process::id()));
        std::fs::write(&path, b"PNGDATA").unwrap();
        let path_s = path.to_str().unwrap();
        let mut res = Message::tool_result("call_1", "read", "Image read successfully".into(), false);
        res.parts.push(Part::Image { path: path_s.into(), mime: "image/png".into() });
        let msgs = [
            Message::user("look"),
            Message::assistant(vec![Part::ToolCall { id: "call_1".into(), name: "read".into(), args: json!({"filePath": path_s}) }]),
            res,
        ];
        let req = Request { system: "sys", messages: &msgs, tools: &[], thinking: None, session_id: None, max_tokens: None };
        let mut m = model("claude-opus-5-5");
        m.info.vision = true;
        let b = build_body(&m, &req);
        let r = &b["messages"][2]["content"][0];
        assert_eq!(r["type"], "tool_result");
        assert_eq!(r["content"][0], json!({"type": "text", "text": "Image read successfully"}));
        assert_eq!(r["content"][1]["source"], json!({"type": "base64", "media_type": "image/png", "data": crate::chat_compat::base64(b"PNGDATA")}));
        m.info.vision = false;
        let b = build_body(&m, &req);
        assert_eq!(b["messages"][2]["content"][0]["content"], format!("Image read successfully\n[image: {path_s} — this model cannot see images]"));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn the_fixed_part_of_the_system_prompt_is_a_breakpoint_of_its_own() {
        let system = format!("You are bp.\n{ENV_HEAD} m.\n  Working directory: /tmp/x");
        let req = Request { system: &system, messages: &[Message::user("hi")], tools: &[], thinking: None, session_id: None, max_tokens: None };
        let b = build_body(&model("claude-opus-5-5"), &req);
        assert_eq!(b["system"][0], json!({"type": "text", "text": "You are bp.\n", "cache_control": {"type": "ephemeral"}}));
        assert_eq!(b["system"][1], json!({"type": "text", "text": format!("{ENV_HEAD} m.\n  Working directory: /tmp/x")}));
        let req = Request { system: "sys", ..req };
        assert_eq!(build_body(&model("claude-opus-5-5"), &req)["system"], json!([{"type": "text", "text": "sys", "cache_control": {"type": "ephemeral"}}]));
    }

    #[test]
    fn history_becomes_alternating_turns_with_cache_breakpoints() {
        let m = model("claude-opus-5-5");
        let mut a = Message::assistant(vec![
            Part::Thinking {
                text: "plan".into(),
                signature: Some("anthropic:SIG".into()),
            },
            Part::ToolCall {
                id: "call.1".into(),
                name: "read".into(),
                args: json!({"filePath": "a"}),
            },
            Part::ToolCall {
                id: "call_2".into(),
                name: "read".into(),
                args: json!({"filePath": "b"}),
            },
        ]);
        a.meta.model = Some("claude-opus-5-5".into());
        let msgs = [
            Message::user("go"),
            a,
            Message::tool_result("call.1", "read", "A".into(), false),
            Message::tool_result("call_2", "read", "B".into(), true),
            Message::user("and now?"),
        ];
        let tools = [ToolSpec {
            name: "read".into(),
            description: "Read".into(),
            parameters: json!({"type": "object"}),
        }];
        let req = Request {
            system: "sys",
            messages: &msgs,
            tools: &tools,
            thinking: Some(ThinkingLevel::High),
            session_id: None,
            max_tokens: None,
        };
        let b = build_body(&m, &req);
        let ms = b["messages"].as_array().unwrap();
        assert_eq!(
            ms.iter()
                .map(|m| m["role"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["user", "assistant", "user"],
            "tool results and the next prompt merge into one user turn"
        );
        assert_eq!(
            ms[1]["content"][0],
            json!({"type": "thinking", "thinking": "plan", "signature": "SIG"})
        );
        assert_eq!(ms[1]["content"][1]["id"], "call_1");
        let last = ms[2]["content"].as_array().unwrap();
        assert_eq!(
            (
                last[0]["tool_use_id"].as_str(),
                last[1]["is_error"].as_bool(),
                last[2]["text"].as_str()
            ),
            (Some("call_1"), Some(true), Some("and now?"))
        );
        assert_eq!(last[2]["cache_control"]["type"], "ephemeral");
        assert_eq!(
            ms[0]["content"][0]["cache_control"]["type"], "ephemeral",
            "the turn before is a breakpoint too"
        );
        assert_eq!(b["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(b["tools"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(
            (
                b["thinking"]["type"].as_str(),
                b["output_config"]["effort"].as_str()
            ),
            (Some("adaptive"), Some("high"))
        );
        assert_eq!(
            b["thinking"]["display"], "summarized",
            "else Opus 5.5 sends its thinking empty"
        );
        let haiku = build_body(&model("claude-haiku-4-5-20251001"), &req);
        assert_eq!(haiku["thinking"]["type"], "enabled");
        assert!(
            haiku["max_tokens"].as_u64().unwrap()
                > haiku["thinking"]["budget_tokens"].as_u64().unwrap()
        );
        assert_eq!(
            messages_url("https://sub.example"),
            "https://sub.example/v1/messages"
        );
        assert_eq!(
            messages_url("https://x.example/v1/"),
            "https://x.example/v1/messages"
        );
    }
}

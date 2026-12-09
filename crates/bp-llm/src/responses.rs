//! OpenAI Responses, as Codex speaks it (`wire_api = "responses"`): GPT
//! models from OpenAI and the relays in front of it.
//!
//! As in Codex, nothing is stored server-side (`store: false`): every
//! request carries the whole conversation, and the model's reasoning comes
//! back encrypted (`reasoning.encrypted_content`) so the next request can
//! hand it back. It is kept in the message as a thinking part whose
//! signature is `REASONING_PREFIX` + the encrypted blob; the summary the
//! model streams is the part's text.

use crate::chat_compat::{
    parse_retry_after, LlmError, Model, Request, Response, FIRST_BYTE, STREAM_IDLE,
};
use crate::json_repair::parse_lenient;
use crate::models::ThinkingLevel;
use bp_types::{Delta, Message, Part, RawToolCall, Role, StopReason, Usage};
use futures::StreamExt;
use serde_json::{json, Map, Value};
use tokio_util::sync::CancellationToken;

/// A thinking part's signature that holds encrypted Responses reasoning.
pub const REASONING_PREFIX: &str = "openai-responses:";

pub fn responses_url(base: &str) -> String {
    let b = base.trim_end_matches('/');
    if b.ends_with("/responses") {
        b.to_string()
    } else {
        format!("{b}/responses")
    }
}

/// The request body. Public for tests and `--dump-request`.
pub fn build_body(model: &Model, req: &Request) -> Value {
    let info = &model.info;
    let thinking = info.effective_thinking(req.thinking);
    let mut body = Map::new();
    body.insert("model".into(), json!(info.id));
    // As Codex does: `instructions` holds what every session shares, and the
    // environment onwards (`ENV_HEAD`: directory, date, project notes) opens
    // the input, so a new session starts on a prefix that is cached already.
    let (fixed, env) = match req.system.find(crate::anthropic::ENV_HEAD) {
        Some(i) if i > 0 => (&req.system[..i], Some(&req.system[i..])),
        _ => (req.system, None),
    };
    if !fixed.is_empty() {
        body.insert("instructions".into(), json!(fixed));
    }
    let mut input = convert_messages(model, req);
    if let Some(env) = env {
        input.insert(0, json!({"role": "developer", "content": env}));
    }
    body.insert("input".into(), Value::Array(input));
    if !req.tools.is_empty() {
        let tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| json!({"type": "function", "name": t.name, "description": t.description, "parameters": t.parameters, "strict": false}))
            .collect();
        body.insert("tools".into(), Value::Array(tools));
        body.insert("tool_choice".into(), json!("auto"));
        body.insert("parallel_tool_calls".into(), json!(true));
    }
    body.insert("stream".into(), json!(true));
    body.insert("store".into(), json!(false));
    if info.reasoning && thinking != ThinkingLevel::Off {
        let effort = info
            .thinking_levels
            .get(&thinking)
            .cloned()
            .unwrap_or_else(|| thinking.as_str().to_string());
        body.insert(
            "reasoning".into(),
            json!({"effort": effort, "summary": "auto"}),
        );
        body.insert("include".into(), json!(["reasoning.encrypted_content"]));
    }
    if let Some(n) = req.max_tokens {
        body.insert("max_output_tokens".into(), json!(n));
    }
    // The cache key routes requests that share a prefix to the same cache.
    // Keyed by the fixed part (instructions and tools) rather than by
    // session, so a new session lands where the earlier ones left it.
    if req.session_id.is_some() {
        let fixed = format!("{}{}", body.get("instructions").unwrap_or(&Value::Null), body.get("tools").unwrap_or(&Value::Null));
        let h = fixed.bytes().fold(0xcbf29ce484222325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3));
        body.insert("prompt_cache_key".into(), json!(format!("bp-{h:016x}")));
    }
    Value::Object(body)
}

fn convert_messages(model: &Model, req: &Request) -> Vec<Value> {
    let mut out = Vec::with_capacity(req.messages.len());
    // The images on tool results follow the run of outputs as a user message:
    // a relay need not take an array as `output`.
    let mut tool_images: Vec<(&str, &str)> = Vec::new();
    let flush = |out: &mut Vec<Value>, images: &mut Vec<(&str, &str)>| {
        if images.is_empty() {
            return;
        }
        let mut parts = vec![json!({"type": "input_text", "text": "(the image from the tool result above)"})];
        for (path, mime) in images.drain(..) {
            parts.push(match crate::read_image(path) {
                Ok(bytes) => json!({"type": "input_image", "image_url": format!("data:{mime};base64,{}", crate::chat_compat::base64(&bytes))}),
                Err(e) => json!({"type": "input_text", "text": format!("[image {path} unreadable: {e}]")}),
            });
        }
        out.push(json!({"role": "user", "content": parts}));
    };
    for m in req.messages {
        if m.role != Role::Tool {
            flush(&mut out, &mut tool_images);
        }
        match m.role {
            Role::System => {
                let t = m.text();
                if !t.trim().is_empty() {
                    out.push(json!({"role": "developer", "content": t}));
                }
            }
            Role::User => {
                if let Some(c) = user_content(model, m) {
                    out.push(json!({"role": "user", "content": c}));
                }
            }
            Role::Assistant => {
                // Reasoning another model wrote is history, not ours to
                // hand back as reasoning: plain text instead.
                let foreign = m.meta.model.as_deref().is_some_and(|x| x != model.info.id);
                for p in &m.parts {
                    match p {
                        Part::Thinking { text, signature } => match signature
                            .as_deref()
                            .and_then(|s| s.strip_prefix(REASONING_PREFIX))
                        {
                            Some(enc) if !foreign => {
                                let summary: Vec<Value> = if text.trim().is_empty() {
                                    Vec::new()
                                } else {
                                    vec![json!({"type": "summary_text", "text": text})]
                                };
                                out.push(json!({"type": "reasoning", "summary": summary, "encrypted_content": enc}));
                            }
                            _ if foreign && !text.trim().is_empty() => {
                                out.push(assistant_text(text))
                            }
                            _ => {}
                        },
                        Part::Text { text } if !text.trim().is_empty() => {
                            out.push(assistant_text(text))
                        }
                        Part::ToolCall { id, name, args } => {
                            out.push(json!({"type": "function_call", "call_id": id, "name": name, "arguments": args.to_string()}));
                        }
                        _ => {}
                    }
                }
            }
            Role::Tool => {
                let (text, images) = crate::tool_text(model, m);
                tool_images.extend(images);
                out.push(json!({"type": "function_call_output", "call_id": m.tool_call_id.as_deref().unwrap_or(""), "output": text}));
            }
        }
    }
    flush(&mut out, &mut tool_images);
    out
}

fn assistant_text(text: &str) -> Value {
    json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": text}]})
}

fn user_content(model: &Model, m: &Message) -> Option<Value> {
    let mut parts = Vec::new();
    for p in &m.parts {
        match p {
            Part::Text { text } if !text.trim().is_empty() => {
                parts.push(json!({"type": "input_text", "text": text}))
            }
            Part::Image { path, mime } => {
                if model.info.vision {
                    match crate::read_image(path) {
                        Ok(bytes) => parts.push(json!({"type": "input_image", "image_url": format!("data:{mime};base64,{}", crate::chat_compat::base64(&bytes))})),
                        Err(e) => parts.push(json!({"type": "input_text", "text": format!("[image {path} unreadable: {e}]")})),
                    }
                } else {
                    parts.push(json!({"type": "input_text", "text": crate::image_note(path)}));
                }
            }
            _ => {}
        }
    }
    (!parts.is_empty()).then_some(Value::Array(parts))
}

/// One output item as it streams in.
enum Item {
    Reasoning {
        text: String,
        encrypted: Option<String>,
    },
    Text(String),
    Call {
        call_id: String,
        name: String,
        args: String,
        slot: usize,
    },
}

/// Accumulates one streamed response, its output items in order.
#[derive(Default)]
pub struct Assembler {
    items: Vec<(String, Item)>,
    calls: usize,
    usage: Option<Usage>,
    /// `completed`, or why it was not.
    end: Option<Result<(), String>>,
    incomplete: Option<String>,
}

impl Assembler {
    fn item(&mut self, id: &str) -> Option<&mut Item> {
        self.items
            .iter_mut()
            .rev()
            .find(|(i, _)| i == id)
            .map(|(_, it)| it)
    }

    /// Feed one parsed `data:` event; emits deltas.
    pub fn feed(&mut self, ev: &Value, on: &mut dyn FnMut(Delta)) -> Result<(), LlmError> {
        let kind = ev["type"].as_str().unwrap_or("");
        let id = ev["item_id"].as_str().unwrap_or("").to_string();
        match kind {
            "response.output_item.added" => self.added(&ev["item"], on),
            "response.output_text.delta" => {
                let d = ev["delta"].as_str().unwrap_or("");
                match self.item(&id) {
                    Some(Item::Text(t)) => t.push_str(d),
                    _ => self.items.push((id, Item::Text(d.to_string()))),
                }
                if !d.is_empty() {
                    on(Delta::Text {
                        text: d.to_string(),
                    });
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                let d = ev["delta"].as_str().unwrap_or("");
                match self.item(&id) {
                    Some(Item::Reasoning { text, .. }) => text.push_str(d),
                    _ => self.items.push((
                        id,
                        Item::Reasoning {
                            text: d.to_string(),
                            encrypted: None,
                        },
                    )),
                }
                if !d.is_empty() {
                    on(Delta::Thinking {
                        text: d.to_string(),
                    });
                }
            }
            // A new summary part: a paragraph break, as Codex shows it.
            "response.reasoning_summary_part.added"
                if ev["summary_index"].as_u64().unwrap_or(0) > 0 =>
            {
                if let Some(Item::Reasoning { text, .. }) = self.item(&id) {
                    text.push_str("\n\n");
                    on(Delta::Thinking {
                        text: "\n\n".into(),
                    });
                }
            }
            "response.function_call_arguments.delta" => {
                let d = ev["delta"].as_str().unwrap_or("");
                if let Some(Item::Call { args, slot, .. }) = self.item(&id) {
                    args.push_str(d);
                    let slot = *slot;
                    on(Delta::ToolCall {
                        index: slot,
                        id: None,
                        name: None,
                        args: d.to_string(),
                    });
                }
            }
            "response.output_item.done" => self.done(&ev["item"], on),
            "response.completed" => {
                self.usage = Some(parse_usage(&ev["response"]["usage"]));
                self.end = Some(Ok(()));
            }
            "response.incomplete" => {
                self.usage = Some(parse_usage(&ev["response"]["usage"]));
                self.incomplete = Some(
                    ev["response"]["incomplete_details"]["reason"]
                        .as_str()
                        .unwrap_or("incomplete")
                        .to_string(),
                );
                self.end = Some(Ok(()));
            }
            "response.failed" | "error" => {
                let e = if kind == "error" {
                    ev.get("error").filter(|v| v.is_object()).unwrap_or(ev)
                } else {
                    &ev["response"]["error"]
                };
                let msg = e["message"]
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| e.to_string());
                let err = crate::chat_compat::classify_stream_error(e, msg);
                if !err.retryable() {
                    return Err(err);
                }
                self.end = Some(Err(err.to_string()));
            }
            _ => {}
        }
        Ok(())
    }

    fn added(&mut self, it: &Value, on: &mut dyn FnMut(Delta)) {
        let id = it["id"].as_str().unwrap_or("").to_string();
        match it["type"].as_str() {
            Some("function_call") => {
                let (call_id, name) = (
                    it["call_id"].as_str().unwrap_or("").to_string(),
                    it["name"].as_str().unwrap_or("").to_string(),
                );
                let slot = self.calls;
                self.calls += 1;
                on(Delta::ToolCall {
                    index: slot,
                    id: Some(call_id.clone()),
                    name: Some(name.clone()),
                    args: String::new(),
                });
                self.items.push((
                    id,
                    Item::Call {
                        call_id,
                        name,
                        args: String::new(),
                        slot,
                    },
                ));
            }
            Some("reasoning") => self.items.push((
                id,
                Item::Reasoning {
                    text: String::new(),
                    encrypted: None,
                },
            )),
            Some("message") => self.items.push((id, Item::Text(String::new()))),
            _ => {}
        }
    }

    /// The finished item: fills in whatever no delta carried (some relays
    /// send function arguments only here).
    fn done(&mut self, it: &Value, on: &mut dyn FnMut(Delta)) {
        let id = it["id"].as_str().unwrap_or("").to_string();
        if self.item(&id).is_none() {
            self.added(it, on);
        }
        match (it["type"].as_str(), self.item(&id)) {
            (Some("function_call"), Some(Item::Call { args, slot, .. })) => {
                let full = it["arguments"].as_str().unwrap_or("");
                if args.is_empty() && !full.is_empty() {
                    *args = full.to_string();
                    let slot = *slot;
                    on(Delta::ToolCall {
                        index: slot,
                        id: None,
                        name: None,
                        args: full.to_string(),
                    });
                }
            }
            (Some("reasoning"), Some(Item::Reasoning { text, encrypted })) => {
                *encrypted = it["encrypted_content"].as_str().map(str::to_string);
                if text.is_empty() {
                    let summary: Vec<&str> = it["summary"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|s| s["text"].as_str())
                        .collect();
                    *text = summary.join("\n\n");
                }
            }
            (Some("message"), Some(Item::Text(t))) if t.is_empty() => {
                let full: String = it["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|c| c["text"].as_str())
                    .collect();
                if !full.is_empty() {
                    on(Delta::Text { text: full.clone() });
                    *t = full;
                }
            }
            _ => {}
        }
    }

    pub fn finish(self, model: &Model) -> Result<Response, LlmError> {
        match &self.end {
            None => {
                return Err(LlmError::Stream(
                    "stream ended before response.completed".into(),
                ))
            }
            Some(Err(msg)) => return Err(LlmError::Stream(msg.clone())),
            Some(Ok(())) => {}
        }
        if self.incomplete.as_deref() == Some("content_filter") {
            return Err(LlmError::Refused(
                "the provider stopped the answer (content_filter)".into(),
            ));
        }
        let mut parts = Vec::new();
        let mut bad = Vec::new();
        let mut n_calls = 0;
        for (_, it) in self.items {
            match it {
                Item::Reasoning { text, encrypted } => {
                    if !text.is_empty() || encrypted.is_some() {
                        parts.push(Part::Thinking {
                            text,
                            signature: encrypted.map(|e| format!("{REASONING_PREFIX}{e}")),
                        });
                    }
                }
                Item::Text(t) if !t.is_empty() => parts.push(Part::Text { text: t }),
                Item::Text(_) => {}
                Item::Call {
                    call_id,
                    name,
                    args,
                    ..
                } => {
                    n_calls += 1;
                    let args_v = if args.trim().is_empty() {
                        Some(json!({}))
                    } else {
                        parse_lenient(&args)
                    };
                    match args_v {
                        Some(a) if a.is_object() && !name.is_empty() => {
                            parts.push(Part::ToolCall {
                                id: call_id,
                                name,
                                args: a,
                            })
                        }
                        _ => bad.push(RawToolCall {
                            id: call_id,
                            name,
                            arguments: args,
                        }),
                    }
                }
            }
        }
        let stop = match self.incomplete.as_deref() {
            Some("max_output_tokens") => StopReason::Length,
            Some(other) => return Err(LlmError::Stream(format!("response incomplete: {other}"))),
            None if n_calls > 0 => StopReason::ToolUse,
            None => StopReason::Stop,
        };
        let mut message = Message::assistant(parts);
        message.meta.provider = Some(model.provider.name.clone());
        message.meta.model = Some(model.info.id.clone());
        message.meta.api = Some("openai-responses".into());
        message.meta.usage = self.usage;
        message.meta.stop_reason = Some(stop);
        Ok(Response {
            message,
            usage: self.usage.unwrap_or_default(),
            stop,
            bad_calls: bad,
        })
    }

    fn progress(&self) -> usize {
        self.items
            .iter()
            .map(|(_, it)| match it {
                Item::Text(t) => t.len(),
                Item::Reasoning { text, .. } => text.len(),
                Item::Call { name, args, .. } => name.len() + args.len(),
            })
            .sum()
    }

    fn preview(&self) -> (String, usize) {
        let mut text = String::new();
        let mut n = 0;
        for (_, it) in &self.items {
            match it {
                Item::Text(t) => {
                    text.push_str(t);
                    n += t.len();
                }
                Item::Reasoning { text: t, .. } => n += t.len(),
                Item::Call { args, .. } => n += args.len(),
            }
        }
        (text.chars().take(200).collect(), n)
    }
}

pub fn parse_usage(u: &Value) -> Usage {
    let n = |p: &str| u.pointer(p).and_then(Value::as_u64).unwrap_or(0);
    let cache_read = n("/input_tokens_details/cached_tokens");
    let cache_write = n("/input_tokens_details/cache_write_tokens");
    Usage {
        input: n("/input_tokens").saturating_sub(cache_read + cache_write),
        output: n("/output_tokens"),
        cache_read,
        cache_write,
        reasoning: n("/output_tokens_details/reasoning_tokens"),
    }
}

/// What the official Codex CLI sends, for a ChatGPT/Codex relay that takes
/// nothing else, sent only to a provider set `codex_client`. `codex_cli_rs`
/// is Codex's originator; the version tracks a recent Codex release.
const CODEX_CLIENT_HEADERS: &[(&str, &str)] = &[
    ("originator", "codex_cli_rs"),
    ("user-agent", "codex_cli_rs/0.156.1 (bp)"),
    ("openai-beta", "responses=experimental"),
];

/// A stable-per-process id for the Codex metadata header, shaped like the
/// UUID Codex sends. Generated once; its only job is to be present.
fn install_id() -> &'static str {
    use std::sync::OnceLock;
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| {
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let p = std::process::id() as u128;
        let h = t ^ (p << 64) ^ (p.wrapping_mul(0x9e3779b97f4a7c15));
        let b = h.to_be_bytes();
        format!(
            "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
        )
    })
}

/// The Codex CLI's headers, for a provider set `codex_client`: a relay
/// fronting a ChatGPT/Codex account may take only requests that look like
/// Codex's (a bare one is a 403), its turn metadata included (plain
/// metadata; a per-process installation id and the session stand in for
/// Codex's). None otherwise, and none the provider's own `headers` set.
fn codex_headers(p: &crate::chat_compat::Provider, session: Option<&str>) -> Vec<(String, String)> {
    if !p.codex_client {
        return Vec::new();
    }
    let set: std::collections::HashSet<String> = p.headers.keys().map(|k| k.to_ascii_lowercase()).collect();
    let meta = serde_json::json!({
        "installation_id": install_id(),
        "session_id": session.unwrap_or_default(),
        "originator": "codex_cli_rs",
    });
    CODEX_CLIENT_HEADERS
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .chain([("x-codex-turn-metadata".to_string(), meta.to_string())])
        .filter(|(k, _)| !set.contains(k))
        .collect()
}

/// Stream one response; the same contract as `chat_compat::stream`.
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
        .post(responses_url(&model.provider.base_url))
        .header("content-type", "application/json")
        .body(raw_body)
        .header("accept", "text/event-stream");
    if let Some(k) = model.provider.api_key.as_deref().filter(|k| !k.is_empty()) {
        rb = rb.bearer_auth(k);
    }
    if let Some(id) = req.session_id {
        rb = rb.header("session_id", id);
    }
    rb = crate::opencode_headers(rb, model, req.session_id);
    for (k, v) in codex_headers(&model.provider, req.session_id) {
        rb = rb.header(k, v);
    }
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
        if asm.end.is_some() {
            break;
        }
    }
    if asm.end.is_none() && !buf.is_empty() {
        buf.push(b'\n');
        feed_lines(&mut buf, &mut asm, on)?;
    }
    asm.finish(model)
}

/// Whole `data:` lines out of `buf` into the assembler (`event:` lines are
/// redundant: every payload names its type).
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
        if data.is_empty() || data == "[DONE]" {
            continue;
        }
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

    fn model() -> Model {
        let (info, _) = Registry::builtin().resolve("gpt-5.6-sol");
        Model {
            provider: Provider {
                name: "relay".into(),
                base_url: "https://relay.example".into(),
                api_key: None,
                headers: Default::default(),
                api: Api::Responses,
                codex_client: false,
            },
            compat: Default::default(),
            info,
        }
    }

    #[test]
    fn a_tool_results_image_follows_the_outputs_as_a_user_message() {
        let path = std::env::temp_dir().join(format!("bp-responses-tool-image-{}.png", std::process::id()));
        std::fs::write(&path, b"PNGDATA").unwrap();
        let path_s = path.to_str().unwrap();
        let mut res = Message::tool_result("call_a", "read", "Image read successfully".into(), false);
        res.parts.push(Part::Image { path: path_s.into(), mime: "image/png".into() });
        let msgs = vec![
            Message::user("look"),
            Message::assistant(vec![
                Part::ToolCall { id: "call_a".into(), name: "read".into(), args: json!({"filePath": path_s}) },
                Part::ToolCall { id: "call_b".into(), name: "read".into(), args: json!({"filePath": "b"}) },
            ]),
            res,
            Message::tool_result("call_b", "read", "B".into(), false),
        ];
        let req = Request { messages: &msgs, ..Default::default() };
        let mut m = model();
        m.info.vision = true;
        let input = build_body(&m, &req)["input"].as_array().unwrap().clone();
        let kinds: Vec<_> = input.iter().map(|i| i["type"].as_str().or(i["role"].as_str()).unwrap().to_string()).collect();
        assert_eq!(kinds, ["user", "function_call", "function_call", "function_call_output", "function_call_output", "user"]);
        assert_eq!(input[5]["content"][1], json!({"type": "input_image", "image_url": format!("data:image/png;base64,{}", crate::chat_compat::base64(b"PNGDATA"))}));
        m.info.vision = false;
        let input = build_body(&m, &req)["input"].as_array().unwrap().clone();
        assert_eq!(input.len(), 5);
        assert_eq!(input[3]["output"], format!("Image read successfully\n[image: {path_s} — this model cannot see images]"));
        std::fs::remove_file(&path).ok();
    }

    fn run(events: &[Value]) -> (Result<Response, LlmError>, Vec<Delta>) {
        let mut asm = Assembler::default();
        let mut deltas = Vec::new();
        for e in events {
            asm.feed(e, &mut |d| deltas.push(d)).unwrap();
        }
        (asm.finish(&model()), deltas)
    }

    #[test]
    fn reasoning_text_and_calls_assemble_in_order() {
        let (r, deltas) = run(&[
            json!({"type": "response.output_item.added", "item": {"type": "reasoning", "id": "rs_1"}}),
            json!({"type": "response.reasoning_summary_text.delta", "item_id": "rs_1", "delta": "**Plan**"}),
            json!({"type": "response.output_item.done", "item": {"type": "reasoning", "id": "rs_1", "summary": [{"type": "summary_text", "text": "**Plan**"}], "encrypted_content": "gAAA"}}),
            json!({"type": "response.output_item.added", "item": {"type": "message", "id": "msg_1"}}),
            json!({"type": "response.output_text.delta", "item_id": "msg_1", "delta": "Checking"}),
            // A relay that sends arguments only when the call is done.
            json!({"type": "response.output_item.added", "item": {"type": "function_call", "id": "fc_1", "call_id": "call_a", "name": "read", "arguments": ""}}),
            json!({"type": "response.output_item.done", "item": {"type": "function_call", "id": "fc_1", "call_id": "call_a", "name": "read", "arguments": "{\"filePath\":\"a\"}"}}),
            json!({"type": "response.output_item.added", "item": {"type": "function_call", "id": "fc_2", "call_id": "call_b", "name": "read", "arguments": ""}}),
            json!({"type": "response.function_call_arguments.delta", "item_id": "fc_2", "delta": "{\"filePath\":"}),
            json!({"type": "response.function_call_arguments.delta", "item_id": "fc_2", "delta": "\"b\"}"}),
            json!({"type": "response.output_item.done", "item": {"type": "function_call", "id": "fc_2", "call_id": "call_b", "name": "read", "arguments": "{\"filePath\":\"b\"}"}}),
            json!({"type": "response.completed", "response": {"usage": {"input_tokens": 100, "input_tokens_details": {"cached_tokens": 80}, "output_tokens": 20, "output_tokens_details": {"reasoning_tokens": 5}}}}),
        ]);
        let r = r.unwrap();
        assert_eq!(r.stop, StopReason::ToolUse);
        assert_eq!(
            r.usage,
            Usage {
                input: 20,
                output: 20,
                cache_read: 80,
                cache_write: 0,
                reasoning: 5
            }
        );
        match &r.message.parts[..] {
            [Part::Thinking { text, signature }, Part::Text { text: t }, Part::ToolCall { id: a, args: x, .. }, Part::ToolCall { id: b, args: y, .. }] =>
            {
                assert_eq!(
                    (text.as_str(), signature.as_deref(), t.as_str()),
                    ("**Plan**", Some("openai-responses:gAAA"), "Checking")
                );
                assert_eq!(
                    (
                        a.as_str(),
                        b.as_str(),
                        x["filePath"].as_str(),
                        y["filePath"].as_str()
                    ),
                    ("call_a", "call_b", Some("a"), Some("b"))
                );
            }
            other => panic!("{other:?}"),
        }
        let call_args: String = deltas
            .iter()
            .filter_map(|d| {
                if let Delta::ToolCall { index: 1, args, .. } = d {
                    Some(args.as_str())
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(call_args, "{\"filePath\":\"b\"}");
    }

    #[test]
    fn failures_and_cut_offs() {
        assert!(run(&[]).0.is_err(), "no response.completed");
        let mut asm = Assembler::default();
        let e = asm.feed(&json!({"type": "response.failed", "response": {"error": {"code": "context_length_exceeded", "message": "Your input exceeds the context window"}}}), &mut |_| {});
        assert!(matches!(e, Err(LlmError::ContextOverflow(_))));
        let (r, _) = run(&[
            json!({"type": "response.output_text.delta", "item_id": "m", "delta": "partial"}),
            json!({"type": "response.incomplete", "response": {"incomplete_details": {"reason": "max_output_tokens"}, "usage": {}}}),
        ]);
        assert_eq!(r.unwrap().stop, StopReason::Length);
    }

    #[test]
    fn history_round_trips_into_input_items() {
        let m = model();
        let mut a = Message::assistant(vec![
            Part::Thinking {
                text: "plan".into(),
                signature: Some("openai-responses:gAAA".into()),
            },
            Part::Text {
                text: "Reading.".into(),
            },
            Part::ToolCall {
                id: "call_a".into(),
                name: "read".into(),
                args: json!({"filePath": "a"}),
            },
        ]);
        a.meta.model = Some("gpt-5.6-sol".into());
        let mut other = Message::assistant(vec![
            Part::Thinking {
                text: "deepseek thoughts".into(),
                signature: Some("reasoning_content".into()),
            },
            Part::Text { text: "hi".into() },
        ]);
        other.meta.model = Some("deepseek-v4".into());
        let msgs = [
            Message::user("go"),
            a,
            Message::tool_result("call_a", "read", "contents".into(), false),
            other,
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
            session_id: Some("s1"),
            max_tokens: None,
        };
        let b = build_body(&m, &req);
        assert_eq!(b["instructions"], "sys");
        assert_eq!(b["store"], false);
        assert!(b["prompt_cache_key"].as_str().unwrap().starts_with("bp-"), "keyed by the fixed prefix, not the session");
        assert_eq!(b["reasoning"]["effort"], "high");
        assert_eq!(b["tools"][0]["name"], "read");
        assert!(b.get("max_output_tokens").is_none());
        let kinds: Vec<String> = b["input"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| {
                i["type"]
                    .as_str()
                    .unwrap_or(i["role"].as_str().unwrap_or(""))
                    .to_string()
            })
            .collect();
        assert_eq!(
            kinds,
            [
                "user",
                "reasoning",
                "message",
                "function_call",
                "function_call_output",
                "message",
                "message"
            ]
        );
        assert_eq!(b["input"][1]["encrypted_content"], "gAAA");
        assert_eq!(b["input"][3]["arguments"], "{\"filePath\":\"a\"}");
        assert_eq!(b["input"][5]["content"][0]["text"], "deepseek thoughts");
        assert_eq!(
            responses_url("https://relay.example/v1/"),
            "https://relay.example/v1/responses"
        );
    }

    #[test]
    fn the_environment_opens_the_input_and_instructions_stay_fixed() {
        let env = format!("{} m.\n  Working directory: /tmp/x", crate::anthropic::ENV_HEAD);
        let system = format!("You are bp.\n{env}");
        let msgs = [Message::user("hi")];
        let req = Request { system: &system, messages: &msgs, tools: &[], thinking: None, session_id: None, max_tokens: None };
        let b = build_body(&model(), &req);
        assert_eq!(b["instructions"], "You are bp.\n");
        assert_eq!(b["input"][0], json!({"role": "developer", "content": env}));
        assert_eq!(b["input"][1]["role"], "user");
    }
}

#[cfg(test)]
mod codex_header_tests {
    #[test]
    fn codex_client_headers_are_the_three_the_relay_wants() {
        let keys: Vec<&str> = super::CODEX_CLIENT_HEADERS
            .iter()
            .map(|(k, _)| *k)
            .collect();
        assert_eq!(keys, ["originator", "user-agent", "openai-beta"]);
        assert_eq!(super::CODEX_CLIENT_HEADERS[0].1, "codex_cli_rs");
        // keys are lowercase so a provider header overrides by case-insensitive name
        assert!(keys.iter().all(|k| k.chars().all(|c| !c.is_uppercase())));
    }

    #[test]
    fn only_a_provider_set_codex_client_presents_itself_as_codex() {
        let mut p = crate::chat_compat::Provider { name: "r".into(), base_url: "https://r.example".into(), api_key: None, headers: Default::default(), api: crate::models::Api::Responses, codex_client: false };
        assert!(super::codex_headers(&p, Some("s")).is_empty(), "bp is not Codex by default");
        p.codex_client = true;
        p.headers.insert("User-Agent".into(), "mine".into());
        let keys: Vec<String> = super::codex_headers(&p, Some("s")).into_iter().map(|(k, _)| k).collect();
        assert_eq!(keys, ["originator", "openai-beta", "x-codex-turn-metadata"], "the provider's own headers win");
    }

    #[test]
    fn the_install_id_is_a_stable_uuid_shape() {
        let a = super::install_id();
        assert_eq!(a, super::install_id(), "stable within the process");
        assert_eq!(a.len(), 36);
        assert_eq!(a.match_indices('-').count(), 4);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit() || c == '-'));
    }
}

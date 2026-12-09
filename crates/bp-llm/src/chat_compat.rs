//! OpenAI Chat Completions, as spoken by DeepSeek, Kimi, GLM, Qwen,
//! OpenRouter, Ollama and the gateways in front of them.

use crate::json_repair::parse_lenient;
use crate::models::{
    Compat, MaxTokensField, ModelInfo, ThinkingFormat, ThinkingLevel, ToolIdStyle,
};
use bp_types::{Delta, Message, Part, RawToolCall, Role, StopReason, Usage};
use futures::StreamExt;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// How long a stream may go silent before it is treated as dead.
pub(crate) const STREAM_IDLE: Duration = Duration::from_secs(180);
/// How long the server may take before answering at all. Generous next to the
/// seconds a prefill takes, and well under the quarter hour an OpenCode free
/// model can sit there when the egress IP is one it has burned.
pub(crate) const FIRST_BYTE: Duration = Duration::from_secs(120);

/// How long a stream that has already produced something may go on producing
/// nothing new — no text, no reasoning, no tool arguments — before it is called
/// stalled.
///
/// [`STREAM_IDLE`] cannot see this on its own: an upstream that has stopped
/// generating keeps the connection alive with SSE keep-alives, and a keep-alive
/// is still a byte. A generation that died and one that is still thinking look
/// the same from the socket, so this guard counts content. Normal generation
/// runs at a hundred tokens a second and more, so a minute and a half without a
/// word is unambiguous.
#[cfg(not(test))]
pub(crate) const STREAM_STALL: Duration = Duration::from_secs(90);
/// Long enough to test, short enough not to slow the suite.
#[cfg(test)]
pub(crate) const STREAM_STALL: Duration = Duration::from_millis(400);

#[derive(Debug, Clone)]
pub struct Provider {
    pub name: String,
    pub base_url: String,
    pub api_key: Option<String>,
    pub headers: BTreeMap<String, String>,
    /// The wire protocol it speaks.
    pub api: crate::models::Api,
    /// On Responses, present the request as the official Codex CLI does
    /// (`codex_client` in config.toml).
    pub codex_client: bool,
}

#[derive(Debug, Clone)]
pub struct Model {
    pub provider: Provider,
    pub info: ModelInfo,
    pub compat: Compat,
}

impl Model {
    pub fn label(&self) -> String {
        format!("{}/{}", self.provider.name, self.info.id)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Debug, Clone, Default)]
pub struct Request<'a> {
    pub system: &'a str,
    pub messages: &'a [Message],
    pub tools: &'a [ToolSpec],
    pub thinking: Option<ThinkingLevel>,
    pub session_id: Option<&'a str>,
    /// Cap on output tokens; `min(model.max_output, 32000)` when absent.
    pub max_tokens: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Response {
    pub message: Message,
    pub usage: Usage,
    pub stop: StopReason,
    /// Tool calls whose arguments did not parse even leniently.
    pub bad_calls: Vec<RawToolCall>,
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum LlmError {
    #[error("HTTP {status}: {body}")]
    Http {
        status: u16,
        body: String,
        retry_after: Option<Duration>,
    },
    #[error("network: {0}")]
    Network(String),
    /// The request went out and no answer came back: OpenCode's free tier
    /// leaves a burnt egress IP hanging rather than refusing it.
    #[error("no answer in {0}s")]
    Stalled(u64),
    #[error("context window exceeded: {0}")]
    ContextOverflow(String),
    #[error("stream: {0}")]
    Stream(String),
    /// The provider ended the answer on purpose (a content filter): asking
    /// again gets the same.
    #[error("refused: {0}")]
    Refused(String),
    #[error("aborted")]
    Aborted,
    /// A steer arrived; whatever was streamed is discarded.
    #[error("preempted")]
    Preempted {
        text_preview: String,
        output_chars: usize,
    },
}

impl LlmError {
    pub fn retryable(&self) -> bool {
        match self {
            LlmError::Http { status, .. } => *status == 429 || *status == 408 || *status >= 500,
            LlmError::Network(_) | LlmError::Stream(_) | LlmError::Stalled(_) => true,
            _ => false,
        }
    }

    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            LlmError::Http { retry_after, .. } => *retry_after,
            _ => None,
        }
    }
}

const OVERFLOW_PATTERNS: &[&str] = &[
    "context length",
    "context_length",
    "maximum context",
    "context window",
    "too many tokens",
    "prompt is too long",
    "prompt too long",
    "exceeds the context",
    "input length and max_tokens exceed",
    "exceeds the maximum number of tokens",
    "input is too long",
    "reduce the length",
    "超出最大",
    "上下文长度",
];

pub(crate) fn is_overflow(body: &str) -> bool {
    let l = body.to_ascii_lowercase();
    OVERFLOW_PATTERNS.iter().any(|p| l.contains(p))
}

/// Only treat an HTTP error as context overflow when the status code can
/// actually mean that — never on 429 rate limits ("too many tokens per
/// minute") or 401/403/404.
pub(crate) fn is_overflow_status(status: u16, body: &str) -> bool {
    if status == 413 {
        return true;
    }
    matches!(status, 400 | 422 | 500) && is_overflow(body)
}

/// Read an error response body without blocking forever or ignoring cancel.
pub(crate) async fn read_error_body(
    resp: reqwest::Response,
    cancel: &CancellationToken,
    preempt: &CancellationToken,
) -> Result<String, LlmError> {
    tokio::select! {
        r = tokio::time::timeout(Duration::from_secs(10), resp.text()) => {
            Ok(r.ok().and_then(Result::ok).unwrap_or_default())
        }
        _ = cancel.cancelled() => Err(LlmError::Aborted),
        _ = preempt.cancelled() => Err(LlmError::Preempted { text_preview: String::new(), output_chars: 0 }),
    }
}

/// Classify a provider error sent inside an HTTP 200 SSE stream: non-retryable
/// client/auth/quota errors become `Http(400)` so the retry loop stops.
pub(crate) fn classify_stream_error(err: &Value, msg: String) -> LlmError {
    if is_overflow(&msg) || err["code"] == "context_length_exceeded" {
        return LlmError::ContextOverflow(msg);
    }
    let kind = err
        .get("type")
        .or_else(|| err.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let code = err.get("code").and_then(Value::as_str).unwrap_or("");
    let non_retryable = matches!(
        kind,
        "invalid_request_error"
            | "authentication_error"
            | "permission_error"
            | "not_found_error"
            | "billing_error"
            | "insufficient_quota"
            | "content_policy_violation"
    ) || matches!(
        code,
        "invalid_api_key"
            | "insufficient_quota"
            | "invalid_request_error"
            | "content_policy_violation"
            | "model_not_found"
    );
    if non_retryable {
        LlmError::Http {
            status: 400,
            body: msg,
            retry_after: None,
        }
    } else {
        LlmError::Stream(msg)
    }
}

pub fn chat_url(base: &str) -> String {
    let b = base.trim_end_matches('/');
    if b.ends_with("/chat/completions") {
        b.to_string()
    } else {
        format!("{b}/chat/completions")
    }
}

/// The request body. Public for tests and `--dump-request`.
pub fn build_body(model: &Model, req: &Request) -> Value {
    let c = &model.compat;
    let info = &model.info;
    let thinking = info.effective_thinking(req.thinking);
    let mut body = Map::new();
    body.insert("model".into(), json!(info.id));
    body.insert(
        "messages".into(),
        Value::Array(convert_messages(model, req, thinking)),
    );
    body.insert("stream".into(), json!(true));
    if c.supports_usage_in_streaming {
        body.insert("stream_options".into(), json!({"include_usage": true}));
    }
    let has_history_calls = req.messages.iter().any(|m| m.tool_calls().next().is_some());
    if !req.tools.is_empty() {
        let tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| {
                let params = if c.schema_style == crate::models::SchemaStyle::NoRefSiblings {
                    normalize_schema(&t.parameters)
                } else {
                    t.parameters.clone()
                };
                let mut f =
                    json!({"name": t.name, "description": t.description, "parameters": params});
                if c.supports_strict {
                    f["strict"] = json!(false);
                }
                json!({"type": "function", "function": f})
            })
            .collect();
        body.insert("tools".into(), Value::Array(tools));
    } else if has_history_calls {
        // Some proxies reject tool history without a tools array.
        body.insert("tools".into(), json!([]));
    }
    if c.zai_tool_stream && !req.tools.is_empty() {
        body.insert("tool_stream".into(), json!(true));
    }
    let max_tokens = req
        .max_tokens
        .unwrap_or_else(|| info.max_output.min(32_000));
    let field = match c.max_tokens_field {
        MaxTokensField::MaxTokens => "max_tokens",
        MaxTokensField::MaxCompletionTokens => "max_completion_tokens",
    };
    body.insert(field.into(), json!(max_tokens));
    if c.supports_store {
        body.insert("store".into(), json!(false));
    }
    if info.reasoning {
        apply_thinking(&mut body, model, thinking);
    }
    let s = &info.sampling;
    if let Some(t) = s.temperature {
        body.insert("temperature".into(), json!(t));
    }
    if let Some(p) = s.top_p {
        body.insert("top_p".into(), json!(p));
    }
    if let Some(k) = s.top_k {
        body.insert("top_k".into(), json!(k));
    }
    if c.anthropic_cache_control || c.thinking_format == ThinkingFormat::OpenRouter {
        if let Some(id) = req.session_id {
            body.insert("prompt_cache_key".into(), json!(id));
        }
    }
    if c.thinking_format == ThinkingFormat::OpenRouter {
        body.insert("usage".into(), json!({"include": true}));
    }
    Value::Object(body)
}

fn apply_thinking(body: &mut Map<String, Value>, model: &Model, level: ThinkingLevel) {
    let c = &model.compat;
    let wire = model
        .info
        .thinking_levels
        .get(&level)
        .cloned()
        .unwrap_or_else(|| level.as_str().to_string());
    let on = level != ThinkingLevel::Off;
    match c.thinking_format {
        // A Claude model behind a chat-completions gateway: the gateway
        // maps the OpenAI field.
        ThinkingFormat::OpenAi | ThinkingFormat::AnthropicAdaptive => {
            // Off is only sent when the model names a wire value for it.
            if on || model.info.thinking_levels.contains_key(&ThinkingLevel::Off) {
                body.insert("reasoning_effort".into(), json!(wire));
            }
        }
        ThinkingFormat::AnthropicBudget => {
            // Behind a chat-completions gateway, send the effort level name
            // rather than the numeric Anthropic token budget.
            if on {
                body.insert("reasoning_effort".into(), json!(level.as_str()));
            }
        }
        ThinkingFormat::Deepseek => {
            body.insert(
                "thinking".into(),
                json!({"type": if on { "enabled" } else { "disabled" }}),
            );
            // An empty level is the API's default effort: sent as nothing.
            if on && c.supports_reasoning_effort && !wire.is_empty() {
                body.insert("reasoning_effort".into(), json!(wire));
            }
        }
        ThinkingFormat::Zai => {
            body.insert(
                "thinking".into(),
                if on {
                    json!({"type": "enabled", "clear_thinking": false})
                } else {
                    json!({"type": "disabled"})
                },
            );
            let active_levels = model
                .info
                .thinking_levels
                .keys()
                .filter(|&&l| l != ThinkingLevel::Off)
                .count();
            if on && c.supports_reasoning_effort && active_levels > 1 {
                body.insert("reasoning_effort".into(), json!(wire));
            }
        }
        ThinkingFormat::Qwen => {
            body.insert("enable_thinking".into(), json!(on));
        }
        ThinkingFormat::QwenTemplate => {
            body.insert(
                "chat_template_kwargs".into(),
                json!({"enable_thinking": on, "preserve_thinking": true}),
            );
        }
        ThinkingFormat::OpenRouter => {
            // OpenRouter normalizes effort itself; it wants level names, not
            // the underlying provider's wire values.
            let effort = if !on {
                "none"
            } else if level == ThinkingLevel::Max {
                "high"
            } else {
                level.as_str()
            };
            body.insert("reasoning".into(), json!({"effort": effort}));
        }
    }
}

/// Kimi: a `$ref` node keeps only the `$ref`; tuple `items` become the
/// first item's schema.
pub fn normalize_schema(v: &Value) -> Value {
    match v {
        Value::Object(m) => {
            if let Some(r) = m.get("$ref") {
                return json!({"$ref": r});
            }
            let mut out = Map::new();
            for (k, x) in m {
                let x = if k == "items" {
                    match x {
                        Value::Array(a) => a.first().map(normalize_schema).unwrap_or(json!({})),
                        other => normalize_schema(other),
                    }
                } else {
                    normalize_schema(x)
                };
                out.insert(k.clone(), x);
            }
            Value::Object(out)
        }
        Value::Array(a) => Value::Array(a.iter().map(normalize_schema).collect()),
        other => other.clone(),
    }
}

pub fn normalize_tool_id(id: &str, style: ToolIdStyle) -> String {
    match style {
        ToolIdStyle::Default => {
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
                "call_0".into()
            } else {
                s
            }
        }
        ToolIdStyle::Max40 => {
            let s = normalize_tool_id(id, ToolIdStyle::Default);
            s.chars().take(40).collect()
        }
        ToolIdStyle::Mistral9 => {
            let mut s: String = id
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .take(9)
                .collect();
            while s.len() < 9 {
                s.push('0');
            }
            s
        }
    }
}

fn convert_messages(model: &Model, req: &Request, thinking: ThinkingLevel) -> Vec<Value> {
    let c = &model.compat;
    // Screenshots stay in the history, and the API is stateless: without a
    // limit every turn re-sent all of them, which made one request 4 MiB while
    // its context was ~130k tokens. The last few stay — they are what the turn
    // is about — and the older ones go as a line.
    let total_images: usize = req
        .messages
        .iter()
        .map(|m| {
            m.parts
                .iter()
                .filter(|p| matches!(p, Part::Image { .. }))
                .count()
        })
        .sum();
    let mut seen_images = 0usize;
    let mut out = Vec::with_capacity(req.messages.len() + 1);
    // What every session shares is the system message; the environment
    // onwards (`ENV_HEAD`: directory, date, project notes) opens the first
    // user message instead, so a new session's request starts on a prefix
    // cached already: the system text and the tools after it.
    let (fixed, mut env) = match req.system.find(crate::anthropic::ENV_HEAD) {
        Some(i) if i > 0 => (&req.system[..i], Some(&req.system[i..])),
        _ => (req.system, None),
    };
    if !fixed.is_empty() {
        let role = if model.info.reasoning && c.supports_developer_role {
            "developer"
        } else {
            "system"
        };
        out.push(json!({"role": role, "content": clean(fixed)}));
    }
    let mut prev_was_tool = false;
    // A tool message carries text only, so the images on tool results follow
    // as a user message — once the run of results ends, since the results of
    // one assistant's calls must not be split.
    let mut tool_images: Vec<(&str, &str)> = Vec::new();
    let flush = |out: &mut Vec<Value>,
                 images: &mut Vec<(&str, &str)>,
                 prev_was_tool: &mut bool,
                 seen_images: &mut usize| {
        if images.is_empty() {
            return;
        }
        if *prev_was_tool && c.requires_assistant_after_tool {
            out.push(json!({"role": "assistant", "content": "Done."}));
        }
        let mut parts =
            vec![json!({"type": "text", "text": "(the image from the tool result above)"})];
        for (path, mime) in images.drain(..) {
            parts.push(image_part(path, mime, total_images, seen_images));
        }
        out.push(json!({"role": "user", "content": parts}));
        *prev_was_tool = false;
    };
    for m in req.messages {
        if m.role != Role::Tool {
            flush(
                &mut out,
                &mut tool_images,
                &mut prev_was_tool,
                &mut seen_images,
            );
        }
        match m.role {
            Role::System => {
                let t = m.text();
                if !t.trim().is_empty() {
                    out.push(json!({"role": "system", "content": clean(&t)}));
                }
                prev_was_tool = false;
            }
            Role::User => {
                if prev_was_tool && c.requires_assistant_after_tool {
                    out.push(json!({"role": "assistant", "content": "Done."}));
                }
                if let Some(mut v) = user_content(model, m, total_images, &mut seen_images) {
                    if let Some(e) = env.take() {
                        v = match v {
                            Value::Array(mut parts) => {
                                parts.insert(0, json!({"type": "text", "text": clean(e)}));
                                Value::Array(parts)
                            }
                            other => json!(format!("{}\n\n{}", clean(e), other.as_str().unwrap_or_default())),
                        };
                    }
                    out.push(json!({"role": "user", "content": v}));
                }
                prev_was_tool = false;
            }
            Role::Assistant => {
                let mut text = String::new();
                let mut reasoning: Option<(String, String)> = None;
                let mut calls = Vec::new();
                // Another model's reasoning is history, not ours to replay
                // as reasoning (Pi's transformMessages): plain text instead.
                let foreign = m.meta.model.as_deref().is_some_and(|x| x != model.info.id);
                for p in &m.parts {
                    match p {
                        Part::Thinking { text: t, .. } if foreign => {
                            if !t.trim().is_empty() {
                                if !text.is_empty() {
                                    text.push('\n');
                                }
                                text.push_str(t);
                            }
                        }
                        Part::Text { text: t } if !t.trim().is_empty() => {
                            if !text.is_empty() {
                                text.push('\n');
                            }
                            text.push_str(t);
                        }
                        Part::Thinking { text: t, signature } => {
                            // Encrypted Responses reasoning is no field name.
                            let field = signature
                                .clone()
                                .filter(|s| {
                                    ![
                                        crate::responses::REASONING_PREFIX,
                                        crate::anthropic::SIGNATURE_PREFIX,
                                        crate::anthropic::REDACTED_PREFIX,
                                    ]
                                    .iter()
                                    .any(|p| s.starts_with(p))
                                })
                                .unwrap_or_else(|| "reasoning_content".into());
                            match &mut reasoning {
                                Some((_, acc)) => acc.push_str(t),
                                None => reasoning = Some((field, t.clone())),
                            }
                        }
                        Part::ToolCall { id, name, args } => {
                            calls.push(json!({
                                "id": normalize_tool_id(id, c.tool_id_style),
                                "type": "function",
                                "function": {"name": name, "arguments": args.to_string()},
                            }));
                        }
                        _ => {}
                    }
                }
                if text.is_empty() && calls.is_empty() {
                    prev_was_tool = false;
                    continue;
                }
                let mut a = Map::new();
                a.insert("role".into(), json!("assistant"));
                a.insert("content".into(), json!(clean(&text)));
                if !calls.is_empty() {
                    a.insert("tool_calls".into(), Value::Array(calls));
                }
                let thinking_on = thinking != ThinkingLevel::Off;
                match reasoning {
                    Some((field, r)) if thinking_on || c.reasoning_on_assistant => {
                        a.insert(field, json!(clean(&r)));
                    }
                    _ if c.reasoning_on_assistant => {
                        a.insert("reasoning_content".into(), json!(""));
                    }
                    _ => {}
                }
                out.push(Value::Object(a));
                prev_was_tool = false;
            }
            Role::Tool => {
                let (text, images) = crate::tool_text(model, m);
                tool_images.extend(images);
                let mut t = json!({
                    "role": "tool",
                    "tool_call_id": normalize_tool_id(m.tool_call_id.as_deref().unwrap_or(""), c.tool_id_style),
                    "content": clean(&text),
                });
                if c.requires_tool_result_name {
                    t["name"] = json!(m.tool_name.clone().unwrap_or_default());
                }
                out.push(t);
                prev_was_tool = true;
            }
        }
    }
    flush(
        &mut out,
        &mut tool_images,
        &mut prev_was_tool,
        &mut seen_images,
    );
    out
}

/// Only the last [`KEEP_IMAGES`] screenshots go inline; the rest become a
/// short line, since the model has already seen them.
const KEEP_IMAGES: usize = 2;

fn image_part(path: &str, mime: &str, total: usize, seen: &mut usize) -> Value {
    *seen += 1;
    if total.saturating_sub(*seen) >= KEEP_IMAGES {
        return json!({"type": "text", "text": format!("[earlier image {path} omitted to keep the request small]")});
    }
    match crate::read_image(path) {
        Ok(bytes) => {
            json!({"type": "image_url", "image_url": {"url": format!("data:{mime};base64,{}", base64(&bytes))}})
        }
        Err(e) => json!({"type": "text", "text": format!("[image {path} unreadable: {e}]")}),
    }
}

fn user_content(
    model: &Model,
    m: &Message,
    total_images: usize,
    seen_images: &mut usize,
) -> Option<Value> {
    let has_image = m.parts.iter().any(|p| matches!(p, Part::Image { .. }));
    if !has_image {
        let t = m.text();
        return if t.trim().is_empty() {
            None
        } else {
            Some(json!(clean(&t)))
        };
    }
    let mut parts = Vec::new();
    for p in &m.parts {
        match p {
            Part::Text { text } if !text.trim().is_empty() => {
                parts.push(json!({"type": "text", "text": clean(text)}))
            }
            Part::Image { path, mime } => {
                if model.info.vision {
                    parts.push(image_part(path, mime, total_images, seen_images));
                } else {
                    parts.push(json!({"type": "text", "text": crate::image_note(path)}));
                }
            }
            _ => {}
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(Value::Array(parts))
    }
}

/// Lone surrogates cannot occur in a Rust `String`; strip NULs, which some
/// gateways reject.
fn clean(s: &str) -> String {
    if s.contains('\0') {
        s.replace('\0', "")
    } else {
        s.to_string()
    }
}

pub(crate) fn base64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

#[derive(Default)]
struct CallAcc {
    id: String,
    name: String,
    args: String,
}

/// Accumulates one streamed assistant message.
#[derive(Default)]
pub struct Assembler {
    text: String,
    thinking: String,
    thinking_field: Option<String>,
    calls: Vec<CallAcc>,
    by_index: BTreeMap<u64, usize>,
    usage: Option<Usage>,
    finish: Option<String>,
}

impl Assembler {
    /// Feed one parsed `data:` chunk; emits deltas.
    pub fn feed(&mut self, chunk: &Value, on: &mut dyn FnMut(Delta)) -> Result<(), LlmError> {
        if let Some(err) = chunk.get("error") {
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| err.to_string());
            return Err(classify_stream_error(err, msg));
        }
        if let Some(u) = chunk.get("usage").filter(|u| !u.is_null()) {
            self.usage = Some(parse_usage(u));
        }
        let Some(choices) = chunk.get("choices").and_then(Value::as_array) else {
            return Ok(());
        };
        for ch in choices {
            if let Some(u) = ch.get("usage").filter(|u| !u.is_null()) {
                if self.usage.is_none() {
                    self.usage = Some(parse_usage(u));
                }
            }
            if let Some(d) = ch.get("delta") {
                if let Some(t) = d.get("content").and_then(Value::as_str) {
                    if !t.is_empty() {
                        self.text.push_str(t);
                        on(Delta::Text {
                            text: t.to_string(),
                        });
                    }
                }
                // Some gateways send the same text under two names; keep to
                // the first field that carried any.
                let field = self.thinking_field.clone().or_else(|| {
                    ["reasoning_content", "reasoning", "reasoning_text"]
                        .into_iter()
                        .find(|f| {
                            d.get(*f)
                                .and_then(Value::as_str)
                                .is_some_and(|t| !t.is_empty())
                        })
                        .map(str::to_string)
                });
                if let Some(field) = field {
                    if let Some(t) = d
                        .get(&field)
                        .and_then(Value::as_str)
                        .filter(|t| !t.is_empty())
                    {
                        self.thinking.push_str(t);
                        on(Delta::Thinking {
                            text: t.to_string(),
                        });
                    }
                    self.thinking_field = Some(field);
                }
                if let Some(calls) = d.get("tool_calls").and_then(Value::as_array) {
                    for tc in calls {
                        self.feed_call(tc, on);
                    }
                }
            }
            if let Some(f) = ch.get("finish_reason").and_then(Value::as_str) {
                self.finish = Some(f.to_string());
            }
        }
        Ok(())
    }

    fn feed_call(&mut self, tc: &Value, on: &mut dyn FnMut(Delta)) {
        let id = tc
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let index = tc.get("index").and_then(Value::as_u64);
        let slot = match index.and_then(|i| self.by_index.get(&i).copied()) {
            Some(s)
                if id.is_some_and(|new_id| {
                    !self.calls[s].id.is_empty() && self.calls[s].id != new_id
                }) =>
            {
                // Some proxies reuse index 0 for parallel calls with distinct ids.
                let new_id = id.unwrap();
                let s = self
                    .calls
                    .iter()
                    .position(|c| c.id == new_id)
                    .unwrap_or_else(|| {
                        self.calls.push(CallAcc::default());
                        self.calls.len() - 1
                    });
                if let Some(i) = index {
                    self.by_index.insert(i, s);
                }
                s
            }
            Some(s) => s,
            None => match id.and_then(|id| self.calls.iter().position(|c| c.id == id)) {
                Some(s) => {
                    // Found by id: later chunks may carry only the index.
                    if let Some(i) = index {
                        self.by_index.entry(i).or_insert(s);
                    }
                    s
                }
                None if id.is_none() && index.is_none() && !self.calls.is_empty() => {
                    self.calls.len() - 1
                }
                None => {
                    self.calls.push(CallAcc::default());
                    let s = self.calls.len() - 1;
                    if let Some(i) = index {
                        self.by_index.insert(i, s);
                    }
                    s
                }
            },
        };
        let acc = &mut self.calls[slot];
        if acc.id.is_empty() {
            if let Some(id) = id {
                acc.id = id.to_string();
            }
        }
        let f = tc.get("function");
        let name = f
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        if acc.name.is_empty() {
            if let Some(n) = name {
                acc.name = n.to_string();
            }
        }
        let args = f
            .and_then(|f| f.get("arguments"))
            .and_then(Value::as_str)
            .unwrap_or("");
        acc.args.push_str(args);
        on(Delta::ToolCall {
            index: slot,
            id: id.map(str::to_string),
            name: name.map(str::to_string),
            args: args.to_string(),
        });
    }

    pub fn finish(self, model: &Model, supports_finish_reason: bool) -> Result<Response, LlmError> {
        let mut parts = Vec::new();
        if !self.thinking.is_empty() {
            parts.push(Part::Thinking {
                text: self.thinking,
                signature: self.thinking_field,
            });
        }
        if !self.text.is_empty() {
            parts.push(Part::Text { text: self.text });
        }
        let mut bad = Vec::new();
        let n_calls = self.calls.len();
        for (i, c) in self.calls.into_iter().enumerate() {
            let id = if c.id.is_empty() {
                format!("call_{i}")
            } else {
                c.id
            };
            match parse_lenient(&c.args) {
                Some(args) if args.is_object() && !c.name.is_empty() => {
                    parts.push(Part::ToolCall {
                        id,
                        name: c.name,
                        args,
                    })
                }
                _ => bad.push(RawToolCall {
                    id,
                    name: c.name,
                    arguments: c.args,
                }),
            }
        }
        let stop = match self.finish.as_deref() {
            Some("stop") | Some("end") | Some("end_turn") => {
                if n_calls > 0 {
                    StopReason::ToolUse
                } else {
                    StopReason::Stop
                }
            }
            Some("length") => StopReason::Length,
            Some("tool_calls") | Some("function_call") => StopReason::ToolUse,
            Some("content_filter") | Some("sensitive") => {
                return Err(LlmError::Refused(format!(
                    "the provider stopped the answer (finish_reason {})",
                    self.finish.as_deref().unwrap_or("")
                )));
            }
            Some(other) => {
                return Err(LlmError::Stream(format!("finish_reason {other}")));
            }
            None if !supports_finish_reason => {
                if n_calls > 0 {
                    StopReason::ToolUse
                } else {
                    StopReason::Stop
                }
            }
            None => {
                return Err(LlmError::Stream(
                    "stream ended without finish_reason".into(),
                ))
            }
        };
        let mut message = Message::assistant(parts);
        message.meta.provider = Some(model.provider.name.clone());
        message.meta.model = Some(model.info.id.clone());
        message.meta.api = Some("openai-completions".into());
        message.meta.usage = self.usage;
        message.meta.stop_reason = Some(stop);
        Ok(Response {
            message,
            usage: self.usage.unwrap_or_default(),
            stop,
            bad_calls: bad,
            // The caller's own header, read off the response it came from.
        })
    }

    /// How much the model has said so far — text, reasoning and tool arguments
    /// together. It only ever grows, so a stretch in which it does not change is
    /// a stretch in which nothing arrived but keep-alives.
    fn progress(&self) -> usize {
        self.text.len()
            + self.thinking.len()
            + self.calls.iter().map(|c| c.args.len()).sum::<usize>()
    }

    fn preview(&self) -> (String, usize) {
        let all = if self.text.is_empty() {
            &self.thinking
        } else {
            &self.text
        };
        (all.chars().take(200).collect(), self.progress())
    }
}

pub fn parse_usage(u: &Value) -> Usage {
    let n = |v: Option<&Value>| v.and_then(Value::as_u64).unwrap_or(0);
    let prompt = n(u.get("prompt_tokens"));
    let cache_read = u
        .pointer("/prompt_tokens_details/cached_tokens")
        .and_then(Value::as_u64)
        .or_else(|| u.get("prompt_cache_hit_tokens").and_then(Value::as_u64))
        .or_else(|| u.get("cached_tokens").and_then(Value::as_u64))
        .unwrap_or(0);
    let cache_write = n(u.pointer("/prompt_tokens_details/cache_write_tokens"));
    Usage {
        input: prompt.saturating_sub(cache_read + cache_write),
        output: n(u.get("completion_tokens")),
        cache_read,
        cache_write,
        reasoning: n(u.pointer("/completion_tokens_details/reasoning_tokens")),
    }
}

pub(crate) fn parse_retry_after(h: &reqwest::header::HeaderMap) -> Option<Duration> {
    if let Some(ms) = h.get("retry-after-ms").and_then(|v| v.to_str().ok()).and_then(|s| s.trim().parse::<f64>().ok()).filter(|v| v.is_finite()) {
        return Some(Duration::from_secs_f64((ms / 1000.0).clamp(0.0, 600.0)));
    }
    let v = h.get("retry-after")?.to_str().ok()?;
    let secs = v.trim().parse::<f64>().ok().filter(|s| s.is_finite())?;
    Some(Duration::from_secs_f64(secs.clamp(0.0, 600.0)))
}

/// Stream one completion. `on` receives deltas as they arrive. Cancelling
/// `cancel` aborts; cancelling `preempt` drops the response in favour of
/// newly steered input.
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
    let raw = serde_json::to_vec(&body).unwrap_or_default();
    crate::note_request_bytes(raw.len());
    let mut rb = client
        .post(chat_url(&model.provider.base_url))
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(raw);
    if let Some(k) = model.provider.api_key.as_deref().filter(|k| !k.is_empty()) {
        rb = rb.bearer_auth(k);
    }
    if let (Some(h), Some(id)) = (&model.compat.session_affinity_header, req.session_id) {
        rb = rb.header(h.as_str(), id);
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
        let text = read_error_body(resp, cancel, preempt).await?;
        if is_overflow_status(status.as_u16(), &text) {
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
    let mut done = false;
    // Once the model has said something, going quiet is a stall however many
    // keep-alives arrive ([`STREAM_STALL`]). Before it says anything, keep-alives
    // still cannot stretch prefill past [`STREAM_IDLE`].
    let mut progress = 0usize;
    let started = std::time::Instant::now();
    let mut quiet_since: Option<std::time::Instant> = None;
    while !done {
        let (stall_limit, stall_elapsed) = if let Some(q) = quiet_since {
            (STREAM_STALL, q.elapsed())
        } else if progress == 0 {
            (STREAM_IDLE, started.elapsed())
        } else {
            (STREAM_STALL, Duration::ZERO)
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
        let chunk = match next {
            Err(_) => return Err(LlmError::Stream("stream idle for too long".into())),
            Ok(None) => break,
            Ok(Some(Err(e))) => return Err(LlmError::Network(e.to_string())),
            Ok(Some(Ok(b))) => b,
        };
        buf.extend_from_slice(&chunk);
        feed_lines(&mut buf, &mut asm, &mut done, on)?;
        let said = asm.progress();
        if said > progress {
            progress = said;
            quiet_since = None;
        } else if progress > 0 {
            quiet_since.get_or_insert_with(std::time::Instant::now);
        }
    }
    // A last line the server sent without a newline before closing.
    if !done && !buf.is_empty() {
        buf.push(b'\n');
        feed_lines(&mut buf, &mut asm, &mut done, on)?;
    }
    asm.finish(model, model.compat.supports_finish_reason)
}

/// Feeds the complete lines in `buf` to the assembler, leaving any partial
/// last line; sets `done` at `[DONE]`.
fn feed_lines(
    buf: &mut Vec<u8>,
    asm: &mut Assembler,
    done: &mut bool,
    on: &mut (dyn FnMut(Delta) + Send),
) -> Result<(), LlmError> {
    {
        while let Some(pos) = buf.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = buf.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&line);
            let line = line.trim_end_matches(['\r', '\n']);
            if let Some(data) = line.strip_prefix("data:") {
                let data = data.trim_start();
                if data == "[DONE]" {
                    *done = true;
                    break;
                }
                if data.is_empty() {
                    continue;
                }
                match serde_json::from_str::<Value>(data) {
                    Ok(v) => asm.feed(&v, on)?,
                    Err(e) => tracing::debug!("unparsable SSE data ({e}): {data}"),
                }
            } else if line.starts_with('{') {
                // Some gateways answer an error as bare JSON with 200.
                if let Ok(v) = serde_json::from_str::<Value>(line) {
                    asm.feed(&v, on)?;
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{detect_compat, Registry};

    /// A server that answers one request with `pieces`, `gap` apart, then closes
    /// — or, with `close` false, holds the connection open and goes quiet, which
    /// is what a generation that stopped looked like from the socket.
    async fn fake_stream(pieces: Vec<&'static str>, gap: Duration, close: bool) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let mut head = [0u8; 8192];
            let _ = sock.read(&mut head).await; // the request; the answer ignores it
            let head =
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
            if sock.write_all(head.as_bytes()).await.is_err() {
                return;
            }
            for (i, piece) in pieces.iter().enumerate() {
                if i > 0 {
                    tokio::time::sleep(gap).await;
                }
                if sock.write_all(piece.as_bytes()).await.is_err() {
                    return;
                }
            }
            if close {
                return; // dropping the socket is the EOF that ends the answer
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        base
    }

    fn streaming_request() -> Request<'static> {
        Request {
            system: "be brief",
            messages: &[],
            tools: &[],
            thinking: None,
            session_id: None,
            max_tokens: Some(16),
        }
    }

    /// An upstream that answered, said a word, and then only sent keep-alives:
    /// `STREAM_IDLE` cannot see it (a keep-alive is a byte), so the guard that
    /// counts content has to be the one that notices.
    #[tokio::test]
    async fn a_stream_of_keep_alives_is_a_stall() {
        let mut pieces = vec!["data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n"];
        pieces.extend(std::iter::repeat_n("data: {\"choices\":[{\"delta\":{}}]}\n\n", 14));
        // 700ms of keep-alives against the test's 400ms window.
        let base = fake_stream(pieces, Duration::from_millis(50), false).await;
        let mut m = model();
        m.provider.base_url = base;
        let err = stream(
            &reqwest::Client::new(),
            &m,
            &streaming_request(),
            &CancellationToken::new(),
            None,
            &mut |_| {},
        )
        .await
        .expect_err("keep-alives are not progress");
        assert!(matches!(err, LlmError::Stalled(_)), "{err}");
    }

    /// The same guard must not cut a healthy answer that is merely unhurried.
    #[tokio::test]
    async fn content_that_keeps_arriving_is_not_a_stall() {
        let mut pieces: Vec<&'static str> = (0..8)
            .map(|_| "data: {\"choices\":[{\"delta\":{\"content\":\"a\"}}]}\n\n")
            .collect();
        pieces.push("data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n");
        // 150ms between pieces: quiet, but never quiet for the whole window.
        let base = fake_stream(pieces, Duration::from_millis(150), true).await;
        let mut m = model();
        m.provider.base_url = base;
        let out = stream(
            &reqwest::Client::new(),
            &m,
            &streaming_request(),
            &CancellationToken::new(),
            None,
            &mut |_| {},
        )
        .await
        .expect("content every 150ms is not a stall");
        assert_eq!(out.message.text(), "a".repeat(8));
    }

    fn model() -> Model {
        let (info, _) = Registry::builtin().resolve("deepseek-v4.1-flash");
        Model {
            provider: Provider {
                name: "gateway".into(),
                base_url: "https://api.example.com/v1".into(),
                api_key: None,
                headers: Default::default(),
                api: Default::default(),
                codex_client: false,
            },
            compat: detect_compat("gateway", "https://api.example.com/v1", "deepseek-v4.1-flash"),
            info,
        }
    }

    #[test]
    fn the_environment_opens_the_first_user_message() {
        let env = format!("{} m.\n  Working directory: /tmp/x", crate::anthropic::ENV_HEAD);
        let system = format!("You are bp.\n{env}");
        let msgs = vec![Message::user("hi"), Message::assistant(vec![Part::Text { text: "ok".into() }]), Message::user("more")];
        let req = Request { system: &system, messages: &msgs, ..Default::default() };
        let b = build_body(&model(), &req);
        let m = b["messages"].as_array().unwrap();
        assert_eq!((m[0]["role"].as_str(), m[0]["content"].as_str()), (Some("system"), Some("You are bp.\n")));
        assert_eq!(m[1]["content"], format!("{env}\n\nhi"));
        assert_eq!(m[3]["content"], "more", "only the first user message carries it");
    }

    #[test]
    fn body_for_deepseek_echoes_reasoning_and_uses_max_tokens() {
        let mut asst = Message::assistant(vec![
            Part::Thinking {
                text: "think".into(),
                signature: Some("reasoning_content".into()),
            },
            Part::ToolCall {
                id: "call_1".into(),
                name: "read".into(),
                args: json!({"path": "a"}),
            },
        ]);
        asst.meta.model = Some("deepseek-v4.1-flash".into());
        let msgs = vec![
            Message::user("hi"),
            asst,
            Message::tool_result("call_1", "read", "".into(), false),
            Message::assistant(vec![Part::Text {
                text: "done".into(),
            }]),
        ];
        let req = Request {
            system: "sys",
            messages: &msgs,
            ..Default::default()
        };
        let b = build_body(&model(), &req);
        assert_eq!(b["max_tokens"], 32000);
        assert!(b.get("store").is_none());
        assert_eq!(b["thinking"], json!({"type": "enabled"}));
        assert!(b.get("reasoning_effort").is_none(), "the default leaves the effort to the API");
        let high = build_body(&model(), &Request { thinking: Some(ThinkingLevel::High), ..req.clone() });
        assert_eq!(high["reasoning_effort"], "high");
        assert!(b.get("top_p").is_none());
        let m = b["messages"].as_array().unwrap();
        assert_eq!(m[0]["role"], "system");
        assert_eq!(m[2]["reasoning_content"], "think");
        assert_eq!(m[2]["content"], "");
        assert_eq!(m[3]["content"], "(no tool output)");
        // Assistant without thinking still carries an empty reasoning_content.
        assert_eq!(m[4]["reasoning_content"], "");
        // History has calls but no tools are offered: an empty array.
        assert_eq!(b["tools"], json!([]));
    }

    /// A `read` of a screenshot: the call, then its result with the image on it.
    fn image_tool_turn(path: &str) -> Vec<Message> {
        let mut asst = Message::assistant(vec![Part::ToolCall {
            id: "call_1".into(),
            name: "read".into(),
            args: json!({"path": path}),
        }]);
        asst.meta.model = Some("deepseek-v4.1-flash".into());
        let mut res =
            Message::tool_result("call_1", "read", "Image read successfully".into(), false);
        res.parts.push(Part::Image {
            path: path.into(),
            mime: "image/png".into(),
        });
        vec![Message::user("look"), asst, res]
    }

    #[test]
    fn a_tool_results_image_follows_it_as_a_user_message() {
        let path =
            std::env::temp_dir().join(format!("bp-chat-tool-image-{}.png", std::process::id()));
        std::fs::write(&path, b"PNGDATA").unwrap();
        let msgs = image_tool_turn(path.to_str().unwrap());
        let req = Request {
            messages: &msgs,
            ..Default::default()
        };
        let mut m = model();
        m.info.vision = true;
        let b = build_body(&m, &req);
        let out = b["messages"].as_array().unwrap();
        assert_eq!(out[2]["role"], "tool");
        assert_eq!(out[2]["content"], "Image read successfully");
        assert_eq!(out[3]["role"], "user");
        let url = out[3]["content"][1]["image_url"]["url"].as_str().unwrap();
        assert_eq!(url, format!("data:image/png;base64,{}", base64(b"PNGDATA")));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn a_model_without_vision_is_told_the_tool_results_image_is_unseen() {
        let msgs = image_tool_turn("/tmp/shot.png");
        let req = Request {
            messages: &msgs,
            ..Default::default()
        };
        let mut m = model();
        m.info.vision = false;
        let b = build_body(&m, &req);
        let out = b["messages"].as_array().unwrap();
        assert_eq!(out.len(), 3);
        assert_eq!(
            out[2]["content"],
            "Image read successfully\n[image: /tmp/shot.png — this model cannot see images]"
        );
    }

    #[test]
    fn thinking_off_disables() {
        let msgs = vec![Message::user("hi")];
        let req = Request {
            messages: &msgs,
            thinking: Some(ThinkingLevel::Off),
            ..Default::default()
        };
        let b = build_body(&model(), &req);
        assert_eq!(b["thinking"], json!({"type": "disabled"}));
        assert!(b.get("reasoning_effort").is_none());
    }

    #[test]
    fn assembler_joins_index_based_tool_deltas() {
        let mut a = Assembler::default();
        let mut deltas = Vec::new();
        let mut on = |d: Delta| deltas.push(d);
        for c in [
            json!({"choices":[{"delta":{"reasoning_content":"hm"}}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"read","arguments":"{\"pa"}}]}}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"th\":\"x\"}"}}]}}]}),
            json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":7,"prompt_cache_hit_tokens":60}}),
        ] {
            a.feed(&c, &mut on).unwrap();
        }
        let r = a.finish(&model(), true).unwrap();
        assert_eq!(r.stop, StopReason::ToolUse);
        assert_eq!(
            r.usage,
            Usage {
                input: 40,
                output: 7,
                cache_read: 60,
                cache_write: 0,
                reasoning: 0
            }
        );
        assert_eq!(
            r.message.parts[0],
            Part::Thinking {
                text: "hm".into(),
                signature: Some("reasoning_content".into())
            }
        );
        assert_eq!(
            r.message.parts[1],
            Part::ToolCall {
                id: "c1".into(),
                name: "read".into(),
                args: json!({"path":"x"})
            }
        );
        assert_eq!(deltas.len(), 3);
    }

    #[test]
    fn a_call_first_seen_by_id_keeps_later_index_only_chunks() {
        let mut a = Assembler::default();
        let mut on = |_d: Delta| {};
        for c in [
            json!({"choices":[{"delta":{"tool_calls":[{"id":"c1","function":{"name":"read","arguments":"{\"pa"}}]}}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"arguments":"th\":"}}]}}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"x\"}"}}]}}]}),
            json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
        ] {
            a.feed(&c, &mut on).unwrap();
        }
        let r = a.finish(&model(), true).unwrap();
        assert_eq!(
            r.message.parts,
            [Part::ToolCall {
                id: "c1".into(),
                name: "read".into(),
                args: json!({"path":"x"})
            }]
        );
    }

    #[test]
    fn a_content_filter_stop_is_not_retried() {
        let mut a = Assembler::default();
        let mut on = |_d: Delta| {};
        a.feed(
            &json!({"choices":[{"delta":{"content":"x"},"finish_reason":"content_filter"}]}),
            &mut on,
        )
        .unwrap();
        let e = a.finish(&model(), true).unwrap_err();
        assert!(matches!(e, LlmError::Refused(_)) && !e.retryable());
    }

    #[test]
    fn a_last_line_without_newline_is_read() {
        let mut a = Assembler::default();
        let mut done = false;
        let mut on = |_d: Delta| {};
        let mut buf = b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}".to_vec();
        feed_lines(&mut buf, &mut a, &mut done, &mut on).unwrap();
        assert!(!buf.is_empty(), "the unterminated line waits");
        buf.push(b'\n');
        feed_lines(&mut buf, &mut a, &mut done, &mut on).unwrap();
        let r = a.finish(&model(), true).unwrap();
        assert_eq!(r.stop, StopReason::Stop);
    }

    #[test]
    fn only_the_first_reasoning_field_counts() {
        let mut a = Assembler::default();
        let mut on = |_d: Delta| {};
        a.feed(&json!({"choices":[{"delta":{"reasoning":"a"}}]}), &mut on)
            .unwrap();
        a.feed(
            &json!({"choices":[{"delta":{"reasoning_content":"b","reasoning":"b"}}]}),
            &mut on,
        )
        .unwrap();
        a.feed(
            &json!({"choices":[{"delta":{"content":"x"},"finish_reason":"stop"}]}),
            &mut on,
        )
        .unwrap();
        let r = a.finish(&model(), true).unwrap();
        assert_eq!(
            r.message.parts[0],
            Part::Thinking {
                text: "ab".into(),
                signature: Some("reasoning".into())
            }
        );
    }

    #[test]
    fn error_chunk_detects_overflow() {
        let mut a = Assembler::default();
        let mut on = |_d: Delta| {};
        let e = a
            .feed(
                &json!({"error":{"message":"This model's maximum context length is 1000"}}),
                &mut on,
            )
            .unwrap_err();
        assert!(matches!(e, LlmError::ContextOverflow(_)));
    }

    #[test]
    fn kimi_schemas_lose_ref_siblings_and_tuples() {
        let s = json!({"type":"object","properties":{"a":{"$ref":"#/d","description":"x"},"t":{"type":"array","items":[{"type":"string"},{"type":"number"}]}}});
        let n = normalize_schema(&s);
        assert_eq!(n["properties"]["a"], json!({"$ref":"#/d"}));
        assert_eq!(n["properties"]["t"]["items"], json!({"type":"string"}));
    }

    #[test]
    fn foreign_reasoning_becomes_text() {
        let mut other = Message::assistant(vec![
            Part::Thinking {
                text: "pro thought".into(),
                signature: Some("reasoning_content".into()),
            },
            Part::Text {
                text: "answer".into(),
            },
        ]);
        other.meta.model = Some("deepseek-v4-pro-0813".into());
        let msgs = vec![Message::user("q"), other];
        let b = build_body(
            &model(),
            &Request {
                messages: &msgs,
                ..Default::default()
            },
        );
        let a = &b["messages"][1];
        assert_eq!(a["content"], "pro thought\nanswer");
        assert_eq!(a["reasoning_content"], "", "DeepSeek still needs the field");
    }

    fn other_model(provider: &str, url: &str, id: &str) -> Model {
        let (info, mc) = Registry::builtin().resolve(id);
        let mut compat = detect_compat(provider, url, id);
        if let Some(o) = mc {
            compat.apply(&o);
        }
        Model {
            provider: Provider {
                name: provider.into(),
                base_url: url.into(),
                api_key: None,
                headers: Default::default(),
                api: Default::default(),
                codex_client: false,
            },
            compat,
            info,
        }
    }

    #[test]
    fn other_families_get_their_wire_formats() {
        let msgs = vec![Message::user("hi")];
        let req = Request {
            messages: &msgs,
            ..Default::default()
        };
        let kimi = build_body(
            &other_model("moonshotai", "https://api.moonshot.ai/v1", "kimi-k2.6"),
            &req,
        );
        assert_eq!(kimi["thinking"], json!({"type": "enabled"}));
        assert!(kimi.get("reasoning_effort").is_none());
        assert_eq!(kimi["temperature"], 1.0);
        assert_eq!(kimi["top_p"], 0.95);
        let glm = build_body(
            &other_model("zai", "https://api.z.ai/api/coding/paas/v4", "glm-4.7"),
            &req,
        );
        assert_eq!(
            glm["thinking"],
            json!({"type": "enabled", "clear_thinking": false})
        );
        assert_eq!(glm["temperature"], 1.0);
        let qwen = build_body(
            &other_model(
                "alibaba",
                "https://dashscope.aliyuncs.com/compatible-mode/v1",
                "qwen3.5-flash",
            ),
            &req,
        );
        assert_eq!(qwen["enable_thinking"], true);
        let mm = build_body(
            &other_model("minimax", "https://api.minimax.io/v1", "MiniMax-M2.5"),
            &req,
        );
        assert_eq!(mm["top_k"], 40);
        let or = build_body(
            &other_model(
                "openrouter",
                "https://openrouter.ai/api/v1",
                "moonshotai/kimi-k2.6",
            ),
            &req,
        );
        assert_eq!(or["reasoning"], json!({"effort": "high"}));
    }

    #[test]
    fn tool_ids() {
        assert_eq!(
            normalize_tool_id("call|item.1", ToolIdStyle::Default),
            "call_item_1"
        );
        assert_eq!(normalize_tool_id("ab", ToolIdStyle::Mistral9), "ab0000000");
    }

    #[test]
    fn base64_matches_known_values() {
        assert_eq!(base64(b"hello"), "aGVsbG8=");
        assert_eq!(base64(b"ab"), "YWI=");
    }

    #[test]
    fn retry_after_rejects_nan_and_reads_ms() {
        let mut h = reqwest::header::HeaderMap::new();
        h.insert("retry-after", "NaN".parse().unwrap());
        assert_eq!(parse_retry_after(&h), None);
        h.insert("retry-after", "inf".parse().unwrap());
        assert_eq!(parse_retry_after(&h), None);
        h.insert("retry-after", "2.5".parse().unwrap());
        assert_eq!(parse_retry_after(&h), Some(Duration::from_millis(2500)));
        h.insert("retry-after-ms", "1500".parse().unwrap());
        assert_eq!(parse_retry_after(&h), Some(Duration::from_millis(1500)));
    }

    #[test]
    fn overflow_status_ignores_rate_limits_and_handles_413() {
        assert!(!is_overflow_status(429, "Rate limit reached: too many tokens per minute"));
        assert!(is_overflow_status(400, "input length and max_tokens exceed context limit"));
        assert!(is_overflow_status(413, "Payload Too Large"));
    }

    #[test]
    fn parallel_tool_calls_reusing_index_zero_do_not_corrupt_arguments() {
        let mut asm = Assembler::default();
        let mut on = |_: Delta| {};
        asm.feed(&json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "c1", "function": {"name": "read", "arguments": "{\"a\":1}"}}]}}]}), &mut on).unwrap();
        asm.feed(&json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "c2", "function": {"name": "read", "arguments": "{\"b\":2}"}}]}}]}), &mut on).unwrap();
        let r = asm.finish(&other_model("p", "https://x/v1", "gpt-5"), false).unwrap();
        let calls: Vec<_> = r.message.parts.iter().filter(|p| matches!(p, Part::ToolCall { .. })).collect();
        assert_eq!(calls.len(), 2);
    }

    #[test]
    fn glm_binary_thinking_does_not_emit_reasoning_effort() {
        let req = Request { system: "s", messages: &[], tools: &[], thinking: Some(ThinkingLevel::High), session_id: None, max_tokens: None };
        let glm = build_body(&other_model("zai", "https://api.z.ai/v1", "glm-5"), &req);
        assert!(glm.get("reasoning_effort").is_none(), "glm-5 should not send reasoning_effort: {glm}");
    }
}

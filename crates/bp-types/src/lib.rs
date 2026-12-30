//! Messages, parts, usage and events shared by every bp crate.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Part {
    Text {
        text: String,
    },
    /// `signature` names the field the provider streamed the reasoning in
    /// (`reasoning_content`, `reasoning`, ...), so it can be replayed under
    /// the same name.
    Thinking {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    /// Images are kept as a path; the bytes are read only when a request is
    /// built.
    Image {
        path: String,
        mime: String,
    },
    ToolCall {
        id: String,
        name: String,
        args: serde_json::Value,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    #[default]
    Stop,
    Length,
    ToolUse,
    Error,
    Aborted,
    /// A steer arrived mid-stream and the response was dropped.
    Preempted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Usage {
    /// Prompt tokens that were neither read from nor written to the cache.
    #[serde(default)]
    pub input: u64,
    #[serde(default)]
    pub output: u64,
    #[serde(default)]
    pub cache_read: u64,
    #[serde(default)]
    pub cache_write: u64,
    /// Part of `output` spent on reasoning.
    #[serde(default)]
    pub reasoning: u64,
}

impl Usage {
    /// How much of the context window the last request occupied.
    pub fn context_tokens(&self) -> u64 {
        self.input + self.cache_read + self.cache_write + self.output
    }

    pub fn add(&mut self, other: &Usage) {
        self.input += other.input;
        self.output += other.output;
        self.cache_read += other.cache_read;
        self.cache_write += other.cache_write;
        self.reasoning += other.reasoning;
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct MessageMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<StopReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub parts: Vec<Part>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_error: bool,
    /// Injected by bp (reminders and the like) rather than typed by the user.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub synthetic: bool,
    #[serde(default, skip_serializing_if = "is_default_meta")]
    pub meta: MessageMeta,
}

fn is_default_meta(m: &MessageMeta) -> bool {
    *m == MessageMeta::default()
}

impl Message {
    fn bare(role: Role, parts: Vec<Part>) -> Self {
        Message {
            role,
            parts,
            tool_call_id: None,
            tool_name: None,
            is_error: false,
            synthetic: false,
            meta: MessageMeta::default(),
        }
    }

    pub fn user(text: impl Into<String>) -> Self {
        Self::bare(Role::User, vec![Part::Text { text: text.into() }])
    }

    pub fn system(text: impl Into<String>) -> Self {
        Self::bare(Role::System, vec![Part::Text { text: text.into() }])
    }

    pub fn assistant(parts: Vec<Part>) -> Self {
        Self::bare(Role::Assistant, parts)
    }

    pub fn tool_result(call_id: &str, name: &str, output: String, is_error: bool) -> Self {
        let mut m = Self::bare(Role::Tool, vec![Part::Text { text: output }]);
        m.tool_call_id = Some(call_id.to_string());
        m.tool_name = Some(name.to_string());
        m.is_error = is_error;
        m
    }

    pub fn synthetic(mut self) -> Self {
        self.synthetic = true;
        self
    }

    /// All text parts joined, ignoring thinking and tool calls.
    pub fn text(&self) -> String {
        let mut out = String::new();
        for p in &self.parts {
            if let Part::Text { text } = p {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(text);
            }
        }
        out
    }

    pub fn tool_calls(&self) -> impl Iterator<Item = (&str, &str, &serde_json::Value)> {
        self.parts.iter().filter_map(|p| match p {
            Part::ToolCall { id, name, args } => Some((id.as_str(), name.as_str(), args)),
            _ => None,
        })
    }
}

/// A tool call as it arrives from the model, before its arguments are known
/// to parse.
#[derive(Debug, Clone, PartialEq)]
pub struct RawToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

/// Streaming deltas for one assistant message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Delta {
    Text { text: String },
    Thinking { text: String },
    ToolCall { index: usize, id: Option<String>, name: Option<String>, args: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnEndReason {
    Stop,
    Aborted,
    Error,
    MaxSteps,
    DoomLoop,
}

/// Session-level state, the one amux shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    Idle,
    Running,
    Waiting,
    Failed,
    Done,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    AgentStart,
    AgentEnd,
    /// A subagent was queued, progressed or finished (including isolated changes).
    Subagent { agent: serde_json::Value },
    /// Terminal result of one submission, including any pursuit and children.
    RunResult { #[serde(flatten)] result: serde_json::Value },
    TurnStart { turn_id: String },
    TurnEnd { turn_id: String, reason: TurnEndReason, usage: Usage, steps: u32, duration_ms: u64 },
    MessageStart { role: Role },
    MessageUpdate { delta: Delta },
    MessageEnd { message: Message },
    ToolExecutionStart { id: String, name: String, args: serde_json::Value },
    ToolExecutionUpdate { id: String, partial: String },
    ToolExecutionEnd {
        id: String,
        name: String,
        output: String,
        is_error: bool,
        duration_ms: u64,
        /// Tool details for UIs (never sent to the model).
        #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
        metadata: serde_json::Value,
    },
    CompactionStart { reason: String },
    /// `/goal` or `/auto` driving the work. `phase`: `start`; `check` (the
    /// judge is deciding after a turn); `step` (it sent the next
    /// instruction, in `message`); `pause` (interrupted: it resumes with
    /// the user's next message); `stop` (for good, `reason` says why).
    /// `mode` is `goal` or `auto`; `turn` counts the turns so far, out of
    /// `max_turns`.
    Auto {
        phase: String,
        mode: String,
        goal: String,
        turn: u32,
        #[serde(default)]
        max_turns: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    CompactionEnd {
        tokens_before: u64,
        tokens_after: u64,
        /// Retained messages that have transcript rows in the TUI.
        #[serde(default)]
        kept_visible_items: usize,
        /// What the summary request used (how much came from the cache).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<Usage>,
        /// The summary the conversation goes on from.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
    },
    RetryStart { attempt: u32, delay_ms: u64, error: String },
    RetryEnd,
    PendingUpdate { steers: Vec<PendingItem>, rejected: Vec<PendingItem>, queued: Vec<PendingItem> },
    UserMessage {
        client_id: Option<String>,
        text: String,
        /// Paths of the images that came with it.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<String>,
    },
    State { state: SessionState, message: Option<String> },
    /// The `question` tool is waiting for the user's answers.
    Question { id: String, questions: serde_json::Value },
    QuestionAnswered { id: String },
    Title { title: String },
    /// The session now uses this model (`provider/model`), thinking level
    /// and usable context.
    ModelChanged { model: String, thinking: String, context: u64 },
    Error { message: String },
    Notice { message: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingItem {
    pub client_id: String,
    pub text: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_tokens_counts_cache_and_output() {
        let u = Usage { input: 10, output: 5, cache_read: 100, cache_write: 1, reasoning: 2 };
        assert_eq!(u.context_tokens(), 116);
    }

    #[test]
    fn message_round_trips_without_default_fields() {
        let m = Message::user("hi");
        let s = serde_json::to_string(&m).unwrap();
        assert_eq!(s, r#"{"role":"user","parts":[{"type":"text","text":"hi"}]}"#);
        assert_eq!(serde_json::from_str::<Message>(&s).unwrap(), m);
    }
}

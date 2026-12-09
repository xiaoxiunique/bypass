//! Policy plugs into the loop here; the loop itself stays mechanism only.

use crate::tool::{ToolOutput, ToolRegistry};
use async_trait::async_trait;
use bp_llm::{Model, ThinkingLevel, ToolSpec};
use bp_types::{AgentEvent, Message, RawToolCall};
use serde_json::Value;

/// One sampling request about to be sent.
pub struct TurnRequest {
    pub system: String,
    pub tools: Vec<ToolSpec>,
    pub model: Model,
    pub thinking: Option<ThinkingLevel>,
    /// 1-based sampling step within the turn.
    pub step: u32,
    /// Messages appended for this request only, after the history
    /// (max-steps prefill and the like).
    pub tail: Vec<Message>,
}

pub struct ToolCallView<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub args: &'a Value,
    /// The assistant message the call belongs to.
    pub message: &'a Message,
    /// Index of this call's part in `message.parts`.
    pub part_index: usize,
}

pub enum ToolGate {
    Allow,
    /// Do not run; the text goes back to the model as an error result.
    Block(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnDecision {
    Default,
    End,
}

/// What a hook may see and change between sampling steps.
pub struct LoopState<'a> {
    pub messages: &'a mut Vec<Message>,
    pub step: u32,
    pub model: &'a Model,
}

#[async_trait]
pub trait Hooks: Send + Sync {
    /// The user message entering the context (typed, steered or queued).
    async fn on_user_message(&self, _m: &mut Message) {}
    async fn prepare_request(&self, _req: &mut TurnRequest, _history: &[Message]) {}
    /// Trim the history copy sent to the model.
    async fn transform_context(&self, _msgs: &mut Vec<Message>) {}
    async fn before_tool(&self, _call: &ToolCallView<'_>) -> ToolGate {
        ToolGate::Allow
    }
    async fn after_tool(&self, _call: &ToolCallView<'_>, _out: &mut ToolOutput) {}
    /// After a sampling step with tool calls, before the next one.
    async fn prepare_next_step(&self, _st: &mut LoopState<'_>) {}
    async fn finish_step(&self, _st: &LoopState<'_>) -> TurnDecision {
        TurnDecision::Default
    }
    /// A tool call whose name or arguments could not be used.
    fn repair_tool_call(&self, _bad: &RawToolCall, _tools: &ToolRegistry) -> Option<(String, Value)> {
        None
    }
    fn on_event(&self, _ev: &AgentEvent) {}
}

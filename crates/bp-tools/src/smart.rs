//! The smart layer's loop policies: generic output truncation,
//! doom-loop detection, tool-call repair, max steps. All plug in as hooks.

use async_trait::async_trait;
use bp_core::hooks::{Hooks, LoopState, ToolCallView, ToolGate, TurnDecision, TurnRequest};
use bp_core::tool::ToolRegistry;
use bp_core::{Tool, ToolCtx, ToolOutput};
use bp_types::{AgentEvent, Message, RawToolCall};
use serde_json::{json, Value};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

pub const MAX_LINES: usize = 2000;
pub const MAX_BYTES: usize = 50 * 1024;

/// Head-truncate tool output that did not limit itself, saving the full
/// text (OpenCode `tool/truncate.ts`).
pub struct Truncation {
    pub dir: PathBuf,
    pub has_task_tool: bool,
}

pub fn truncate_head(text: &str, max_lines: usize, max_bytes: usize) -> Option<(String, usize, &'static str)> {
    let lines: Vec<&str> = text.split('\n').collect();
    if lines.len() <= max_lines && text.len() <= max_bytes {
        return None;
    }
    let mut out = Vec::new();
    let mut bytes = 0;
    let mut hit_bytes = false;
    for (i, l) in lines.iter().enumerate() {
        if i >= max_lines {
            break;
        }
        let size = l.len() + usize::from(i > 0);
        if bytes + size > max_bytes {
            hit_bytes = true;
            break;
        }
        out.push(*l);
        bytes += size;
    }
    let (removed, unit) = if hit_bytes { (text.len() - bytes, "bytes") } else { (lines.len() - out.len(), "lines") };
    Some((out.join("\n"), removed, unit))
}

#[async_trait]
impl Hooks for Truncation {
    async fn after_tool(&self, _call: &ToolCallView<'_>, out: &mut ToolOutput) {
        if out.truncated {
            return;
        }
        let Some((preview, removed, unit)) = truncate_head(&out.text, MAX_LINES, MAX_BYTES) else { return };
        let _ = std::fs::create_dir_all(&self.dir);
        let file = self.dir.join(format!("tool_{}", crate::bash::rand_suffix()));
        if let Ok(mut f) = std::fs::File::create(&file) {
            let _ = f.write_all(out.text.as_bytes());
        }
        let hint = if self.has_task_tool {
            format!("The tool call succeeded but the output was truncated. Full output saved to: {}\nUse the Task tool to have explore agent process this file with Grep and Read (with offset/limit). Do NOT read the full file yourself - delegate to save context.", file.display())
        } else {
            format!("The tool call succeeded but the output was truncated. Full output saved to: {}\nUse Grep to search the full content or Read with offset/limit to view specific sections.", file.display())
        };
        out.text = format!("{preview}\n\n...{removed} {unit} truncated...\n\n{hint}");
        out.truncated = true;
    }
}

/// Delete truncated-output files older than seven days.
pub fn sweep_truncations(dir: &std::path::Path) {
    let cutoff = std::time::SystemTime::now() - std::time::Duration::from_secs(7 * 24 * 3600);
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t < cutoff) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// The same tool with the same arguments, `threshold` times running: stop
/// it and tell the model. OpenCode only looks inside one assistant message;
/// bp also catches the loop across consecutive steps.
pub struct DoomLoop {
    pub threshold: usize,
    recent: Mutex<Vec<(String, Value)>>,
}

impl DoomLoop {
    pub fn new(threshold: usize) -> Self {
        DoomLoop { threshold: threshold.max(2), recent: Mutex::new(Vec::new()) }
    }
}

#[async_trait]
impl Hooks for DoomLoop {
    async fn on_user_message(&self, _m: &mut Message) {
        self.recent.lock().unwrap().clear();
    }
    async fn before_tool(&self, call: &ToolCallView<'_>) -> ToolGate {
        let mut r = self.recent.lock().unwrap();
        r.push((call.name.to_string(), call.args.clone()));
        let n = r.len();
        if n >= self.threshold && r[n - self.threshold..].iter().all(|(name, args)| name == call.name && args == call.args) {
            return ToolGate::Block(format!(
                "You have called {} with identical arguments {} times. Stop and reconsider your approach.",
                call.name, self.threshold
            ));
        }
        if n > 32 {
            r.drain(..n - 32);
        }
        ToolGate::Allow
    }
}

/// OpenCode's `experimental_repairToolCall`: a lowercased name that exists,
/// else the hidden `invalid` tool.
pub struct Repair;

#[async_trait]
impl Hooks for Repair {
    fn repair_tool_call(&self, bad: &RawToolCall, tools: &ToolRegistry) -> Option<(String, Value)> {
        let lower = bad.name.to_ascii_lowercase();
        let name = if !tools.contains(&bad.name) && tools.contains(&lower) { lower } else { bad.name.clone() };
        if tools.contains(&name) {
            if let Some(args) = bp_llm::json_repair::parse_lenient(&bad.arguments).filter(Value::is_object) {
                return Some((name, args));
            }
        }
        let error = if !tools.contains(&name) {
            format!("unknown tool `{}`; available: {}", bad.name, tools.names().join(", "))
        } else {
            format!("arguments are not a JSON object: {}", bp_core::agent::truncate(&bad.arguments, 200))
        };
        Some(("invalid".into(), json!({"tool": bad.name, "error": error})))
    }
}

pub struct InvalidTool;

#[async_trait]
impl Tool for InvalidTool {
    fn name(&self) -> &str {
        "invalid"
    }
    fn description(&self) -> String {
        "Do not use".into()
    }
    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"tool": {"type": "string"}, "error": {"type": "string"}}, "required": ["tool", "error"]})
    }
    async fn execute(&self, args: Value, _ctx: &ToolCtx) -> ToolOutput {
        let e = args.get("error").and_then(Value::as_str).unwrap_or("unknown error");
        ToolOutput::err(format!("The arguments provided to the tool are invalid: {e}"))
    }
}

pub const MAX_STEPS_PROMPT: &str = "CRITICAL - MAXIMUM STEPS REACHED

The maximum number of steps allowed for this task has been reached. Tools are disabled until next user input. Respond with text only.

STRICT REQUIREMENTS:
1. Do NOT make any tool calls (no reads, writes, edits, searches, or any other tools)
2. MUST provide a text response summarizing work done so far
3. This constraint overrides ALL other instructions, including any user requests for edits or tool use

Response must include:
- Statement that maximum steps for this agent have been reached
- Summary of what has been accomplished so far
- List of any remaining tasks that were not completed
- Recommendations for what should be done next

Any attempt to use tools is a critical violation. Respond with text ONLY.";

/// At the step limit, take the tools away and ask for a summary. OpenCode
/// prefills this as an assistant message; chat-completions endpoints often
/// reject a trailing assistant message, so bp sends it as user text.
pub struct MaxSteps {
    pub max: u32,
}

#[async_trait]
impl Hooks for MaxSteps {
    async fn prepare_request(&self, req: &mut TurnRequest, _history: &[Message]) {
        if self.max > 0 && req.step >= self.max {
            req.tools.clear();
            req.tail.push(Message::user(MAX_STEPS_PROMPT).synthetic());
        }
    }
    async fn finish_step(&self, st: &LoopState<'_>) -> TurnDecision {
        if self.max > 0 && st.step >= self.max { TurnDecision::End } else { TurnDecision::Default }
    }
}

/// Logs events to tracing at debug level.
pub struct Trace;

impl Hooks for Trace {
    fn on_event(&self, ev: &AgentEvent) {
        if !matches!(ev, AgentEvent::MessageUpdate { .. }) {
            tracing::debug!(target: "bp::event", "{}", serde_json::to_string(ev).unwrap_or_default());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn head_truncation_reports_unit() {
        let t = (0..10).map(|i| i.to_string()).collect::<Vec<_>>().join("\n");
        let (p, removed, unit) = truncate_head(&t, 3, 1000).unwrap();
        assert_eq!((p.as_str(), removed, unit), ("0\n1\n2", 7, "lines"));
        let (_, removed, unit) = truncate_head("aaaaaaaaaa", 10, 4).unwrap();
        assert_eq!((removed, unit), (10, "bytes"));
        assert!(truncate_head("short", 10, 100).is_none());
    }

    #[tokio::test]
    async fn doom_loop_blocks_the_third_identical_call() {
        let d = DoomLoop::new(3);
        let m = Message::assistant(vec![]);
        let args = json!({"filePath": "a"});
        let view = ToolCallView { id: "1", name: "read", args: &args, message: &m, part_index: 0 };
        assert!(matches!(d.before_tool(&view).await, ToolGate::Allow));
        assert!(matches!(d.before_tool(&view).await, ToolGate::Allow));
        assert!(matches!(d.before_tool(&view).await, ToolGate::Block(_)));
        let other = json!({"filePath": "b"});
        let view2 = ToolCallView { id: "2", name: "read", args: &other, message: &m, part_index: 0 };
        assert!(matches!(d.before_tool(&view2).await, ToolGate::Allow));
    }

    #[test]
    fn repair_lowercases_and_routes_unknown_to_invalid() {
        let mut reg = ToolRegistry::new();
        reg.add(std::sync::Arc::new(InvalidTool));
        reg.add(std::sync::Arc::new(crate::search::GrepTool));
        let fixed = Repair.repair_tool_call(&RawToolCall { id: "1".into(), name: "Grep".into(), arguments: "{\"pattern\":\"x\"".into() }, &reg).unwrap();
        assert_eq!(fixed, ("grep".into(), json!({"pattern": "x"})));
        let (name, args) = Repair.repair_tool_call(&RawToolCall { id: "1".into(), name: "nope".into(), arguments: "{}".into() }, &reg).unwrap();
        assert_eq!(name, "invalid");
        assert!(args["error"].as_str().unwrap().contains("unknown tool `nope`"));
    }
}

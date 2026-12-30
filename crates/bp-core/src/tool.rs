//! The tool interface and the registry of tools offered to the model.

use async_trait::async_trait;
use bp_llm::ToolSpec;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// What a tool sees of the session it runs in.
#[derive(Clone)]
pub struct ToolCtx {
    pub cwd: PathBuf,
    pub session_id: String,
    pub call_id: String,
    pub cancel: CancellationToken,
    /// Cancelled when a message is steered into the turn. A tool that only
    /// waits (on a subagent) returns early on it; work in progress finishes.
    pub steered: CancellationToken,
    pub env: Arc<RunEnv>,
}

/// Process-wide facts tools need.
#[derive(Debug, Clone, Default)]
pub struct RunEnv {
    /// Shared across all streams and auxiliary requests in one run.
    pub budget: Arc<crate::budget::Budget>,
    /// Prepended to PATH for spawned shells (`~/.bp/shims`).
    pub shims_dir: Option<PathBuf>,
    /// Where truncated outputs are saved in full.
    pub truncate_dir: PathBuf,
    /// Whether a `task` tool is available, which changes the truncation hint.
    pub has_task_tool: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToolOutput {
    pub text: String,
    pub is_error: bool,
    /// Extra parts (images) appended to the tool result.
    pub images: Vec<(String, String)>,
    /// Output already within limits; skip the generic truncation.
    pub truncated: bool,
    /// Ask the loop to stop after this batch.
    pub terminate: bool,
    /// Machine-readable details for UIs, never sent to the model.
    pub metadata: Value,
}

impl ToolOutput {
    pub fn ok(text: impl Into<String>) -> Self {
        ToolOutput { text: text.into(), ..Default::default() }
    }

    pub fn err(text: impl Into<String>) -> Self {
        ToolOutput { text: text.into(), is_error: true, ..Default::default() }
    }
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> String;
    /// JSON schema of the arguments object.
    fn parameters(&self) -> Value;
    /// Read-only tools may run alongside each other.
    fn parallel_safe(&self) -> bool {
        false
    }
    async fn execute(&self, args: Value, ctx: &ToolCtx) -> ToolOutput;
}

/// Tools that come and go at run time (MCP servers).
pub trait DynamicTools: Send + Sync {
    fn specs(&self) -> Vec<ToolSpec>;
    fn get(&self, name: &str) -> Option<Arc<dyn Tool>>;
}

#[derive(Clone, Default)]
pub struct ToolRegistry {
    tools: BTreeMap<String, Arc<dyn Tool>>,
    /// Registered but hidden from the model (`invalid`).
    hidden: Vec<String>,
    dynamic: Option<Arc<dyn DynamicTools>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(&mut self, t: Arc<dyn Tool>) {
        self.tools.insert(t.name().to_string(), t);
    }

    pub fn add_hidden(&mut self, t: Arc<dyn Tool>) {
        self.hidden.push(t.name().to_string());
        self.add(t);
    }

    pub fn remove(&mut self, name: &str) {
        self.tools.remove(name);
    }

    pub fn set_dynamic(&mut self, d: Arc<dyn DynamicTools>) {
        self.dynamic = Some(d);
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned().or_else(|| self.dynamic.as_ref()?.get(name))
    }

    pub fn names(&self) -> Vec<String> {
        let mut v: Vec<String> = self.tools.keys().filter(|n| !self.hidden.contains(n)).cloned().collect();
        if let Some(d) = &self.dynamic {
            v.extend(d.specs().into_iter().map(|s| s.name));
        }
        v
    }

    pub fn contains(&self, name: &str) -> bool {
        self.tools.contains_key(name) || self.dynamic.as_ref().is_some_and(|d| d.get(name).is_some())
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        let mut v: Vec<ToolSpec> = self
            .tools
            .values()
            .filter(|t| !self.hidden.iter().any(|h| h == t.name()))
            .map(|t| ToolSpec { name: t.name().to_string(), description: t.description(), parameters: t.parameters() })
            .collect();
        if let Some(d) = &self.dynamic {
            v.extend(d.specs());
        }
        v
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }
}

/// Required string argument, or an error the model can act on.
pub fn arg_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args.get(key).and_then(Value::as_str).ok_or_else(|| format!("missing required string argument `{key}`"))
}

pub fn arg_opt_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

pub fn arg_u64(args: &Value, key: &str) -> Option<u64> {
    let v = args.get(key)?;
    v.as_u64().or_else(|| v.as_f64().map(|f| f.max(0.0) as u64)).or_else(|| v.as_str()?.trim().parse().ok())
}

pub fn arg_bool(args: &Value, key: &str) -> Option<bool> {
    let v = args.get(key)?;
    v.as_bool().or_else(|| match v.as_str()? {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    })
}

/// Checks `required` keys and primitive `type`s of top-level properties.
/// Returns the problem in words for the model.
pub fn validate_args(schema: &Value, args: &Value) -> Result<(), String> {
    let Some(obj) = args.as_object() else { return Err("arguments must be a JSON object".into()) };
    if let Some(req) = schema.get("required").and_then(Value::as_array) {
        for k in req.iter().filter_map(Value::as_str) {
            if !obj.contains_key(k) || obj[k].is_null() {
                return Err(format!("missing required argument `{k}`"));
            }
        }
    }
    if let Some(props) = schema.get("properties").and_then(Value::as_object) {
        for (k, v) in obj {
            let Some(want) = props.get(k).and_then(|p| p.get("type")).and_then(Value::as_str) else { continue };
            let ok = match want {
                "string" => v.is_string(),
                "integer" => v.is_i64() || v.is_u64() || v.as_str().is_some_and(|s| s.trim().parse::<i64>().is_ok()),
                "number" => v.is_number() || v.as_str().is_some_and(|s| s.trim().parse::<f64>().is_ok()),
                "boolean" => v.is_boolean() || matches!(v.as_str(), Some("true" | "false")),
                "array" => v.is_array(),
                "object" => v.is_object(),
                _ => true,
            };
            if !ok && !v.is_null() {
                return Err(format!("argument `{k}` must be of type {want}"));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validation_reports_missing_and_mistyped() {
        let s = json!({"type":"object","properties":{"path":{"type":"string"},"limit":{"type":"integer"}},"required":["path"]});
        assert_eq!(validate_args(&s, &json!({})), Err("missing required argument `path`".into()));
        assert_eq!(validate_args(&s, &json!({"path": 3})), Err("argument `path` must be of type string".into()));
        assert!(validate_args(&s, &json!({"path": "a", "limit": "20"})).is_ok());
    }
}

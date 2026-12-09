//! `locate_project`: find other projects by name through zoxide's
//! frecency database, instead of `find ~`.

use async_trait::async_trait;
use bp_core::tool::arg_str;
use bp_core::{Tool, ToolCtx, ToolOutput};
use serde_json::{json, Value};

pub struct LocateProject;

#[async_trait]
impl Tool for LocateProject {
    fn name(&self) -> &str {
        "locate_project"
    }
    fn description(&self) -> String {
        "Find another project directory on this machine by name, using zoxide's list of frequently used directories (e.g. \"amux\", \"flutter app\"). Use it when the user refers to another project (\"look at how amux does it\") instead of searching the filesystem. Returns the best matches, best first.".into()
    }
    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"query": {"type": "string", "description": "Keywords from the project's name or path"}}, "required": ["query"]})
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    async fn execute(&self, args: Value, _ctx: &ToolCtx) -> ToolOutput {
        let q = match arg_str(&args, "query") {
            Ok(q) => q.to_string(),
            Err(e) => return ToolOutput::err(e),
        };
        let words: Vec<&str> = q.split_whitespace().collect();
        let out = tokio::process::Command::new("zoxide").arg("query").arg("--list").arg("--").args(&words).output().await;
        match out {
            Err(_) => ToolOutput::err("zoxide is not installed; ask the user for the path."),
            Ok(o) => {
                let list: Vec<String> = String::from_utf8_lossy(&o.stdout).lines().filter(|l| !l.trim().is_empty()).take(10).map(str::to_string).collect();
                if list.is_empty() {
                    ToolOutput::ok(format!("No known directory matches {q:?}."))
                } else {
                    ToolOutput::ok(list.join("\n"))
                }
            }
        }
    }
}

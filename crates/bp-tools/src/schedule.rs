//! `schedule`, `schedule_list`, `schedule_cancel`: the model sets itself a
//! later wake-up in this session. The scheduler daemon delivers it
//! through the session's socket when the session is open (queued, never
//! interrupting), else by resuming the session headless.

use async_trait::async_trait;
use bp_core::jobs;
use bp_core::tool::{arg_opt_str, arg_str, arg_u64};
use bp_core::{Tool, ToolCtx, ToolOutput};
use chrono::Local;
use serde_json::{json, Value};
use std::sync::OnceLock;

/// Makes sure the scheduler daemon runs (set by the binary; unset in
/// tests): a wake-up nothing will deliver must not be promised.
static ENSURE_SCHEDULER: OnceLock<fn() -> Result<String, String>> = OnceLock::new();

pub fn set_scheduler_check(f: fn() -> Result<String, String>) {
    let _ = ENSURE_SCHEDULER.set(f);
}

pub struct ScheduleTool;

#[async_trait]
impl Tool for ScheduleTool {
    fn name(&self) -> &str {
        "schedule"
    }
    fn description(&self) -> String {
        "Schedule a message to yourself in this session for later — to check on something that takes time (a deploy, a CI run, a long build) instead of waiting. At the given time the prompt is delivered to this session as a new user message (queued after any running turn). `when`: \"10m\", \"2h\", \"14:30\" or an RFC 3339 time. For repeats add `every` (\"5m\" or a 5-field cron expression) and optionally `until` (a time) or `max_runs`; repeating jobs expire after 7 days. Limits: 5 active jobs per session, at least one minute apart. The user is not notified; results land in the session. Use schedule_list / schedule_cancel to manage them.".into()
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "when": {"type": "string", "description": "First run: \"10m\", \"2h\", \"14:30\" or RFC 3339"},
                "prompt": {"type": "string", "description": "What to tell yourself then; include what to check and how to decide what to do"},
                "every": {"type": "string", "description": "Optional repeat: interval like \"5m\" or a cron expression"},
                "until": {"type": "string", "description": "Optional end for repeats: a time (\"2h\", \"18:00\", RFC 3339)"},
                "max_runs": {"type": "integer", "description": "Optional cap on the number of runs"}
            },
            "required": ["when", "prompt"]
        })
    }
    async fn execute(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let now = Local::now();
        let (when, prompt) = match (arg_str(&args, "when"), arg_str(&args, "prompt")) {
            (Ok(w), Ok(p)) => (w, p.to_string()),
            (Err(e), _) | (_, Err(e)) => return ToolOutput::err(e),
        };
        let at = match jobs::parse_when(when, now) {
            Ok(t) => t,
            Err(e) => return ToolOutput::err(e.to_string()),
        };
        let every = match arg_opt_str(&args, "every").filter(|s| !s.trim().is_empty()) {
            Some(e) => match jobs::parse_every(e) {
                Ok(s) => Some(s),
                Err(e) => return ToolOutput::err(e.to_string()),
            },
            None => None,
        };
        let until = match arg_opt_str(&args, "until").filter(|s| !s.trim().is_empty()) {
            Some(u) => match jobs::parse_when(u, now) {
                Ok(t) => Some(t),
                Err(e) => return ToolOutput::err(e.to_string()),
            },
            None => None,
        };
        let max_runs = arg_u64(&args, "max_runs").map(|n| n as u32);
        let daemon_ok = if let Some(f) = ENSURE_SCHEDULER.get().copied() {
            tokio::task::spawn_blocking(f).await.ok().is_some_and(|r| r.is_ok())
        } else {
            true
        };
        // jobs.json is locked across processes: off the async threads.
        let (sid, cwd, p) = (ctx.session_id.clone(), ctx.cwd.clone(), prompt.to_string());
        let added = tokio::task::spawn_blocking(move || jobs::add_model_job(&sid, cwd, p, at, every, until, max_runs)).await.unwrap_or_else(|e| Err(anyhow::anyhow!(e)));
        match added {
            Ok(j) => {
                let tail = if daemon_ok {
                    "It will arrive in this session as a message (or resume headless if closed)."
                } else {
                    "It will run while this session stays open (no background daemon is running; run `bp scheduler run` for offline wake-ups after closing)."
                };
                let mut o = ToolOutput::ok(format!(
                    "Scheduled {} ({}), first run {}. {tail}",
                    j.id,
                    j.describe(),
                    at.with_timezone(&Local).format("%Y-%m-%d %H:%M")
                ));
                o.metadata = json!({"job": j.id});
                o
            }
            Err(e) => ToolOutput::err(e.to_string()),
        }
    }
}

pub struct ScheduleListTool;

#[async_trait]
impl Tool for ScheduleListTool {
    fn name(&self) -> &str {
        "schedule_list"
    }
    fn description(&self) -> String {
        "List the jobs scheduled from this session (id, schedule, next run, prompt).".into()
    }
    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {}})
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    async fn execute(&self, _args: Value, ctx: &ToolCtx) -> ToolOutput {
        let sid = ctx.session_id.clone();
        let list: Vec<String> = tokio::task::spawn_blocking(move || jobs::list_session_jobs(&sid))
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|j| format!("{}  {}  next {}  {}", j.id, j.describe(), j.next_run_at.map(|t| t.with_timezone(&Local).format("%m-%d %H:%M").to_string()).unwrap_or_else(|| "-".into()), j.prompt.lines().next().unwrap_or("")))
            .collect();
        ToolOutput::ok(if list.is_empty() { "No scheduled jobs for this session.".into() } else { list.join("\n") })
    }
}

pub struct ScheduleCancelTool;

#[async_trait]
impl Tool for ScheduleCancelTool {
    fn name(&self) -> &str {
        "schedule_cancel"
    }
    fn description(&self) -> String {
        "Cancel a job scheduled from this session by its id (from schedule or schedule_list).".into()
    }
    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"id": {"type": "string", "description": "Job id"}}, "required": ["id"]})
    }
    async fn execute(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let id = match arg_str(&args, "id") {
            Ok(i) => i.to_string(),
            Err(e) => return ToolOutput::err(e),
        };
        let sid = ctx.session_id.clone();
        let wanted = id.clone();
        let r = tokio::task::spawn_blocking(move || jobs::cancel_session_job(&sid, &wanted))
            .await
            .unwrap_or_else(|e| Err(anyhow::anyhow!(e)));
        match r {
            Ok(true) => ToolOutput::ok(format!("Cancelled {id}.")),
            Ok(false) => ToolOutput::err(format!("No job {id} scheduled from this session.")),
            Err(e) => ToolOutput::err(e.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bp_core::tool::RunEnv;
    use std::sync::Arc;

    #[tokio::test]
    async fn schedule_list_cancel() {
        let home = tempfile::tempdir().unwrap();
        let _g = bp_core::session::tests_env::home(home.path());
        let ctx = ToolCtx { cwd: "/tmp".into(), session_id: "sess1".into(), call_id: "c".into(), cancel: Default::default(), steered: Default::default(), env: Arc::new(RunEnv::default()) };
        let o = ScheduleTool.execute(json!({"when": "10m", "prompt": "check CI", "every": "5m", "max_runs": 3}), &ctx).await;
        assert!(!o.is_error, "{}", o.text);
        let id = o.metadata["job"].as_str().unwrap().to_string();
        assert!(ScheduleListTool.execute(json!({}), &ctx).await.text.contains("every 5m"));
        let other = ToolCtx { session_id: "other".into(), ..ctx.clone() };
        assert!(ScheduleCancelTool.execute(json!({"id": id}), &other).await.is_error, "another session cannot cancel it");
        assert!(!ScheduleCancelTool.execute(json!({"id": id}), &ctx).await.is_error);
        assert!(ScheduleTool.execute(json!({"when": "soonish", "prompt": "x"}), &ctx).await.is_error);
    }
}

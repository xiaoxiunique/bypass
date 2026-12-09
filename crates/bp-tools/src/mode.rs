//! Plan and build modes. Plan mode is read-only: edit and write are
//! refused outside `.bp/plans/*.md`, and OpenCode's plan reminder rides on
//! the latest user message. Switching back to build announces it once.

use async_trait::async_trait;
use bp_core::hooks::{Hooks, ToolCallView, ToolGate};
use bp_types::{Message, Part, Role};
use std::path::Path;
use std::sync::Mutex;

pub const PLAN_REMINDER: &str = include_str!("../prompts/plan.txt");
pub const BUILD_SWITCH: &str = include_str!("../prompts/build-switch.txt");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Build,
    Plan,
}

#[derive(Default)]
struct State {
    plan: bool,
    switched: bool,
    announce: bool,
}

#[derive(Default)]
pub struct Modes {
    s: Mutex<State>,
}

impl Modes {
    pub fn mode(&self) -> Mode {
        if self.s.lock().unwrap().plan { Mode::Plan } else { Mode::Build }
    }

    pub fn set(&self, m: Mode) {
        let mut s = self.s.lock().unwrap();
        let plan = m == Mode::Plan;
        if s.plan && !plan {
            s.switched = true;
        }
        s.plan = plan;
    }

    pub fn toggle(&self) -> Mode {
        let next = if self.mode() == Mode::Plan { Mode::Build } else { Mode::Plan };
        self.set(next);
        next
    }
}

fn is_plan_file(path: &str, cwd: &Path) -> bool {
    let p = crate::fs_tools::resolve(cwd, path);
    let Some(relative) = p.strip_prefix(cwd).ok() else { return false };
    let parts: Vec<_> = relative.components().collect();
    let in_plans = parts.first().is_some_and(|p| p.as_os_str() == ".bp") && parts.get(1).is_some_and(|p| p.as_os_str() == "plans");
    in_plans && p.extension().is_some_and(|e| e == "md")
}

fn patch_only_changes_plans(input: &str, cwd: &Path) -> bool {
    let mut paths = Vec::new();
    for line in input.lines() {
        for prefix in ["*** Add File: ", "*** Update File: ", "*** Delete File: ", "*** Move to: "] {
            if let Some(path) = line.strip_prefix(prefix) {
                paths.push(path.trim());
            }
        }
    }
    !paths.is_empty() && paths.into_iter().all(|p| is_plan_file(p, cwd))
}

pub struct ModeHooks {
    pub modes: std::sync::Arc<Modes>,
    pub cwd: std::path::PathBuf,
}

#[async_trait]
impl Hooks for ModeHooks {
    async fn on_user_message(&self, m: &mut Message) {
        if m.synthetic {
            return;
        }
        let mut s = self.modes.s.lock().unwrap();
        s.announce = std::mem::take(&mut s.switched);
    }

    async fn transform_context(&self, msgs: &mut Vec<Message>) {
        let (plan, announce) = {
            let s = self.modes.s.lock().unwrap();
            (s.plan, s.announce)
        };
        let text = if plan {
            PLAN_REMINDER
        } else if announce {
            BUILD_SWITCH
        } else {
            return;
        };
        if let Some(u) = msgs.iter_mut().rev().find(|m| m.role == Role::User && !m.synthetic) {
            u.parts.push(Part::Text { text: text.trim_end().to_string() });
        }
    }

    async fn before_tool(&self, call: &ToolCallView<'_>) -> ToolGate {
        if self.modes.mode() != Mode::Plan || !matches!(call.name, "edit" | "write" | "apply_patch") {
            return ToolGate::Allow;
        }
        if call.name == "apply_patch" {
            let input = call.args.get("input").or_else(|| call.args.get("patch")).and_then(|v| v.as_str()).unwrap_or("");
            return if patch_only_changes_plans(input, &self.cwd) {
                ToolGate::Allow
            } else {
                ToolGate::Block("Plan mode is active: patches may only change .bp/plans/*.md. Ask the user to switch to build mode to implement the plan.".into())
            };
        }
        let path = call.args.get("filePath").and_then(|v| v.as_str()).unwrap_or("");
        if is_plan_file(path, &self.cwd) {
            ToolGate::Allow
        } else {
            ToolGate::Block("Plan mode is active: file changes are not allowed. You may only write the plan to .bp/plans/<name>.md. Ask the user to switch to build mode to implement it.".into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;

    #[tokio::test]
    async fn plan_blocks_edits_except_plan_files_and_reminds() {
        let modes = Arc::new(Modes::default());
        let h = ModeHooks { modes: modes.clone(), cwd: "/p".into() };
        modes.set(Mode::Plan);
        let m = Message::assistant(vec![]);
        let a = json!({"filePath": "src/x.rs"});
        let v = ToolCallView { id: "1", name: "edit", args: &a, message: &m, part_index: 0 };
        assert!(matches!(h.before_tool(&v).await, ToolGate::Block(_)));
        let a = json!({"filePath": ".bp/plans/feature.md"});
        let v = ToolCallView { id: "1", name: "write", args: &a, message: &m, part_index: 0 };
        assert!(matches!(h.before_tool(&v).await, ToolGate::Allow));
        let a = json!({"filePath": "/other/.bp/plans/feature.md"});
        let v = ToolCallView { id: "outside", name: "write", args: &a, message: &m, part_index: 0 };
        assert!(matches!(h.before_tool(&v).await, ToolGate::Block(_)));
        let a = json!({"input": "*** Begin Patch\n*** Update File: src/x.rs\n-a\n+b\n*** End Patch"});
        let v = ToolCallView { id: "2", name: "apply_patch", args: &a, message: &m, part_index: 0 };
        assert!(matches!(h.before_tool(&v).await, ToolGate::Block(_)));
        let a = json!({"input": "*** Begin Patch\n*** Add File: .bp/plans/feature.md\n+# Plan\n*** End Patch"});
        let v = ToolCallView { id: "3", name: "apply_patch", args: &a, message: &m, part_index: 0 };
        assert!(matches!(h.before_tool(&v).await, ToolGate::Allow));
        let mut ctx = vec![Message::user("design it")];
        h.transform_context(&mut ctx).await;
        assert!(ctx[0].text().contains("Plan mode ACTIVE"));
    }

    #[tokio::test]
    async fn switching_to_build_announces_once() {
        let modes = Arc::new(Modes::default());
        let h = ModeHooks { modes: modes.clone(), cwd: "/p".into() };
        modes.set(Mode::Plan);
        modes.set(Mode::Build);
        let mut u = Message::user("go");
        h.on_user_message(&mut u).await;
        let mut ctx = vec![u.clone()];
        h.transform_context(&mut ctx).await;
        assert!(ctx[0].text().contains("changed from plan to build"));
        let mut next = Message::user("again");
        h.on_user_message(&mut next).await;
        let mut ctx = vec![next];
        h.transform_context(&mut ctx).await;
        assert!(!ctx[0].text().contains("changed from plan"));
    }
}

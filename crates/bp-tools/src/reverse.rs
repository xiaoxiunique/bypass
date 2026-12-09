//! Reverse Mode: evidence-driven reverse-engineering workflow with hard Hook
//! gates, 3-strike dynamic circuit breaker, compaction-resilient persistence
//! (`.bp/reverse/state.json`), and lazy playbook pack loading.
//!
//! Zero overhead when inactive: `reverse` tool is registered hidden and only
//! exposed in `req.tools` + `req.tail` while Reverse Mode is active (never
//! mutating `req.system` mid-session, preserving prompt cache prefixes).

use crate::reverse_pack::PackCatalog;
use async_trait::async_trait;
use bp_core::hooks::{Hooks, ToolCallView, ToolGate, TurnRequest};
use bp_core::tool::{arg_opt_str, arg_str};
use bp_core::{Tool, ToolCtx, ToolOutput};
use bp_llm::ToolSpec;
use bp_types::Message;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const MAX_DYNAMIC_FAILURES: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReversePhase {
    Intake,
    Recon,
    Map,
    Rebuild,
    Verify,
    Package,
    Review,
}

impl ReversePhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Intake => "intake",
            Self::Recon => "recon",
            Self::Map => "map",
            Self::Rebuild => "rebuild",
            Self::Verify => "verify",
            Self::Package => "package",
            Self::Review => "review",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "intake" => Some(Self::Intake),
            "recon" => Some(Self::Recon),
            "map" => Some(Self::Map),
            "rebuild" => Some(Self::Rebuild),
            "verify" => Some(Self::Verify),
            "package" => Some(Self::Package),
            "review" => Some(Self::Review),
            _ => None,
        }
    }

    fn ordinal(self) -> usize {
        match self {
            Self::Intake => 0,
            Self::Recon => 1,
            Self::Map => 2,
            Self::Rebuild => 3,
            Self::Verify => 4,
            Self::Package => 5,
            Self::Review => 6,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EvidenceLevel {
    E1,
    E2,
    E3,
    E4,
}

impl EvidenceLevel {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_uppercase().as_str() {
            "E1" => Some(Self::E1),
            "E2" => Some(Self::E2),
            "E3" => Some(Self::E3),
            "E4" => Some(Self::E4),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::E1 => "E1",
            Self::E2 => "E2",
            Self::E3 => "E3",
            Self::E4 => "E4",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceStatus {
    Active,
    Superseded,
    Contradicted,
}

impl EvidenceStatus {
    pub fn parse_replacement(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "superseded" => Some(Self::Superseded),
            "contradicted" => Some(Self::Contradicted),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReverseGate {
    pub target: String,
    pub platform: String,
    pub version: String,
    pub scope: String,
    pub environment: String,
    pub tools: String,
    pub existing: String,
    pub delivery: String,
    pub risks: String,
    pub next: String,
    pub locked_at: DateTime<Utc>,
}

impl ReverseGate {
    pub fn render(&self) -> String {
        format!(
            "REVERSE GATE\ntarget:        {}\nplatform:      {}\nversion:       {}\nscope:         {}\nenvironment:   {}\ntools:         {}\nexisting:      {}\ndelivery:      {}\nrisks:         {}\nnext:          {}",
            self.target,
            self.platform,
            self.version,
            self.scope,
            self.environment,
            self.tools,
            self.existing,
            self.delivery,
            self.risks,
            self.next
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvidenceRecord {
    pub id: String,
    pub level: EvidenceLevel,
    pub summary: String,
    pub source: String,
    pub status: EvidenceStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PhaseTransition {
    pub from: ReversePhase,
    pub to: ReversePhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReverseState {
    pub phase: ReversePhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate: Option<ReverseGate>,
    #[serde(default)]
    pub evidence: Vec<EvidenceRecord>,
    #[serde(default)]
    pub attempts: BTreeMap<String, u32>,
    #[serde(default)]
    pub tripped_chains: BTreeSet<String>,
    #[serde(default)]
    pub phase_history: Vec<PhaseTransition>,
}

impl Default for ReverseState {
    fn default() -> Self {
        ReverseState {
            phase: ReversePhase::Intake,
            gate: None,
            evidence: Vec::new(),
            attempts: BTreeMap::new(),
            tripped_chains: BTreeSet::new(),
            phase_history: Vec::new(),
        }
    }
}

pub struct ReverseController {
    cwd: PathBuf,
    active: Mutex<bool>,
    state: Mutex<ReverseState>,
    catalog: Mutex<PackCatalog>,
}

impl ReverseController {
    pub fn new(cwd: PathBuf, active: bool) -> Arc<Self> {
        let state = if active {
            load_state(&cwd).unwrap_or_default()
        } else {
            ReverseState::default()
        };
        let catalog = PackCatalog::load(&cwd);
        Arc::new(ReverseController {
            cwd,
            active: Mutex::new(active),
            state: Mutex::new(state),
            catalog: Mutex::new(catalog),
        })
    }

    pub fn is_active(&self) -> bool {
        *self.active.lock().unwrap()
    }

    pub fn set_active(&self, on: bool) {
        let mut active = self.active.lock().unwrap();
        if on && !*active {
            if let Some(loaded) = load_state(&self.cwd) {
                *self.state.lock().unwrap() = loaded;
            }
            *self.catalog.lock().unwrap() = PackCatalog::load(&self.cwd);
        }
        *active = on;
    }

    pub fn phase(&self) -> ReversePhase {
        self.state.lock().unwrap().phase
    }

    /// Compact TUI status-bar badge when active (`None` when inactive).
    pub fn badge(&self) -> Option<String> {
        if !self.is_active() {
            return None;
        }
        let s = self.state.lock().unwrap();
        let warn = if s.tripped_chains.is_empty() { "" } else { "!" };
        Some(format!("◈ rev:{}{warn}", s.phase.as_str()))
    }

    pub fn pack_status(&self) -> String {
        let cat = PackCatalog::load(&self.cwd);
        let mut out = cat.status_summary();
        if !cat.warnings.is_empty() {
            out.push_str("\nwarnings:\n");
            for w in &cat.warnings {
                out.push_str(&format!("- {w}\n"));
            }
        }
        out
    }

    pub fn status_text(&self) -> String {
        let active = self.is_active();
        let s = self.state.lock().unwrap();
        let e_active = s.evidence.iter().filter(|e| e.status == EvidenceStatus::Active).count();
        let e12 = s
            .evidence
            .iter()
            .filter(|e| e.status == EvidenceStatus::Active && matches!(e.level, EvidenceLevel::E1 | EvidenceLevel::E2))
            .count();
        let mut lines = vec![format!(
            "Reverse Mode: {} · phase: {} · evidence: {} active ({} E1/E2)",
            if active { "ON" } else { "OFF" },
            s.phase.as_str(),
            e_active,
            e12
        )];
        match &s.gate {
            Some(g) => lines.push(format!(
                "gate: LOCKED (target={}, platform={}, scope={}, delivery={})",
                g.target, g.platform, g.scope, g.delivery
            )),
            None => lines.push("gate: UNLOCKED (Step 0 read-only probe -> reverse set_gate required)".into()),
        }
        if !s.tripped_chains.is_empty() {
            let chains: Vec<&str> = s.tripped_chains.iter().map(String::as_str).collect();
            lines.push(format!(
                "circuit-breaker tripped (return to static analysis): {}",
                chains.join(", ")
            ));
        }
        if !s.evidence.is_empty() {
            lines.push("recent evidence:".into());
            for e in s.evidence.iter().rev().take(5).rev() {
                let tag = match e.status {
                    EvidenceStatus::Active => String::new(),
                    EvidenceStatus::Superseded => format!(" [superseded by {}]", e.superseded_by.as_deref().unwrap_or("?")),
                    EvidenceStatus::Contradicted => format!(" [contradicted by {}]", e.superseded_by.as_deref().unwrap_or("?")),
                };
                lines.push(format!("  - {} ({}){tag}: {} [{}]", e.id, e.level.as_str(), e.summary, e.source));
            }
        }
        lines.join("\n")
    }

    fn persist(&self, state: &ReverseState) -> Result<(), String> {
        let path = state_path(&self.cwd);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        }
        let tmp = path.with_extension("json.tmp");
        let bytes = serde_json::to_vec_pretty(state).map_err(|e| e.to_string())?;
        std::fs::write(&tmp, bytes).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, &path).map_err(|e| format!("cannot rename {}: {e}", path.display()))
    }

    fn build_tail_reminder(&self) -> String {
        let s = self.state.lock().unwrap().clone();
        let cat = self.catalog.lock().unwrap();
        let platform_hint = s.gate.as_ref().map(|g| g.platform.as_str());
        let catalog_text = cat.format_catalog(platform_hint.filter(|p| *p != "unknown"), None, None);

        let mut out = String::new();
        out.push_str("<reverse-mode-state>\n");
        out.push_str("Reverse Mode is ACTIVE. Follow the evidence-driven workflow contract:\n");
        out.push_str(&format!("- Current phase: `{}`\n", s.phase.as_str()));
        match &s.gate {
            Some(g) => {
                out.push_str(&format!(
                    "- Gate LOCKED: target=`{}` platform=`{}` scope=`{}` delivery=`{}`\n",
                    g.target, g.platform, g.scope, g.delivery
                ));
            }
            None => {
                out.push_str("- Gate NOT LOCKED: run Step 0 read-only probes, then call `reverse(action=\"set_gate\", ...)` before writing deliverables or running dynamic injection/proxies. Writes outside `.bp/reverse/` and temp dirs are hard-blocked.\n");
            }
        }
        let active_ev: Vec<&EvidenceRecord> = s.evidence.iter().filter(|e| e.status == EvidenceStatus::Active).collect();
        if !active_ev.is_empty() {
            out.push_str(&format!("- Active evidence ({}):\n", active_ev.len()));
            for e in active_ev.iter().rev().take(6).rev() {
                out.push_str(&format!("  * {} [{}]: {} ({})\n", e.id, e.level.as_str(), e.summary, e.source));
            }
        }
        if !s.tripped_chains.is_empty() {
            let chains: Vec<&str> = s.tripped_chains.iter().map(String::as_str).collect();
            out.push_str(&format!(
                "- CIRCUIT BREAKER TRIPPED on [{}]: 3 consecutive dynamic failures. STOP layering hooks/patches; return to static analysis and call `reverse(action=\"reset_attempt\", chain=..., reason=...)` only with new static findings.\n",
                chains.join(", ")
            ));
        }
        out.push_str("- Use `reverse(action=\"playbook\", id=\"...\")` on demand to read any playbook body. Available playbooks:\n");
        out.push_str(&catalog_text);
        out.push_str("\n</reverse-mode-state>");
        out
    }
}

fn state_path(cwd: &Path) -> PathBuf {
    cwd.join(".bp/reverse/state.json")
}

fn load_state(cwd: &Path) -> Option<ReverseState> {
    let bytes = std::fs::read(state_path(cwd)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn is_reverse_draft_path(path: &str, cwd: &Path) -> bool {
    let p = crate::fs_tools::resolve(cwd, path);
    if let Ok(rel) = p.strip_prefix(cwd) {
        // Inside the workspace, ONLY `.bp/reverse/**` is permitted before Gate lock
        // (even if `cwd` itself happens to live under `/tmp` or `$TMPDIR`).
        let mut comps = rel.components();
        return comps.next().is_some_and(|c| c.as_os_str() == ".bp")
            && comps.next().is_some_and(|c| c.as_os_str() == "reverse");
    }
    let tmp = std::env::temp_dir();
    p.starts_with(&tmp) || p.starts_with("/tmp") || p.starts_with("/private/tmp")
}

fn patch_only_changes_drafts(input: &str, cwd: &Path) -> bool {
    let mut paths = Vec::new();
    for line in input.lines() {
        for prefix in ["*** Add File: ", "*** Update File: ", "*** Delete File: ", "*** Move to: "] {
            if let Some(path) = line.strip_prefix(prefix) {
                paths.push(path.trim());
            }
        }
    }
    !paths.is_empty() && paths.into_iter().all(|p| is_reverse_draft_path(p, cwd))
}

/// Detect obvious dynamic-injection / device-mutation / proxy commands that must
/// not run before the Startup Gate is locked. Read-only probes (`--version`,
/// `adb devices`, `adb logcat -d`, `ps`, `file`, `strings`, `otool`, `readelf`)
/// are always allowed.
fn blocked_pre_gate_bash(command: &str) -> Option<&'static str> {
    let lower = command.to_ascii_lowercase();
    for seg in lower.split(['\n', ';', '&', '|']) {
        let s = seg.trim();
        if s.is_empty() || s.contains("--version") || s.contains(" -v") && s.split_whitespace().count() <= 2 {
            continue;
        }
        let patterns: &[(&str, &str)] = &[
            ("frida ", "frida instrumentation"),
            ("frida-trace", "frida-trace instrumentation"),
            ("frida-server", "frida-server execution"),
            ("objection ", "objection runtime injection"),
            ("cycript", "cycript injection"),
            ("mitmproxy", "mitmproxy capture proxy"),
            ("mitmdump", "mitmdump capture proxy"),
            ("mitmweb", "mitmweb capture proxy"),
            ("adb push", "adb push device write"),
            ("adb install", "adb install device mutation"),
            ("adb uninstall", "adb uninstall device mutation"),
            ("adb remount", "adb remount system mutation"),
            ("adb root", "adb root escalation"),
        ];
        for (pat, label) in patterns {
            if s.starts_with(pat) || s.contains(&format!(" {pat}")) {
                return Some(label);
            }
        }
    }
    None
}

pub struct ReverseHook {
    pub controller: Arc<ReverseController>,
    pub tool_spec: ToolSpec,
}

#[async_trait]
impl Hooks for ReverseHook {
    async fn prepare_request(&self, req: &mut TurnRequest, _messages: &[Message]) {
        if !self.controller.is_active() {
            return;
        }
        if !req.tools.iter().any(|t| t.name == self.tool_spec.name) {
            req.tools.push(self.tool_spec.clone());
        }
        // Inject state summary & playbook catalog in `req.tail` so `req.system`
        // remains byte-stable and prompt caching stays intact.
        req.tail.push(Message::user(self.controller.build_tail_reminder()).synthetic());
    }

    async fn before_tool(&self, call: &ToolCallView<'_>) -> ToolGate {
        if !self.controller.is_active() {
            return ToolGate::Allow;
        }
        let (phase, has_gate) = {
            let s = self.controller.state.lock().unwrap();
            (s.phase, s.gate.is_some())
        };
        if phase == ReversePhase::Intake || !has_gate {
            match call.name {
                "write" | "edit" => {
                    let path = call.args.get("filePath").and_then(|v| v.as_str()).unwrap_or("");
                    if !is_reverse_draft_path(path, &self.controller.cwd) {
                        return ToolGate::Block(
                            "Reverse Mode intake gate is not locked yet: writes are only allowed under `.bp/reverse/` or temp directories. Finish Step 0 read-only probes and call `reverse(action=\"set_gate\", ...)` first.".into(),
                        );
                    }
                }
                "apply_patch" => {
                    let input = call.args.get("input").or_else(|| call.args.get("patch")).and_then(|v| v.as_str()).unwrap_or("");
                    if !patch_only_changes_drafts(input, &self.controller.cwd) {
                        return ToolGate::Block(
                            "Reverse Mode intake gate is not locked yet: patches may only touch `.bp/reverse/` or temp drafts until `reverse(action=\"set_gate\", ...)` is recorded.".into(),
                        );
                    }
                }
                "bash" => {
                    let cmd = call.args.get("command").and_then(|v| v.as_str()).unwrap_or("");
                    if let Some(what) = blocked_pre_gate_bash(cmd) {
                        return ToolGate::Block(format!(
                            "Reverse Mode intake gate is not locked yet: `{what}` is blocked before `reverse(action=\"set_gate\", ...)` is completed and scope is confirmed."
                        ));
                    }
                }
                _ => {}
            }
        }
        ToolGate::Allow
    }
}

pub struct ReverseTool {
    pub controller: Arc<ReverseController>,
}

impl ReverseTool {
    pub fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name().to_string(),
            description: self.description(),
            parameters: self.parameters(),
        }
    }
}

#[async_trait]
impl Tool for ReverseTool {
    fn name(&self) -> &str {
        "reverse"
    }

    fn description(&self) -> String {
        "Manage Reverse Mode state, Startup Gate, phased progression, graded evidence (E1-E4), 3-strike dynamic circuit breaker, and on-demand playbooks. Persists to `.bp/reverse/state.json` across compactions.".into()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": [
                        "status",
                        "set_gate",
                        "set_phase",
                        "add_evidence",
                        "supersede_evidence",
                        "record_attempt",
                        "reset_attempt",
                        "playbooks",
                        "playbook",
                        "checklist"
                    ],
                    "description": "Operation to perform."
                },
                "target": {"type": "string", "description": "set_gate: app name, domain, package, bundle id, or binary path"},
                "platform": {"type": "string", "description": "set_gate/playbooks: web | android | ios | macos | miniapp | binary | unknown"},
                "version": {"type": "string", "description": "set_gate: observed version/build/arch or `unknown`"},
                "scope": {"type": "string", "description": "set_gate: authorized scope or `unknown`"},
                "environment": {"type": "string", "description": "set_gate: host/device/emulator/container/proxy"},
                "tools": {"type": "string", "description": "set_gate: observed tool versions and availability/blockers"},
                "existing": {"type": "string", "description": "set_gate: existing README/ANALYSIS/scripts read"},
                "delivery": {"type": "string", "description": "set_gate: pure_protocol_script | replay | patch | hook | stub | report"},
                "risks": {"type": "string", "description": "set_gate: unknowns, risk controls, or user decisions needed"},
                "next": {"type": "string", "description": "set_gate: next read-only action"},
                "phase": {"type": "string", "description": "set_phase/playbooks: intake | recon | map | rebuild | verify | package | review"},
                "reason": {"type": "string", "description": "set_phase (required on rollback) / reset_attempt (required static evidence reason)"},
                "level": {"type": "string", "description": "add_evidence: E1 | E2 | E3 | E4"},
                "summary": {"type": "string", "description": "add_evidence: observation + conclusion"},
                "source": {"type": "string", "description": "add_evidence: command, file path, hash, or artifact reference"},
                "id": {"type": "string", "description": "playbook id (for `playbook`) or evidence id (for `supersede_evidence`)"},
                "status": {"type": "string", "description": "supersede_evidence: superseded | contradicted"},
                "superseded_by": {"type": "string", "description": "supersede_evidence: newer evidence id"},
                "note": {"type": "string", "description": "Optional note"},
                "chain": {"type": "string", "description": "record_attempt/reset_attempt: target so/function/endpoint chain key"},
                "result": {"type": "string", "description": "record_attempt: ok | fail"},
                "tag": {"type": "string", "description": "playbooks: optional tag filter"}
            },
            "required": ["action"]
        })
    }

    async fn execute(&self, args: serde_json::Value, _ctx: &ToolCtx) -> ToolOutput {
        let action = match arg_str(&args, "action") {
            Ok(a) => a,
            Err(e) => return ToolOutput::err(e),
        };
        match action {
            "status" => ToolOutput::ok(self.controller.status_text()),
            "set_gate" => self.exec_set_gate(&args),
            "set_phase" => self.exec_set_phase(&args),
            "add_evidence" => self.exec_add_evidence(&args),
            "supersede_evidence" => self.exec_supersede_evidence(&args),
            "record_attempt" => self.exec_record_attempt(&args),
            "reset_attempt" => self.exec_reset_attempt(&args),
            "playbooks" => {
                let cat = self.controller.catalog.lock().unwrap();
                let list = cat.format_catalog(
                    arg_opt_str(&args, "platform"),
                    arg_opt_str(&args, "phase"),
                    arg_opt_str(&args, "tag"),
                );
                ToolOutput::ok(list)
            }
            "playbook" => {
                let id = match arg_str(&args, "id") {
                    Ok(i) => i.trim(),
                    Err(e) => return ToolOutput::err(e),
                };
                let cat = self.controller.catalog.lock().unwrap();
                match cat.get(id) {
                    Some(pb) => match pb.read_body() {
                        Ok(body) => ToolOutput::ok(format!(
                            "# Playbook `{}` ({}/{}, {})\n\n{}",
                            pb.id,
                            pb.platform,
                            pb.phase,
                            pb.source.label(),
                            body.trim()
                        )),
                        Err(e) => ToolOutput::err(e),
                    },
                    None => {
                        let near: Vec<String> = cat
                            .suggest(id, 3)
                            .into_iter()
                            .map(|p| format!("- {}", p.catalog_line()))
                            .collect();
                        ToolOutput::err(format!(
                            "Unknown playbook id `{id}`.\n\nClosest matches:\n{}\n\nAll available playbooks:\n{}",
                            near.join("\n"),
                            cat.format_catalog(None, None, None)
                        ))
                    }
                }
            }
            "checklist" => self.exec_checklist(),
            other => ToolOutput::err(format!("Unknown reverse action `{other}`")),
        }
    }
}

impl ReverseTool {
    fn exec_set_gate(&self, args: &serde_json::Value) -> ToolOutput {
        let req = |k: &str| -> Result<String, String> {
            let v = arg_opt_str(args, k).map(str::trim).unwrap_or("");
            if v.is_empty() {
                Err(format!("set_gate requires non-empty `{k}` (use \"unknown\" if unobservable)"))
            } else {
                Ok(v.to_string())
            }
        };
        let gate = match (
            req("target"),
            req("platform"),
            req("version"),
            req("scope"),
            req("environment"),
            req("tools"),
            req("existing"),
            req("delivery"),
            req("risks"),
            req("next"),
        ) {
            (Ok(target), Ok(platform), Ok(version), Ok(scope), Ok(environment), Ok(tools), Ok(existing), Ok(delivery), Ok(risks), Ok(next)) => {
                ReverseGate {
                    target,
                    platform: platform.to_ascii_lowercase(),
                    version,
                    scope,
                    environment,
                    tools,
                    existing,
                    delivery,
                    risks,
                    next,
                    locked_at: Utc::now(),
                }
            }
            (Err(e), _, _, _, _, _, _, _, _, _)
            | (_, Err(e), _, _, _, _, _, _, _, _)
            | (_, _, Err(e), _, _, _, _, _, _, _)
            | (_, _, _, Err(e), _, _, _, _, _, _)
            | (_, _, _, _, Err(e), _, _, _, _, _)
            | (_, _, _, _, _, Err(e), _, _, _, _)
            | (_, _, _, _, _, _, Err(e), _, _, _)
            | (_, _, _, _, _, _, _, Err(e), _, _)
            | (_, _, _, _, _, _, _, _, Err(e), _)
            | (_, _, _, _, _, _, _, _, _, Err(e)) => return ToolOutput::err(e),
        };
        let valid_platforms = ["web", "android", "ios", "macos", "miniapp", "binary", "unknown"];
        if !valid_platforms.contains(&gate.platform.as_str()) {
            return ToolOutput::err(format!(
                "invalid platform `{}`; expected one of: {}",
                gate.platform,
                valid_platforms.join(", ")
            ));
        }
        let rendered = gate.render();
        let warn_scope = gate.scope.eq_ignore_ascii_case("unknown") || gate.platform == "unknown";
        let mut s = self.controller.state.lock().unwrap();
        s.gate = Some(gate);
        if let Err(e) = self.controller.persist(&s) {
            return ToolOutput::err(e);
        }
        let note = if warn_scope {
            "\n\nNote: `scope` or `platform` is `unknown` — stop and confirm with the user before advancing to `recon`."
        } else {
            "\n\nGate locked. Call `reverse(action=\"set_phase\", phase=\"recon\")` when ready to start recon."
        };
        ToolOutput::ok(format!("{rendered}{note}"))
    }

    fn exec_set_phase(&self, args: &serde_json::Value) -> ToolOutput {
        let target_str = match arg_str(args, "phase") {
            Ok(p) => p,
            Err(e) => return ToolOutput::err(e),
        };
        let Some(target) = ReversePhase::parse(target_str) else {
            return ToolOutput::err(format!(
                "invalid phase `{target_str}`; expected intake|recon|map|rebuild|verify|package|review"
            ));
        };
        let reason = arg_opt_str(args, "reason").map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        let mut s = self.controller.state.lock().unwrap();
        let cur = s.phase;
        if target == cur {
            return ToolOutput::ok(format!("Already in phase `{}`.", cur.as_str()));
        }
        if target.ordinal() > cur.ordinal() {
            if s.gate.is_none() {
                return ToolOutput::err("Cannot leave `intake` before locking Startup Gate via `reverse(action=\"set_gate\", ...)`.");
            }
            if target.ordinal() > cur.ordinal() + 1 {
                return ToolOutput::err(format!(
                    "Cannot skip phases (`{}` -> `{}`). Advance one stage at a time so exit criteria are verified.",
                    cur.as_str(),
                    target.as_str()
                ));
            }
            if matches!(target, ReversePhase::Package | ReversePhase::Review) {
                let has_strong = s.evidence.iter().any(|e| {
                    e.status == EvidenceStatus::Active && matches!(e.level, EvidenceLevel::E1 | EvidenceLevel::E2)
                });
                if !has_strong {
                    return ToolOutput::err(format!(
                        "Cannot advance to `{}` without at least one active E1 (runtime) or E2 (offline replay) evidence record.",
                        target.as_str()
                    ));
                }
            }
        } else if reason.is_none() {
            return ToolOutput::err(format!(
                "Rolling back phase (`{}` -> `{}`) requires a non-empty `reason` explaining which hypothesis was disproved.",
                cur.as_str(),
                target.as_str()
            ));
        }
        s.phase = target;
        s.phase_history.push(PhaseTransition {
            from: cur,
            to: target,
            reason: reason.clone(),
            at: Utc::now(),
        });
        if let Err(e) = self.controller.persist(&s) {
            return ToolOutput::err(e);
        }
        let suffix = reason.map(|r| format!(" (reason: {r})")).unwrap_or_default();
        ToolOutput::ok(format!("Phase updated: `{}` -> `{}`{suffix}", cur.as_str(), target.as_str()))
    }

    fn exec_add_evidence(&self, args: &serde_json::Value) -> ToolOutput {
        let level_s = match arg_str(args, "level") {
            Ok(l) => l,
            Err(e) => return ToolOutput::err(e),
        };
        let Some(level) = EvidenceLevel::parse(level_s) else {
            return ToolOutput::err(format!("invalid evidence level `{level_s}`; expected E1, E2, E3, or E4"));
        };
        let summary = match arg_str(args, "summary").map(str::trim) {
            Ok(v) if !v.is_empty() => v.to_string(),
            _ => return ToolOutput::err("add_evidence requires non-empty `summary`"),
        };
        let source = match arg_str(args, "source").map(str::trim) {
            Ok(v) if !v.is_empty() => v.to_string(),
            _ => return ToolOutput::err("add_evidence requires non-empty `source` (command, file path, or hash)"),
        };
        let note = arg_opt_str(args, "note").map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        let mut s = self.controller.state.lock().unwrap();
        let id = format!("ev-{:03}", s.evidence.len() + 1);
        s.evidence.push(EvidenceRecord {
            id: id.clone(),
            level,
            summary: summary.clone(),
            source: source.clone(),
            status: EvidenceStatus::Active,
            superseded_by: None,
            note,
            created_at: Utc::now(),
        });
        if let Err(e) = self.controller.persist(&s) {
            return ToolOutput::err(e);
        }
        ToolOutput::ok(format!("Recorded {id} ({}): {summary} [{source}]", level.as_str()))
    }

    fn exec_supersede_evidence(&self, args: &serde_json::Value) -> ToolOutput {
        let id = match arg_str(args, "id") {
            Ok(v) => v.trim(),
            Err(e) => return ToolOutput::err(e),
        };
        let status_s = match arg_str(args, "status") {
            Ok(v) => v,
            Err(e) => return ToolOutput::err(e),
        };
        let Some(status) = EvidenceStatus::parse_replacement(status_s) else {
            return ToolOutput::err("`status` must be `superseded` or `contradicted`");
        };
        let by = arg_opt_str(args, "superseded_by").map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        let note = arg_opt_str(args, "note").map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        let mut s = self.controller.state.lock().unwrap();
        let Some(rec) = s.evidence.iter_mut().find(|e| e.id == id) else {
            return ToolOutput::err(format!("No evidence record `{id}` found."));
        };
        rec.status = status;
        rec.superseded_by = by.clone();
        if note.is_some() {
            rec.note = note;
        }
        if let Err(e) = self.controller.persist(&s) {
            return ToolOutput::err(e);
        }
        ToolOutput::ok(format!(
            "Marked `{id}` as `{status_s}`{}",
            by.map(|b| format!(" (replaced by {b})")).unwrap_or_default()
        ))
    }

    fn exec_record_attempt(&self, args: &serde_json::Value) -> ToolOutput {
        let chain = match arg_str(args, "chain").map(str::trim) {
            Ok(v) if !v.is_empty() => v.to_string(),
            _ => return ToolOutput::err("record_attempt requires non-empty `chain` (target so/function/endpoint)"),
        };
        let result = match arg_str(args, "result").map(|v| v.trim().to_ascii_lowercase()) {
            Ok(v) if v == "ok" || v == "fail" => v,
            _ => return ToolOutput::err("record_attempt `result` must be `ok` or `fail`"),
        };
        let mut s = self.controller.state.lock().unwrap();
        if result == "ok" {
            s.attempts.insert(chain.clone(), 0);
            s.tripped_chains.remove(&chain);
            if let Err(e) = self.controller.persist(&s) {
                return ToolOutput::err(e);
            }
            return ToolOutput::ok(format!("Dynamic attempt on `{chain}` succeeded; consecutive failure count reset to 0."));
        }
        let count = s.attempts.entry(chain.clone()).or_insert(0);
        *count += 1;
        let cur = *count;
        let tripped = cur >= MAX_DYNAMIC_FAILURES;
        if tripped {
            s.tripped_chains.insert(chain.clone());
        }
        if let Err(e) = self.controller.persist(&s) {
            return ToolOutput::err(e);
        }
        if tripped {
            ToolOutput::err(format!(
                "CIRCUIT BREAKER TRIPPED on `{chain}` ({cur}/{MAX_DYNAMIC_FAILURES} consecutive dynamic failures). STOP layering hooks/patches; return to static analysis (call graph, maps, syscall/pc/lr) and call `reverse(action=\"reset_attempt\", chain=\"{chain}\", reason=\"...\")` only after new static findings."
            ))
        } else {
            ToolOutput::ok(format!(
                "Recorded dynamic failure {cur}/{MAX_DYNAMIC_FAILURES} on `{chain}`."
            ))
        }
    }

    fn exec_reset_attempt(&self, args: &serde_json::Value) -> ToolOutput {
        let chain = match arg_str(args, "chain").map(str::trim) {
            Ok(v) if !v.is_empty() => v.to_string(),
            _ => return ToolOutput::err("reset_attempt requires non-empty `chain`"),
        };
        let reason = match arg_str(args, "reason").map(str::trim) {
            Ok(v) if !v.is_empty() => v.to_string(),
            _ => return ToolOutput::err("reset_attempt requires non-empty `reason` citing new static evidence"),
        };
        let mut s = self.controller.state.lock().unwrap();
        s.attempts.insert(chain.clone(), 0);
        s.tripped_chains.remove(&chain);
        if let Err(e) = self.controller.persist(&s) {
            return ToolOutput::err(e);
        }
        ToolOutput::ok(format!("Circuit breaker reset for `{chain}` (new static evidence: {reason})."))
    }

    fn exec_checklist(&self) -> ToolOutput {
        let s = self.controller.state.lock().unwrap();
        let has_gate = s.gate.is_some();
        let scope_clear = s.gate.as_ref().is_some_and(|g| !g.scope.eq_ignore_ascii_case("unknown"));
        let has_e12 = s
            .evidence
            .iter()
            .any(|e| e.status == EvidenceStatus::Active && matches!(e.level, EvidenceLevel::E1 | EvidenceLevel::E2));
        let no_tripped = s.tripped_chains.is_empty();
        let has_index = self.controller.cwd.join("APP_ANALYSIS_INDEX.md").is_file();
        let mark = |ok: bool| if ok { "[x]" } else { "[ ]" };
        let mut lines = vec![
            format!("{} Startup Gate locked (target/platform/version/scope/tools/delivery)", mark(has_gate)),
            format!("{} Scope & authorization explicitly confirmed (not `unknown`)", mark(scope_clear)),
            format!("{} At least one active E1 (runtime) or E2 (offline replay) evidence recorded", mark(has_e12)),
            format!("{} No unresolved 3-strike dynamic circuit breakers", mark(no_tripped)),
            format!("{} Current phase reached `package` or `review` (now `{}`)", mark(s.phase >= ReversePhase::Package), s.phase.as_str()),
            format!(
                "[ ] Manual check: reproducible replay verified (2-3x read-only/offline, or single authorized check for side-effect endpoints) + counterexample tested"
            ),
            format!("[ ] Manual check: ANALYSIS.md updated & no raw credentials/tokens/cookies committed"),
        ];
        if has_index {
            lines.push("[ ] Workspace index mode detected: APP_ANALYSIS_INDEX.md synced".into());
        } else {
            lines.push("[x] Single-project mode (no APP_ANALYSIS_INDEX.md in work root; index sync not required)".into());
        }
        ToolOutput::ok(lines.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bp_core::tool::RunEnv;
    use serde_json::json;
    use tokio_util::sync::CancellationToken;

    fn ctx(dir: &Path) -> ToolCtx {
        ToolCtx {
            cwd: dir.into(),
            session_id: "s".into(),
            call_id: "c".into(),
            cancel: CancellationToken::new(),
            steered: Default::default(),
            env: Arc::new(RunEnv::default()),
        }
    }

    #[tokio::test]
    async fn gate_blocks_deliverable_writes_and_injection_until_locked() {
        let dir = tempfile::tempdir().unwrap();
        let ctrl = ReverseController::new(dir.path().to_path_buf(), true);
        let tool = ReverseTool { controller: ctrl.clone() };
        let hook = ReverseHook { controller: ctrl.clone(), tool_spec: tool.spec() };

        let msg = Message::assistant(vec![]);
        // Before gate: writing to repo file is blocked, writing to .bp/reverse/ is allowed.
        let a1 = json!({"filePath": "client.py", "content": "x"});
        let blocked = hook
            .before_tool(&ToolCallView { id: "1", name: "write", args: &a1, message: &msg, part_index: 0 })
            .await;
        assert!(matches!(blocked, ToolGate::Block(_)));
        let a2 = json!({"filePath": ".bp/reverse/notes.md", "content": "x"});
        let draft = hook
            .before_tool(&ToolCallView { id: "2", name: "write", args: &a2, message: &msg, part_index: 0 })
            .await;
        assert!(matches!(draft, ToolGate::Allow));

        // Pre-gate bash blocks frida injection but allows read-only probes.
        let a3 = json!({"command": "frida -U -f com.example.app -l hook.js"});
        let frida = hook
            .before_tool(&ToolCallView { id: "3", name: "bash", args: &a3, message: &msg, part_index: 0 })
            .await;
        assert!(matches!(frida, ToolGate::Block(_)));
        let a4 = json!({"command": "frida --version && adb devices"});
        let probe = hook
            .before_tool(&ToolCallView { id: "4", name: "bash", args: &a4, message: &msg, part_index: 0 })
            .await;
        assert!(matches!(probe, ToolGate::Allow));

        // Cannot advance to recon before locking gate.
        let skip = tool.execute(json!({"action": "set_phase", "phase": "recon"}), &ctx(dir.path())).await;
        assert!(skip.is_error);

        // Lock gate and advance to recon -> writes now allowed.
        let g = tool
            .execute(
                json!({
                    "action": "set_gate",
                    "target": "example.com",
                    "platform": "web",
                    "version": "1.0",
                    "scope": "authorized local API replay",
                    "environment": "macOS local",
                    "tools": "python3 3.12, curl 8.7",
                    "existing": "none",
                    "delivery": "pure_protocol_script",
                    "risks": "rate limit",
                    "next": "inspect read-only GET endpoint"
                }),
                &ctx(dir.path()),
            )
            .await;
        assert!(!g.is_error, "{}", g.text);
        let p = tool.execute(json!({"action": "set_phase", "phase": "recon"}), &ctx(dir.path())).await;
        assert!(!p.is_error, "{}", p.text);
        let a5 = json!({"filePath": "client.py", "content": "x"});
        let allowed = hook
            .before_tool(&ToolCallView { id: "5", name: "write", args: &a5, message: &msg, part_index: 0 })
            .await;
        assert!(matches!(allowed, ToolGate::Allow));
    }

    #[tokio::test]
    async fn circuit_breaker_evidence_persistence_and_phase_rules() {
        let dir = tempfile::tempdir().unwrap();
        let ctrl = ReverseController::new(dir.path().to_path_buf(), true);
        let tool = ReverseTool { controller: ctrl.clone() };
        let c = ctx(dir.path());

        // Lock gate first.
        let _ = tool
            .execute(
                json!({
                    "action": "set_gate",
                    "target": "libdemo.so",
                    "platform": "android",
                    "version": "2.1",
                    "scope": "authorized lab sample",
                    "environment": "arm64 device",
                    "tools": "readelf",
                    "existing": "none",
                    "delivery": "report",
                    "risks": "anti-debug",
                    "next": "check ELF sections"
                }),
                &c,
            )
            .await;

        // 3 consecutive dynamic failures trip the breaker.
        assert!(!tool.execute(json!({"action": "record_attempt", "chain": "libdemo/init", "result": "fail"}), &c).await.is_error);
        assert!(!tool.execute(json!({"action": "record_attempt", "chain": "libdemo/init", "result": "fail"}), &c).await.is_error);
        let third = tool.execute(json!({"action": "record_attempt", "chain": "libdemo/init", "result": "fail"}), &c).await;
        assert!(third.is_error && third.text.contains("CIRCUIT BREAKER TRIPPED"), "{}", third.text);

        // State persists to disk across controller restarts (compaction / resume safety).
        let reloaded = ReverseController::new(dir.path().to_path_buf(), true);
        assert!(reloaded.state.lock().unwrap().tripped_chains.contains("libdemo/init"));
        assert!(reloaded.state.lock().unwrap().gate.is_some());

        // Cannot skip phases or roll back without reason.
        assert!(tool.execute(json!({"action": "set_phase", "phase": "verify"}), &c).await.is_error);
        assert!(!tool.execute(json!({"action": "set_phase", "phase": "recon"}), &c).await.is_error);
        assert!(tool.execute(json!({"action": "set_phase", "phase": "intake"}), &c).await.is_error);
        assert!(!tool.execute(json!({"action": "set_phase", "phase": "intake", "reason": "scope changed"}), &c).await.is_error);

        // Supersede evidence preserves history.
        let e1 = tool.execute(json!({"action": "add_evidence", "level": "E3", "summary": "guessed XOR key", "source": "strings"}), &c).await;
        assert!(e1.text.contains("ev-001"));
        let e2 = tool.execute(json!({"action": "add_evidence", "level": "E1", "summary": "observed AES-GCM in runtime hook", "source": "trace.log"}), &c).await;
        assert!(e2.text.contains("ev-002"));
        let sup = tool.execute(json!({"action": "supersede_evidence", "id": "ev-001", "status": "contradicted", "superseded_by": "ev-002"}), &c).await;
        assert!(!sup.is_error);

        // Playbook lookup & fuzzy suggestion on unknown id.
        let pb = tool.execute(json!({"action": "playbook", "id": "android/native-gates"}), &c).await;
        assert!(!pb.is_error && pb.text.contains("Ordered Native Gates"));
        let unknown = tool.execute(json!({"action": "playbook", "id": "android/nope"}), &c).await;
        assert!(unknown.is_error && unknown.text.contains("Closest matches:"));
    }
}

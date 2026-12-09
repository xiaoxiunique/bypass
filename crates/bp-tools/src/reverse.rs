//! Reverse Mode: an evidence-driven reverse-engineering workflow. A Startup
//! Gate (before it is locked, writes go only to `.bp/reverse/` or a temp
//! dir and bash runs read-only probes, `reverse_bash`), graded evidence, a
//! 3-strike circuit breaker on dynamic attempts (once tripped, the injection
//! CLIs are refused until new static evidence resets it), state that
//! outlives compaction (`.bp/reverse/state.json`), and playbooks read on
//! demand. Subagents share the session's controller, so the gate holds
//! for them too.
//!
//! The prompt cache holds: the state reaches the model on each user message
//! (stored with it, so it is sent the same way every time after) and in the
//! `reverse` tool's results, never as a per-request tail. The tool is
//! registered hidden and joins the tool list the first time Reverse Mode is
//! on, then stays: a session started with `--reverse` has it from its first
//! request, and `/reverse on` later costs one re-read, `/reverse off` none.

use crate::reverse_inspect;
use crate::reverse_pack::PackCatalog;
use async_trait::async_trait;
use bp_core::hooks::{Hooks, ToolCallView, ToolGate, TurnRequest};
use bp_core::tool::{arg_opt_str, arg_str};
use bp_core::{Tool, ToolCtx, ToolOutput};
use bp_llm::ToolSpec;
use bp_types::{Message, Part};
use chrono::{DateTime, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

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
    /// When each chain tripped: a reset needs static evidence newer than it.
    #[serde(default)]
    pub tripped_at: BTreeMap<String, DateTime<Utc>>,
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
            tripped_at: BTreeMap::new(),
            phase_history: Vec::new(),
        }
    }
}

pub struct ReverseController {
    cwd: PathBuf,
    active: Mutex<bool>,
    /// The `reverse` tool is in the request's tool list (from the first
    /// time Reverse Mode is on, for good: see the module note).
    exposed: AtomicBool,
    /// The playbook catalog goes with the next user message, once after
    /// Reverse Mode turns on.
    announce: AtomicBool,
    state: Mutex<ReverseState>,
    /// Why `state.json` could not be read. Nothing is written over it until
    /// the user fixes or moves it.
    load_error: Mutex<Option<String>>,
    /// Read on first use: a session not in Reverse Mode never reads it.
    catalog: Mutex<Option<PackCatalog>>,
    /// Configured MCP servers `(name, enabled)` reported by `reverse(action="probe")`.
    mcp_servers: Mutex<Vec<(String, bool)>>,
}

impl ReverseController {
    pub fn new(cwd: PathBuf, active: bool) -> Arc<Self> {
        let (state, load_error) = if active { loaded(&cwd) } else { (ReverseState::default(), None) };
        Arc::new(ReverseController {
            cwd,
            active: Mutex::new(active),
            exposed: AtomicBool::new(active),
            announce: AtomicBool::new(active),
            state: Mutex::new(state),
            load_error: Mutex::new(load_error),
            catalog: Mutex::new(None),
            mcp_servers: Mutex::new(Vec::new()),
        })
    }

    pub fn set_mcp_servers(&self, servers: Vec<(String, bool)>) {
        *self.mcp_servers.lock().unwrap() = servers;
    }

    pub fn is_active(&self) -> bool {
        *self.active.lock().unwrap()
    }

    pub fn set_active(&self, on: bool) {
        let mut active = self.active.lock().unwrap();
        if on && !*active {
            let (state, err) = loaded(&self.cwd);
            *self.state.lock().unwrap() = state;
            *self.load_error.lock().unwrap() = err;
            *self.catalog.lock().unwrap() = None;
            self.exposed.store(true, Ordering::Relaxed);
            self.announce.store(true, Ordering::Relaxed);
        }
        *active = on;
    }

    fn catalog(&self) -> MutexGuard<'_, Option<PackCatalog>> {
        let mut c = self.catalog.lock().unwrap();
        if c.is_none() {
            *c = Some(PackCatalog::load(&self.cwd));
        }
        c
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
        let warn = if s.tripped_chains.is_empty() && self.load_error.lock().unwrap().is_none() { "" } else { "!" };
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
        if let Some(e) = self.load_error.lock().unwrap().as_deref() {
            lines.push(format!("state: {e}"));
        }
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

    /// One change to the state, under a lock on `.bp/reverse/state.lock` and
    /// applied to what is on disk, so two sessions in one project (a TUI and
    /// a cron run) add to each other's records rather than overwrite them.
    fn update<R>(&self, f: impl FnOnce(&mut ReverseState) -> Result<R, String>) -> Result<R, String> {
        if let Some(e) = self.load_error.lock().unwrap().clone() {
            return Err(format!("{e}; fix or move it, then `/reverse on` again (nothing was written over it)"));
        }
        let path = state_path(&self.cwd);
        let dir = path.parent().unwrap_or(&self.cwd);
        std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join("state.lock"))
            .map_err(|e| format!("cannot open the state lock: {e}"))?;
        lock.lock().map_err(|e| format!("cannot lock the state: {e}"))?;
        let mut state = self.state.lock().unwrap();
        let mut next = match load_state(&self.cwd) {
            Ok(Some(on_disk)) => on_disk,
            Ok(None) => state.clone(),
            Err(e) => {
                *self.load_error.lock().unwrap() = Some(e.clone());
                return Err(format!("{e}; nothing was written over it"));
            }
        };
        let out = f(&mut next)?;
        persist(&path, &next)?;
        *state = next;
        Ok(out)
    }

    /// The state, for the user message it rides on: the gate, the phase,
    /// the latest evidence, tripped breakers; the playbook catalog once.
    fn reminder(&self) -> String {
        let s = self.state.lock().unwrap().clone();
        let mut out = String::from("<system-reminder>\n<reverse-mode-state>\n");
        out.push_str("Reverse Mode is ON: evidence-driven workflow, `reverse` tool for state, gate and playbooks.\n");
        out.push_str(&format!("- Phase: `{}`\n", s.phase.as_str()));
        if let Some(e) = self.load_error.lock().unwrap().as_deref() {
            out.push_str(&format!("- State file unreadable ({e}): tell the user; no state change is saved until it is fixed.\n"));
        }
        match &s.gate {
            Some(g) => out.push_str(&format!(
                "- Gate LOCKED: target=`{}` platform=`{}` scope=`{}` delivery=`{}`\n",
                g.target, g.platform, g.scope, g.delivery
            )),
            None => out.push_str("- Gate NOT LOCKED: bash runs read-only probes only and files can be written only under `.bp/reverse/` or a temp dir. Probe, then call `reverse(action=\"set_gate\", ...)` with what you observed.\n"),
        }
        let active_ev: Vec<&EvidenceRecord> = s.evidence.iter().filter(|e| e.status == EvidenceStatus::Active).collect();
        if !active_ev.is_empty() {
            out.push_str(&format!("- Active evidence ({}), latest:\n", active_ev.len()));
            for e in active_ev.iter().rev().take(6).rev() {
                out.push_str(&format!("  * {} [{}]: {} ({})\n", e.id, e.level.as_str(), e.summary, e.source));
            }
        }
        if !s.tripped_chains.is_empty() {
            let chains: Vec<&str> = s.tripped_chains.iter().map(String::as_str).collect();
            out.push_str(&format!(
                "- CIRCUIT BREAKER TRIPPED on [{}]: frida, objection and the like are refused. Go back to static analysis; record what you find as E3 evidence and reset with `reverse(action=\"reset_attempt\", chain=..., evidence=<its id>, reason=...)`.\n",
                chains.join(", ")
            ));
        }
        out.push_str("- Inspect actions: `probe` (Step 0 triage), `slice_text` (minified JS byte-offset/search/beautify), `inspect_bin` (`hex`/`strings`/`entropy`), `triage_har` (redacted API grouping).\n");
        if self.announce.swap(false, Ordering::Relaxed) {
            let platform = s.gate.as_ref().map(|g| g.platform.clone()).filter(|p| p != "unknown");
            let cat = self.catalog();
            let list = cat.as_ref().map(|c| c.format_catalog(platform.as_deref(), None, None)).unwrap_or_default();
            out.push_str("- Playbooks, read one with `reverse(action=\"playbook\", id=...)`:\n");
            out.push_str(&list);
            out.push('\n');
        } else {
            out.push_str("- Playbooks: `reverse(action=\"playbooks\")` lists them.\n");
        }
        out.push_str("</reverse-mode-state>\n</system-reminder>");
        out
    }
}

/// The state on disk, or a default one and why the file could not be read.
fn loaded(cwd: &Path) -> (ReverseState, Option<String>) {
    match load_state(cwd) {
        Ok(s) => (s.unwrap_or_default(), None),
        Err(e) => (ReverseState::default(), Some(e)),
    }
}

fn persist(path: &Path, state: &ReverseState) -> Result<(), String> {
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    let bytes = serde_json::to_vec_pretty(state).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, bytes).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("cannot rename {}: {e}", path.display()))
}

fn state_path(cwd: &Path) -> PathBuf {
    cwd.join(".bp/reverse/state.json")
}

/// `Ok(None)`: no state yet. `Err`: a file that cannot be read or parsed,
/// which is not to be written over.
fn load_state(cwd: &Path) -> Result<Option<ReverseState>, String> {
    let path = state_path(cwd);
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{} cannot be read: {e}", path.display())),
    };
    serde_json::from_slice(&bytes).map(Some).map_err(|e| format!("{} is not valid Reverse Mode state: {e}", path.display()))
}

pub(crate) fn is_reverse_draft_path(path: &str, cwd: &Path) -> bool {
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
    let paths = crate::patch::touched_paths(input);
    !paths.is_empty() && paths.into_iter().all(|p| is_reverse_draft_path(p, cwd))
}

/// Paths allowed to store raw captured traffic/artifacts (exempt from credential redaction).
fn is_raw_capture_path(path: &str, cwd: &Path) -> bool {
    if is_reverse_draft_path(path, cwd) {
        return true;
    }
    let p = crate::fs_tools::resolve(cwd, path);
    if let Ok(rel) = p.strip_prefix(cwd) {
        if let Some(first) = rel.components().next() {
            let name = first.as_os_str().to_string_lossy().to_ascii_lowercase();
            return matches!(name.as_str(), "captures" | "artifacts" | ".captures");
        }
    }
    false
}

/// Extract `(path, added_text)` pairs from an `apply_patch` unified patch input.
fn patch_added_entries(input: &str) -> Vec<(&str, String)> {
    let mut out: Vec<(&str, String)> = Vec::new();
    let mut current_path: Option<&str> = None;
    let mut current_buf = String::new();
    for line in input.lines() {
        if let Some(p) = line
            .strip_prefix("*** Update File: ")
            .or_else(|| line.strip_prefix("*** Add File: "))
            .or_else(|| line.strip_prefix("*** Move to: "))
        {
            if let Some(prev) = current_path.take() {
                if !current_buf.is_empty() {
                    out.push((prev, std::mem::take(&mut current_buf)));
                }
            }
            current_path = Some(p.trim());
        } else if line.starts_with("*** ") {
            if let Some(prev) = current_path.take() {
                if !current_buf.is_empty() {
                    out.push((prev, std::mem::take(&mut current_buf)));
                }
            }
        } else if current_path.is_some() && line.starts_with('+') && !line.starts_with("+++") {
            current_buf.push_str(&line[1..]);
            current_buf.push('\n');
        }
    }
    if let Some(prev) = current_path {
        if !current_buf.is_empty() {
            out.push((prev, current_buf));
        }
    }
    out
}

fn looks_like_placeholder(val: &str) -> bool {
    let low = val.to_ascii_lowercase();
    low.contains("redacted")
        || low.contains("placeholder")
        || low.contains("example")
        || low.contains("your_")
        || low.contains("dummy")
        || low.contains("fake")
        || low.contains("xxxx")
        || low.contains("****")
        || low.contains("${")
        || low.contains("os.environ")
        || low.contains("process.env")
        || low.contains("std::env")
        || val.starts_with('<')
        || val.starts_with('{')
}

/// Detect high-confidence live credentials in deliverable docs/scripts without echoing values.
fn detect_secret_in_text(text: &str) -> Option<&'static str> {
    if text.contains("-----BEGIN PRIVATE KEY-----")
        || text.contains("-----BEGIN RSA PRIVATE KEY-----")
        || text.contains("-----BEGIN EC PRIVATE KEY-----")
        || text.contains("-----BEGIN OPENSSH PRIVATE KEY-----")
    {
        return Some("PEM private key block");
    }

    static JWT_RE: OnceLock<Regex> = OnceLock::new();
    let jwt = JWT_RE.get_or_init(|| {
        Regex::new(r"eyJ[A-Za-z0-9_-]{12,}\.eyJ[A-Za-z0-9_-]{12,}\.[A-Za-z0-9_-]{16,}").unwrap()
    });
    if let Some(m) = jwt.find(text) {
        if !looks_like_placeholder(m.as_str()) {
            return Some("raw JWT token");
        }
    }

    static API_KEY_RE: OnceLock<Regex> = OnceLock::new();
    let api_key = API_KEY_RE.get_or_init(|| {
        Regex::new(r"\b(?:sk-[A-Za-z0-9_-]{24,}|ghp_[A-Za-z0-9]{30,}|github_pat_[A-Za-z0-9_]{30,}|AKIA[0-9A-Z]{16}|AIza[0-9A-Za-z_-]{35})\b").unwrap()
    });
    if let Some(m) = api_key.find(text) {
        if !looks_like_placeholder(m.as_str()) {
            return Some("live API key");
        }
    }

    static BEARER_RE: OnceLock<Regex> = OnceLock::new();
    let bearer = BEARER_RE.get_or_init(|| {
        Regex::new(r"(?i)Bearer\s+([A-Za-z0-9._~+/=-]{28,})").unwrap()
    });
    for cap in bearer.captures_iter(text) {
        if let Some(tok) = cap.get(1) {
            let s = tok.as_str();
            if !looks_like_placeholder(s) && s.chars().any(|c| c.is_ascii_digit()) && s.chars().any(|c| c.is_ascii_alphabetic()) {
                return Some("raw Bearer token");
            }
        }
    }

    static COOKIE_RE: OnceLock<Regex> = OnceLock::new();
    let cookie = COOKIE_RE.get_or_init(|| {
        Regex::new(r"(?im)(?:^|['\x22\s])Cookie['\x22]?\s*[:=]\s*['\x22]?([^'\x22\r\n]{48,})").unwrap()
    });
    for cap in cookie.captures_iter(text) {
        if let Some(val) = cap.get(1) {
            let s = val.as_str();
            if s.contains('=') && !looks_like_placeholder(s) {
                return Some("raw Cookie header");
            }
        }
    }

    None
}

/// External MCP tools that mutate target state, inject hooks, patch binaries, replay traffic, or drive UI.
fn is_mutating_reverse_mcp(tool_name: &str) -> bool {
    let Some((_, op)) = tool_name.split_once("__") else {
        return false;
    };
    let low = op.to_ascii_lowercase();
    // Strip nested proxy prefixes (e.g. `amux_amux__ida-pro__patch` -> `patch`).
    let action = low.rsplit("__").next().unwrap_or(low.as_str());
    const MUTATING_EXACT: &[&str] = &[
        "patch",
        "patch_asm",
        "put_int",
        "inject_hook",
        "hook_function",
        "create_hook",
        "inject_preload_script",
        "inject_stealth",
        "reverse_replay_entry",
        "start_live_capture",
        "reverse_start_live_analysis",
        "reset_environment",
        "throttling",
        "click",
        "click_element",
        "fill",
        "fill_form",
        "type_text",
        "press_key",
        "drag",
        "set_value",
        "upload_file",
        "navigate_page",
        "evaluate_script",
        "evaluate_on_callframe",
        "py_eval",
        "handle_dialog",
        "perform_secondary_action",
    ];
    MUTATING_EXACT.contains(&action)
        || action.starts_with("inject_")
        || action.starts_with("patch_")
        || action.starts_with("start_live_")
}

/// MCP tools that perform live dynamic hooking/instrumentation/breakpoint injection.
fn is_dynamic_injection_mcp(tool_name: &str) -> bool {
    let Some((_, op)) = tool_name.split_once("__") else {
        return false;
    };
    let low = op.to_ascii_lowercase();
    let action = low.rsplit("__").next().unwrap_or(low.as_str());
    matches!(
        action,
        "inject_hook"
            | "hook_function"
            | "create_hook"
            | "inject_preload_script"
            | "trace_function"
            | "set_breakpoint"
            | "set_breakpoint_on_text"
            | "break_on_xhr"
    )
}

/// Identify the dynamic-injection chain key for a tool call, if it is a dynamic injection attempt.
fn dynamic_chain_of(call: &ToolCallView<'_>) -> Option<String> {
    if call.name == "bash" {
        let cmd = call.args.get("command").and_then(|v| v.as_str()).unwrap_or("");
        return crate::reverse_bash::injection(cmd).map(|tool| format!("bash:{tool}"));
    }
    if is_dynamic_injection_mcp(call.name) {
        return Some(format!("mcp:{}", call.name));
    }
    None
}

/// Heuristic detection of dynamic injection crash/attach/anti-debug failures in tool output.
fn looks_like_dynamic_crash(out: &ToolOutput) -> bool {
    if out.is_error {
        return true;
    }
    let low = out.text.to_ascii_lowercase();
    const SIGNALS: &[&str] = &[
        "sigkill",
        "sigsegv",
        "sigtrap",
        "sigabrt",
        "process terminated",
        "process crashed",
        "failed to attach",
        "failed to spawn",
        "unable to find process",
        "unable to connect to remote frida-server",
        "frida.processnotfounderror",
        "frida.transporterror",
        "frida.servernotrunningerror",
        "ptrace",
        "tracerpid",
        "anti-debug",
        "killed: 9",
        "segmentation fault",
    ];
    SIGNALS.iter().any(|s| low.contains(s))
}

pub struct ReverseHook {
    pub controller: Arc<ReverseController>,
    pub tool_spec: ToolSpec,
}

#[async_trait]
impl Hooks for ReverseHook {
    async fn on_user_message(&self, m: &mut Message) {
        if self.controller.is_active() && !m.synthetic {
            m.parts.push(Part::Text { text: self.controller.reminder() });
        }
    }

    async fn prepare_request(&self, req: &mut TurnRequest, _messages: &[Message]) {
        if self.controller.exposed.load(Ordering::Relaxed) && !req.tools.iter().any(|t| t.name == self.tool_spec.name) {
            req.tools.push(self.tool_spec.clone());
        }
    }

    async fn before_tool(&self, call: &ToolCallView<'_>) -> ToolGate {
        if !self.controller.is_active() {
            return ToolGate::Allow;
        }
        let (phase, has_gate, tripped) = {
            let s = self.controller.state.lock().unwrap();
            (s.phase, s.gate.is_some(), s.tripped_chains.iter().cloned().collect::<Vec<_>>())
        };
        let cwd = &self.controller.cwd;

        // 1. Credential Redaction Gate (always active in Reverse Mode for non-capture deliverables).
        match call.name {
            "write" => {
                let path = call.args.get("filePath").and_then(|v| v.as_str()).unwrap_or("");
                let content = call.args.get("content").and_then(|v| v.as_str()).unwrap_or("");
                if !is_raw_capture_path(path, cwd) {
                    if let Some(kind) = detect_secret_in_text(content) {
                        return ToolGate::Block(format!(
                            "Reverse Mode redaction gate blocked writing a {kind} into `{path}`. Replace live credentials/tokens/cookies with placeholders or env vars (`os.environ[...]`), or store raw captures under `captures/` or `.bp/reverse/`."
                        ));
                    }
                }
            }
            "edit" => {
                let path = call.args.get("filePath").and_then(|v| v.as_str()).unwrap_or("");
                let new_str = call.args.get("newString").and_then(|v| v.as_str()).unwrap_or("");
                if !is_raw_capture_path(path, cwd) {
                    if let Some(kind) = detect_secret_in_text(new_str) {
                        return ToolGate::Block(format!(
                            "Reverse Mode redaction gate blocked editing a {kind} into `{path}`. Replace live credentials/tokens/cookies with placeholders or env vars, or keep raw captures under `captures/` or `.bp/reverse/`."
                        ));
                    }
                }
            }
            "apply_patch" => {
                let input = call.args.get("input").or_else(|| call.args.get("patch")).and_then(|v| v.as_str()).unwrap_or("");
                for (path, added) in patch_added_entries(input) {
                    if !is_raw_capture_path(path, cwd) {
                        if let Some(kind) = detect_secret_in_text(&added) {
                            return ToolGate::Block(format!(
                                "Reverse Mode redaction gate blocked patching a {kind} into `{path}`. Replace live credentials/tokens/cookies with placeholders or env vars, or keep raw captures under `captures/` or `.bp/reverse/`."
                            ));
                        }
                    }
                }
            }
            _ => {}
        }

        // 2. Startup Gate enforcement (pre-gate read-only boundary, including mutating MCP tools).
        if phase == ReversePhase::Intake || !has_gate {
            match call.name {
                "write" | "edit" => {
                    let path = call.args.get("filePath").and_then(|v| v.as_str()).unwrap_or("");
                    if !is_reverse_draft_path(path, cwd) {
                        return ToolGate::Block(
                            "Reverse Mode intake gate is not locked yet: writes are only allowed under `.bp/reverse/` or temp directories. Finish Step 0 read-only probes and call `reverse(action=\"set_gate\", ...)` first.".into(),
                        );
                    }
                }
                "apply_patch" => {
                    let input = call.args.get("input").or_else(|| call.args.get("patch")).and_then(|v| v.as_str()).unwrap_or("");
                    if !patch_only_changes_drafts(input, cwd) {
                        return ToolGate::Block(
                            "Reverse Mode intake gate is not locked yet: patches may only touch `.bp/reverse/` or temp drafts until `reverse(action=\"set_gate\", ...)` is recorded.".into(),
                        );
                    }
                }
                "bash" => {
                    let cmd = call.args.get("command").and_then(|v| v.as_str()).unwrap_or("");
                    if let Err(why) = crate::reverse_bash::read_only(cmd, cwd) {
                        return ToolGate::Block(format!(
                            "Reverse Mode intake gate is not locked yet, so bash runs read-only probes only ({why}): ls, cat, file, strings, otool, readelf, grep/rg, find, ps, `adb devices`, `adb shell getprop`, `git log`, `<tool> --version`, output to /dev/null, `.bp/reverse/` or a temp dir. Lock the gate with `reverse(action=\"set_gate\", ...)` first, or ask the user."
                        ));
                    }
                }
                name if is_mutating_reverse_mcp(name) => {
                    return ToolGate::Block(format!(
                        "Reverse Mode intake gate is not locked yet: mutating/injecting MCP tool `{name}` is blocked during Step 0. Use read-only MCP queries or `reverse(action=\"probe\", ...)` first, then lock the gate via `reverse(action=\"set_gate\", ...)`."
                    ));
                }
                _ => {}
            }
        } else if !tripped.is_empty() {
            // 3. Tripped circuit breaker hard lock (blocks dynamic injection CLI and MCP hooks).
            if let Some(chain) = dynamic_chain_of(call) {
                return ToolGate::Block(format!(
                    "The circuit breaker is tripped on [{}]: dynamic injection (`{chain}`) is refused after {MAX_DYNAMIC_FAILURES} failed attempts. Go back to static analysis, record the finding as E3 evidence and reset with `reverse(action=\"reset_attempt\", chain=..., evidence=<its id>, reason=...)`.",
                    tripped.join(", ")
                ));
            }
        }
        ToolGate::Allow
    }

    async fn after_tool(&self, call: &ToolCallView<'_>, out: &mut ToolOutput) {
        if !self.controller.is_active() {
            return;
        }
        let (phase, has_gate) = {
            let s = self.controller.state.lock().unwrap();
            (s.phase, s.gate.is_some())
        };
        if phase == ReversePhase::Intake || !has_gate {
            return;
        }
        let Some(chain) = dynamic_chain_of(call) else {
            return;
        };
        let failed = looks_like_dynamic_crash(out);
        let res = self.controller.update(|s| {
            if s.tripped_chains.contains(&chain) {
                return Ok(None);
            }
            if !failed {
                s.attempts.insert(chain.clone(), 0);
                return Ok(Some(0u32));
            }
            let count = s.attempts.entry(chain.clone()).or_insert(0);
            *count += 1;
            let cur = *count;
            if cur >= MAX_DYNAMIC_FAILURES {
                s.tripped_chains.insert(chain.clone());
                s.tripped_at.insert(chain.clone(), Utc::now());
            }
            Ok(Some(cur))
        });
        if let Ok(Some(cur)) = res {
            if cur >= MAX_DYNAMIC_FAILURES {
                out.text.push_str(&format!(
                    "\n\n[Reverse Mode Circuit Breaker] Auto-tripped on `{chain}` after {cur}/{MAX_DYNAMIC_FAILURES} consecutive dynamic failures. Further dynamic injection calls are now hard-blocked. Return to static analysis, record new E3 evidence via `reverse(action=\"add_evidence\", level=\"E3\", ...)`, and unlock with `reverse(action=\"reset_attempt\", chain=\"{chain}\", evidence=<id>, reason=\"...\")`."
                ));
            } else if cur > 0 {
                out.text.push_str(&format!(
                    "\n\n[Reverse Mode] Recorded dynamic failure {cur}/{MAX_DYNAMIC_FAILURES} on `{chain}` (breaker trips at {MAX_DYNAMIC_FAILURES})."
                ));
            }
        }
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
        "Manage Reverse Mode state, Startup Gate, phased progression, graded evidence (E1-E4), 3-strike dynamic circuit breaker, on-demand playbooks, and read-only reverse inspection (`probe`, `slice_text`, `inspect_bin`, `triage_har`). Persists to `.bp/reverse/state.json` across compactions. A tripped breaker refuses frida and kin until reset_attempt cites new E3 (static) evidence.".into()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": [
                        "status",
                        "probe",
                        "slice_text",
                        "inspect_bin",
                        "triage_har",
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
                "target": {"type": "string", "description": "probe/set_gate: local file/dir path, app name, domain, package, or bundle id"},
                "path": {"type": "string", "description": "slice_text/inspect_bin/triage_har: local file path relative to cwd or absolute"},
                "offset": {"description": "slice_text/inspect_bin: byte offset as integer or hex string (e.g. 0 or \"0x1000\")"},
                "length": {"type": "integer", "description": "slice_text (64..16384, default 4000) / inspect_bin hex (16..4096, default 256)"},
                "query": {"type": "string", "description": "slice_text (regex offset search) / inspect_bin strings (substring filter) / triage_har (URL filter)"},
                "format": {"type": "boolean", "description": "slice_text: force lightweight JS/JSON beautification (auto-enabled for minified JS)"},
                "mode": {"type": "string", "description": "inspect_bin: hex | strings | entropy (default hex)"},
                "min_len": {"type": "integer", "description": "inspect_bin strings: minimum ASCII string length (4..64, default 6)"},
                "host": {"type": "string", "description": "triage_har: optional hostname substring filter"},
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
                "reason": {"type": "string", "description": "set_phase (required on rollback) / reset_attempt (what the new static evidence shows)"},
                "evidence": {"type": "string", "description": "reset_attempt: id of an active E3 (static) evidence record added after the breaker tripped"},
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
            "probe" => self.exec_probe(&args).await,
            "slice_text" => self.exec_slice_text(&args).await,
            "inspect_bin" => self.exec_inspect_bin(&args).await,
            "triage_har" => self.exec_triage_har(&args).await,
            "set_gate" => self.exec_set_gate(&args),
            "set_phase" => self.exec_set_phase(&args),
            "add_evidence" => self.exec_add_evidence(&args),
            "supersede_evidence" => self.exec_supersede_evidence(&args),
            "record_attempt" => self.exec_record_attempt(&args),
            "reset_attempt" => self.exec_reset_attempt(&args),
            "playbooks" => {
                let cat = self.controller.catalog();
                let Some(cat) = cat.as_ref() else { return ToolOutput::err("no playbook catalog") };
                ToolOutput::ok(cat.format_catalog(arg_opt_str(&args, "platform"), arg_opt_str(&args, "phase"), arg_opt_str(&args, "tag")))
            }
            "playbook" => {
                let id = match arg_str(&args, "id") {
                    Ok(i) => i.trim(),
                    Err(e) => return ToolOutput::err(e),
                };
                let cat = self.controller.catalog();
                let Some(cat) = cat.as_ref() else { return ToolOutput::err("no playbook catalog") };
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
    async fn exec_probe(&self, args: &serde_json::Value) -> ToolOutput {
        let cwd = self.controller.cwd.clone();
        let target = arg_opt_str(args, "target")
            .or_else(|| arg_opt_str(args, "path"))
            .map(str::to_string);
        let mcps = self.controller.mcp_servers.lock().unwrap().clone();
        match tokio::task::spawn_blocking(move || reverse_inspect::probe(&cwd, target.as_deref(), &mcps)).await {
            Ok(Ok(text)) => ToolOutput::ok(text),
            Ok(Err(e)) => ToolOutput::err(e),
            Err(e) => ToolOutput::err(format!("probe task failed: {e}")),
        }
    }

    async fn exec_slice_text(&self, args: &serde_json::Value) -> ToolOutput {
        let path = match arg_opt_str(args, "path").or_else(|| arg_opt_str(args, "target")).map(str::trim) {
            Some(p) if !p.is_empty() => p.to_string(),
            _ => return ToolOutput::err("slice_text requires non-empty `path`"),
        };
        let offset = match reverse_inspect::parse_offset(args.get("offset")) {
            Ok(o) => o,
            Err(e) => return ToolOutput::err(e),
        };
        let length = args.get("length").and_then(|v| v.as_u64()).unwrap_or(4000) as usize;
        let query = arg_opt_str(args, "query").map(str::to_string);
        let format_js = args.get("format").and_then(|v| v.as_bool());
        let cwd = self.controller.cwd.clone();
        match tokio::task::spawn_blocking(move || {
            reverse_inspect::slice_text(&cwd, &path, offset, length, query.as_deref(), format_js)
        })
        .await
        {
            Ok(Ok(text)) => ToolOutput::ok(text),
            Ok(Err(e)) => ToolOutput::err(e),
            Err(e) => ToolOutput::err(format!("slice_text task failed: {e}")),
        }
    }

    async fn exec_inspect_bin(&self, args: &serde_json::Value) -> ToolOutput {
        let path = match arg_opt_str(args, "path").or_else(|| arg_opt_str(args, "target")).map(str::trim) {
            Some(p) if !p.is_empty() => p.to_string(),
            _ => return ToolOutput::err("inspect_bin requires non-empty `path`"),
        };
        let offset = match reverse_inspect::parse_offset(args.get("offset")) {
            Ok(o) => o,
            Err(e) => return ToolOutput::err(e),
        };
        let length = args.get("length").and_then(|v| v.as_u64()).unwrap_or(256) as usize;
        let mode = arg_opt_str(args, "mode").unwrap_or("hex").to_string();
        let min_len = args.get("min_len").and_then(|v| v.as_u64()).unwrap_or(6) as usize;
        let query = arg_opt_str(args, "query").map(str::to_string);
        let cwd = self.controller.cwd.clone();
        match tokio::task::spawn_blocking(move || {
            reverse_inspect::inspect_bin(&cwd, &path, offset, length, &mode, min_len, query.as_deref())
        })
        .await
        {
            Ok(Ok(text)) => ToolOutput::ok(text),
            Ok(Err(e)) => ToolOutput::err(e),
            Err(e) => ToolOutput::err(format!("inspect_bin task failed: {e}")),
        }
    }

    async fn exec_triage_har(&self, args: &serde_json::Value) -> ToolOutput {
        let path = match arg_opt_str(args, "path").or_else(|| arg_opt_str(args, "target")).map(str::trim) {
            Some(p) if !p.is_empty() => p.to_string(),
            _ => return ToolOutput::err("triage_har requires non-empty `path`"),
        };
        let host = arg_opt_str(args, "host").map(str::to_string);
        let query = arg_opt_str(args, "query").map(str::to_string);
        let cwd = self.controller.cwd.clone();
        match tokio::task::spawn_blocking(move || {
            reverse_inspect::triage_har(&cwd, &path, host.as_deref(), query.as_deref())
        })
        .await
        {
            Ok(Ok(text)) => ToolOutput::ok(text),
            Ok(Err(e)) => ToolOutput::err(e),
            Err(e) => ToolOutput::err(format!("triage_har task failed: {e}")),
        }
    }

    fn exec_set_gate(&self, args: &serde_json::Value) -> ToolOutput {
        const FIELDS: [&str; 10] = ["target", "platform", "version", "scope", "environment", "tools", "existing", "delivery", "risks", "next"];
        let mut v: Vec<String> = Vec::with_capacity(FIELDS.len());
        for k in FIELDS {
            match arg_opt_str(args, k).map(str::trim).filter(|s| !s.is_empty()) {
                Some(s) => v.push(s.to_string()),
                None => return ToolOutput::err(format!("set_gate requires non-empty `{k}` (use \"unknown\" if unobservable)")),
            }
        }
        let [target, platform, version, scope, environment, tools, existing, delivery, risks, next]: [String; 10] = v.try_into().expect("ten fields");
        let gate = ReverseGate { target, platform: platform.to_ascii_lowercase(), version, scope, environment, tools, existing, delivery, risks, next, locked_at: Utc::now() };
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
        if let Err(e) = self.controller.update(|s| {
            s.gate = Some(gate);
            Ok(())
        }) {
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
        let r = self.controller.update(|s| {
            let cur = s.phase;
            if target == cur {
                return Ok(format!("Already in phase `{}`.", cur.as_str()));
            }
            if target > cur {
                if s.gate.is_none() {
                    return Err("Cannot leave `intake` before locking Startup Gate via `reverse(action=\"set_gate\", ...)`.".into());
                }
                if target as usize > cur as usize + 1 {
                    return Err(format!(
                        "Cannot skip phases (`{}` -> `{}`). Advance one stage at a time so exit criteria are verified.",
                        cur.as_str(),
                        target.as_str()
                    ));
                }
                if matches!(target, ReversePhase::Package | ReversePhase::Review) {
                    let has_strong = s.evidence.iter().any(|e| e.status == EvidenceStatus::Active && matches!(e.level, EvidenceLevel::E1 | EvidenceLevel::E2));
                    if !has_strong {
                        return Err(format!(
                            "Cannot advance to `{}` without at least one active E1 (runtime) or E2 (offline replay) evidence record.",
                            target.as_str()
                        ));
                    }
                }
            } else if reason.is_none() {
                return Err(format!(
                    "Rolling back phase (`{}` -> `{}`) requires a non-empty `reason` explaining which hypothesis was disproved.",
                    cur.as_str(),
                    target.as_str()
                ));
            }
            s.phase = target;
            s.phase_history.push(PhaseTransition { from: cur, to: target, reason: reason.clone(), at: Utc::now() });
            let suffix = reason.as_ref().map(|r| format!(" (reason: {r})")).unwrap_or_default();
            Ok(format!("Phase updated: `{}` -> `{}`{suffix}", cur.as_str(), target.as_str()))
        });
        match r {
            Ok(msg) => ToolOutput::ok(msg),
            Err(e) => ToolOutput::err(e),
        }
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
        let r = self.controller.update(|s| {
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
            Ok(id)
        });
        match r {
            Ok(id) => ToolOutput::ok(format!("Recorded {id} ({}): {summary} [{source}]", level.as_str())),
            Err(e) => ToolOutput::err(e),
        }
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
        let r = self.controller.update(|s| {
            let Some(rec) = s.evidence.iter_mut().find(|e| e.id == id) else {
                return Err(format!("No evidence record `{id}` found."));
            };
            rec.status = status;
            rec.superseded_by = by.clone();
            if note.is_some() {
                rec.note = note;
            }
            Ok(())
        });
        match r {
            Ok(()) => ToolOutput::ok(format!("Marked `{id}` as `{status_s}`{}", by.map(|b| format!(" (replaced by {b})")).unwrap_or_default())),
            Err(e) => ToolOutput::err(e),
        }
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
        let r = self.controller.update(|s| {
            if s.tripped_chains.contains(&chain) {
                return Err(format!("The circuit breaker on `{chain}` is tripped: no dynamic attempts until `reset_attempt` cites new E3 (static) evidence."));
            }
            if result == "ok" {
                s.attempts.insert(chain.clone(), 0);
                return Ok(None);
            }
            let count = s.attempts.entry(chain.clone()).or_insert(0);
            *count += 1;
            let cur = *count;
            if cur >= MAX_DYNAMIC_FAILURES {
                s.tripped_chains.insert(chain.clone());
                s.tripped_at.insert(chain.clone(), Utc::now());
            }
            Ok(Some(cur))
        });
        match r {
            Err(e) => ToolOutput::err(e),
            Ok(None) => ToolOutput::ok(format!("Dynamic attempt on `{chain}` succeeded; consecutive failure count reset to 0.")),
            Ok(Some(cur)) if cur >= MAX_DYNAMIC_FAILURES => ToolOutput::err(format!(
                "CIRCUIT BREAKER TRIPPED on `{chain}` ({cur}/{MAX_DYNAMIC_FAILURES} consecutive dynamic failures). frida, objection and the like are refused now. Go back to static analysis (call graph, maps, syscall/pc/lr), record what you find as E3 evidence, then `reverse(action=\"reset_attempt\", chain=\"{chain}\", evidence=<its id>, reason=\"...\")`."
            )),
            Ok(Some(cur)) => ToolOutput::ok(format!("Recorded dynamic failure {cur}/{MAX_DYNAMIC_FAILURES} on `{chain}`.")),
        }
    }

    fn exec_reset_attempt(&self, args: &serde_json::Value) -> ToolOutput {
        let chain = match arg_str(args, "chain").map(str::trim) {
            Ok(v) if !v.is_empty() => v.to_string(),
            _ => return ToolOutput::err("reset_attempt requires non-empty `chain`"),
        };
        let reason = match arg_str(args, "reason").map(str::trim) {
            Ok(v) if !v.is_empty() => v.to_string(),
            _ => return ToolOutput::err("reset_attempt requires non-empty `reason` saying what the new static evidence shows"),
        };
        let evidence = arg_opt_str(args, "evidence").map(str::trim).unwrap_or("").to_string();
        let r = self.controller.update(|s| {
            if s.tripped_chains.contains(&chain) {
                // Static evidence found since the trip, or the breaker stays.
                let since = s.tripped_at.get(&chain).copied().unwrap_or(DateTime::<Utc>::MIN_UTC);
                let fresh = s.evidence.iter().any(|e| e.id == evidence && e.status == EvidenceStatus::Active && e.level == EvidenceLevel::E3 && e.created_at > since);
                if !fresh {
                    return Err(format!(
                        "reset_attempt on a tripped chain needs `evidence`: the id of an active E3 (static) record added after it tripped{}. Record the static finding with `add_evidence` first.",
                        if evidence.is_empty() { String::new() } else { format!(" (`{evidence}` is not one)") }
                    ));
                }
            }
            s.attempts.insert(chain.clone(), 0);
            s.tripped_chains.remove(&chain);
            s.tripped_at.remove(&chain);
            Ok(())
        });
        match r {
            Ok(()) => ToolOutput::ok(format!("Circuit breaker reset for `{chain}` (new static evidence: {reason}).")),
            Err(e) => ToolOutput::err(e),
        }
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

    async fn gate(tool: &ReverseTool, c: &ToolCtx) -> ToolOutput {
        let args = json!({
            "action": "set_gate", "target": "libdemo.so", "platform": "android", "version": "2.1",
            "scope": "authorized lab sample", "environment": "arm64 device", "tools": "readelf",
            "existing": "none", "delivery": "report", "risks": "anti-debug", "next": "check ELF sections"
        });
        tool.execute(args, c).await
    }

    async fn gate_of(hook: &ReverseHook, name: &str, args: serde_json::Value) -> ToolGate {
        let msg = Message::assistant(vec![]);
        hook.before_tool(&ToolCallView { id: "x", name, args: &args, message: &msg, part_index: 0 }).await
    }

    #[tokio::test]
    async fn the_state_rides_on_user_messages_and_the_tool_list_stays_put() {
        let dir = tempfile::tempdir().unwrap();
        let ctrl = ReverseController::new(dir.path().to_path_buf(), false);
        let tool = ReverseTool { controller: ctrl.clone() };
        let hook = ReverseHook { controller: ctrl.clone(), tool_spec: tool.spec() };
        let req = |step| TurnRequest { system: "s".into(), tools: vec![], model: bp_core::testkit::model("http://x"), thinking: None, step, tail: vec![] };

        // Off: nothing added anywhere.
        let mut r = req(1);
        hook.prepare_request(&mut r, &[]).await;
        assert!(r.tools.is_empty() && r.tail.is_empty());
        let mut m = Message::user("hi");
        hook.on_user_message(&mut m).await;
        assert_eq!(m.parts.len(), 1);

        // On: the tool joins the list, the state goes with the user message
        // (the catalog once), never as a per-request tail.
        ctrl.set_active(true);
        let mut m = Message::user("start");
        hook.on_user_message(&mut m).await;
        let first = m.text();
        assert!(first.contains("<reverse-mode-state>") && first.contains("core/gate-and-evidence"), "{first}");
        let mut m2 = Message::user("next");
        hook.on_user_message(&mut m2).await;
        assert!(!m2.text().contains("core/gate-and-evidence"), "the catalog goes once");
        for step in 1..3 {
            let mut r = req(step);
            hook.prepare_request(&mut r, &[]).await;
            assert_eq!(r.tools.len(), 1);
            assert!(r.tail.is_empty());
        }

        // Off again: the tool stays listed (removing it re-reads the session), the reminder stops.
        ctrl.set_active(false);
        let mut r = req(1);
        hook.prepare_request(&mut r, &[]).await;
        assert_eq!(r.tools.len(), 1);
        let mut m3 = Message::user("bye");
        hook.on_user_message(&mut m3).await;
        assert_eq!(m3.parts.len(), 1);
    }

    #[tokio::test]
    async fn before_the_gate_bash_reads_only() {
        let dir = tempfile::tempdir().unwrap();
        let ctrl = ReverseController::new(dir.path().to_path_buf(), true);
        let tool = ReverseTool { controller: ctrl.clone() };
        let hook = ReverseHook { controller: ctrl.clone(), tool_spec: tool.spec() };
        for cmd in ["cat > client.py <<EOF\nx\nEOF", "adb -s emulator-5554 install x.apk", "bash -c \"frida -U -f com.x\"", "(frida -U -f com.x)"] {
            assert!(matches!(gate_of(&hook, "bash", json!({"command": cmd})).await, ToolGate::Block(_)), "{cmd}");
        }
        for cmd in ["strings libapp.so | grep frida-server", "which mitmproxy", "file ./frida-server"] {
            assert!(matches!(gate_of(&hook, "bash", json!({"command": cmd})).await, ToolGate::Allow), "{cmd}");
        }
    }

    #[tokio::test]
    async fn a_tripped_breaker_refuses_injection_until_new_static_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let ctrl = ReverseController::new(dir.path().to_path_buf(), true);
        let tool = ReverseTool { controller: ctrl.clone() };
        let hook = ReverseHook { controller: ctrl.clone(), tool_spec: tool.spec() };
        let c = ctx(dir.path());
        assert!(!gate(&tool, &c).await.is_error);
        assert!(!tool.execute(json!({"action": "set_phase", "phase": "recon"}), &c).await.is_error);
        let old = tool.execute(json!({"action": "add_evidence", "level": "E3", "summary": "JNI_OnLoad registers natives", "source": "readelf"}), &c).await;
        assert!(old.text.contains("ev-001"));
        let frida = json!({"command": "timeout 30 frida -U -l hook4.js com.x"});
        assert!(matches!(gate_of(&hook, "bash", frida.clone()).await, ToolGate::Allow));
        for _ in 0..3 {
            tool.execute(json!({"action": "record_attempt", "chain": "libdemo/init", "result": "fail"}), &c).await;
        }
        assert!(matches!(gate_of(&hook, "bash", frida.clone()).await, ToolGate::Block(_)), "tripped: frida is refused");
        assert!(tool.execute(json!({"action": "record_attempt", "chain": "libdemo/init", "result": "ok"}), &c).await.is_error, "no attempts while tripped");
        assert!(tool.execute(json!({"action": "reset_attempt", "chain": "libdemo/init", "reason": "retry"}), &c).await.is_error, "a reason alone does not reset");
        assert!(tool.execute(json!({"action": "reset_attempt", "chain": "libdemo/init", "reason": "old", "evidence": "ev-001"}), &c).await.is_error, "evidence from before the trip does not count");
        let new = tool.execute(json!({"action": "add_evidence", "level": "E3", "summary": "init checks TracerPid first", "source": "objdump -d"}), &c).await;
        assert!(new.text.contains("ev-002"));
        let reset = tool.execute(json!({"action": "reset_attempt", "chain": "libdemo/init", "reason": "TracerPid check", "evidence": "ev-002"}), &c).await;
        assert!(!reset.is_error, "{}", reset.text);
        assert!(matches!(gate_of(&hook, "bash", frida).await, ToolGate::Allow));
    }

    #[tokio::test]
    async fn an_unreadable_state_file_is_never_written_over() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".bp/reverse")).unwrap();
        let path = dir.path().join(".bp/reverse/state.json");
        std::fs::write(&path, "{ truncated").unwrap();
        let ctrl = ReverseController::new(dir.path().to_path_buf(), true);
        let tool = ReverseTool { controller: ctrl.clone() };
        assert!(ctrl.status_text().contains("not valid Reverse Mode state"));
        let r = tool.execute(json!({"action": "add_evidence", "level": "E3", "summary": "x", "source": "y"}), &ctx(dir.path())).await;
        assert!(r.is_error && r.text.contains("nothing was written over it"), "{}", r.text);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ truncated");
    }

    #[tokio::test]
    async fn two_sessions_add_to_each_others_records() {
        let dir = tempfile::tempdir().unwrap();
        let a = ReverseTool { controller: ReverseController::new(dir.path().to_path_buf(), true) };
        let b = ReverseTool { controller: ReverseController::new(dir.path().to_path_buf(), true) };
        let c = ctx(dir.path());
        let ra = a.execute(json!({"action": "add_evidence", "level": "E3", "summary": "from a", "source": "a"}), &c).await;
        let rb = b.execute(json!({"action": "add_evidence", "level": "E3", "summary": "from b", "source": "b"}), &c).await;
        assert!(ra.text.contains("ev-001") && rb.text.contains("ev-002"), "{} / {}", ra.text, rb.text);
        let s = load_state(dir.path()).unwrap().unwrap();
        assert_eq!(s.evidence.iter().map(|e| e.summary.as_str()).collect::<Vec<_>>(), ["from a", "from b"]);
    }

    #[tokio::test]
    async fn redaction_gate_blocks_secrets_in_deliverables_but_allows_captures_and_placeholders() {
        let dir = tempfile::tempdir().unwrap();
        let ctrl = ReverseController::new(dir.path().to_path_buf(), true);
        let tool = ReverseTool { controller: ctrl.clone() };
        let hook = ReverseHook { controller: ctrl.clone(), tool_spec: tool.spec() };
        let c = ctx(dir.path());
        assert!(!gate(&tool, &c).await.is_error);
        assert!(!tool.execute(json!({"action": "set_phase", "phase": "recon"}), &c).await.is_error);

        let jwt = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIiwibmFtZSI6IlVzZXIifQ.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c";
        let blk = gate_of(&hook, "write", json!({"filePath": "ANALYSIS.md", "content": format!("token: {jwt}")})).await;
        match blk {
            ToolGate::Block(msg) => {
                assert!(msg.contains("redaction gate") && msg.contains("JWT"), "{msg}");
                assert!(!msg.contains(jwt), "error message must never echo the secret");
            }
            ToolGate::Allow => panic!("JWT write into ANALYSIS.md must be blocked"),
        }

        // PEM private key via edit and raw Cookie via apply_patch are blocked too.
        let pem = "-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcw\n-----END PRIVATE KEY-----";
        assert!(matches!(
            gate_of(&hook, "edit", json!({"filePath": "client.py", "oldString": "x", "newString": pem})).await,
            ToolGate::Block(_)
        ));
        let cookie_patch = "*** Begin Patch\n*** Add File: replay.py\n+headers = {'Cookie': 'sessionid=abcdef0123456789abcdef0123456789; csrftoken=9876543210abcdef'}\n*** End Patch";
        assert!(matches!(
            gate_of(&hook, "apply_patch", json!({"input": cookie_patch})).await,
            ToolGate::Block(_)
        ));

        // Raw captures directory and placeholders are allowed.
        assert!(matches!(
            gate_of(&hook, "write", json!({"filePath": "captures/raw.txt", "content": jwt})).await,
            ToolGate::Allow
        ));
        assert!(matches!(
            gate_of(&hook, "write", json!({"filePath": "client.py", "content": "headers = {'Authorization': f'Bearer {os.environ[\"TOKEN\"]}'}"})).await,
            ToolGate::Allow
        ));
    }

    #[tokio::test]
    async fn mcp_tiering_blocks_mutating_mcp_before_gate_and_allows_readonly_mcp() {
        let dir = tempfile::tempdir().unwrap();
        let ctrl = ReverseController::new(dir.path().to_path_buf(), true);
        let tool = ReverseTool { controller: ctrl.clone() };
        let hook = ReverseHook { controller: ctrl.clone(), tool_spec: tool.spec() };

        for mutating in [
            "ida-pro__patch",
            "amux_amux__ida-pro__put_int",
            "js-reverse__inject_hook",
            "amux_amux__charles__reverse_replay_entry",
            "chrome-devtools__evaluate_script",
        ] {
            assert!(
                matches!(gate_of(&hook, mutating, json!({})).await, ToolGate::Block(_)),
                "{mutating} should be blocked pre-gate"
            );
        }
        for readonly in [
            "ida-pro__decompile",
            "amux_amux__ida-pro__list_funcs",
            "js-reverse__get_script_source",
            "charles__query_recorded_traffic",
            "chrome-devtools__list_network_requests",
        ] {
            assert!(
                matches!(gate_of(&hook, readonly, json!({})).await, ToolGate::Allow),
                "{readonly} should be allowed pre-gate"
            );
        }
    }

    #[tokio::test]
    async fn after_tool_auto_trips_breaker_and_before_tool_locks_until_e3_reset() {
        let dir = tempfile::tempdir().unwrap();
        let ctrl = ReverseController::new(dir.path().to_path_buf(), true);
        let tool = ReverseTool { controller: ctrl.clone() };
        let hook = ReverseHook { controller: ctrl.clone(), tool_spec: tool.spec() };
        let c = ctx(dir.path());
        assert!(!gate(&tool, &c).await.is_error);
        assert!(!tool.execute(json!({"action": "set_phase", "phase": "recon"}), &c).await.is_error);

        let msg = Message::assistant(vec![]);
        let frida_args = json!({"command": "frida -U -f com.demo.app -l hook.js"});
        let call = ToolCallView { id: "c1", name: "bash", args: &frida_args, message: &msg, part_index: 0 };

        // 3 consecutive crash outputs automatically trip the circuit breaker.
        for i in 1..=3 {
            let mut out = ToolOutput::ok("Process terminated (SIGKILL) while attaching");
            hook.after_tool(&call, &mut out).await;
            if i < 3 {
                assert!(out.text.contains(&format!("{i}/3")), "{}", out.text);
            } else {
                assert!(out.text.contains("Auto-tripped on `bash:frida`"), "{}", out.text);
            }
        }

        // Both bash frida and dynamic-injection MCP tools are now hard-blocked.
        assert!(matches!(gate_of(&hook, "bash", frida_args.clone()).await, ToolGate::Block(_)));
        assert!(matches!(gate_of(&hook, "js-reverse__inject_hook", json!({})).await, ToolGate::Block(_)));

        // Adding new static E3 evidence and resetting unlocks dynamic calls.
        let ev = tool
            .execute(
                json!({"action": "add_evidence", "level": "E3", "summary": "found anti-frida pthread", "source": "objdump"}),
                &c,
            )
            .await;
        assert!(ev.text.contains("ev-001"), "{}", ev.text);
        let rst = tool
            .execute(
                json!({"action": "reset_attempt", "chain": "bash:frida", "evidence": "ev-001", "reason": "identified pthread check"}),
                &c,
            )
            .await;
        assert!(!rst.is_error, "{}", rst.text);
        assert!(matches!(gate_of(&hook, "bash", frida_args).await, ToolGate::Allow));
    }

    #[tokio::test]
    async fn reverse_inspect_actions_work_through_reverse_tool() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("app.js"), "var a=1;function sign(x){return x+42;}var b=2;").unwrap();
        let ctrl = ReverseController::new(dir.path().to_path_buf(), true);
        ctrl.set_mcp_servers(vec![("ida-pro".into(), true)]);
        let tool = ReverseTool { controller: ctrl };
        let c = ctx(dir.path());

        let probed = tool.execute(json!({"action": "probe", "target": "app.js"}), &c).await;
        assert!(!probed.is_error && probed.text.contains("ida-pro: enabled"), "{}", probed.text);

        let searched = tool.execute(json!({"action": "slice_text", "path": "app.js", "query": "function sign"}), &c).await;
        assert!(!searched.is_error && searched.text.contains("@ offset 8"), "{}", searched.text);

        let hex = tool.execute(json!({"action": "inspect_bin", "path": "app.js", "mode": "hex", "length": 16}), &c).await;
        assert!(!hex.is_error && hex.text.contains("00000000"), "{}", hex.text);
    }
}

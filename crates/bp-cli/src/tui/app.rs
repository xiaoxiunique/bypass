//! TUI state: the transcript built from agent events, the input box, and
//! what keys do. Key semantics for pending input follow Codex.

use super::input::Input;
use bp_core::inbox::merge;
use bp_core::{Handle, PendingInput};
use bp_types::{AgentEvent, Delta, PendingItem, SessionState, TurnEndReason};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use serde_json::Value;
use std::time::Instant;
use tokio::sync::mpsc;

/// Work for the task that owns the agent.
pub enum Job {
    Prompt(PendingInput),
    Scheduled(Box<crate::sched::LiveJob>),
    /// Decide from the conversation as it stands (`/auto` with no goal).
    Pursue,
    /// Repeat a supervisor check interrupted by a process restart.
    ResumeCheck,
    Undo,
    Redo,
    Compact,
    SetModel(String),
    SetThinking(String),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ToolStatus {
    Running,
    Ok,
    Error,
}

#[derive(Debug, Clone)]
pub enum Item {
    /// `images`: the paths of the images sent with it.
    User {
        text: String,
        images: Vec<String>,
    },
    Assistant {
        text: String,
        thinking: String,
        done: bool,
    },
    /// `command` is the whole of a bash command (`summary` has its first line).
    /// `path` is the file a write or edit touched, relative to the project.
    Tool {
        id: String,
        name: String,
        summary: String,
        command: String,
        path: String,
        status: ToolStatus,
        output: String,
        diff: Value,
    },
    Notice(String),
    Error(String),
    /// "Worked for 1m 19s · …" after a turn.
    Done(String),
    /// The card shown when the TUI opens.
    Welcome {
        model: String,
        thinking: String,
        cwd: String,
        resumed: bool,
    },
    /// `/ask`: a side question and, once it comes, its answer
    /// (shown only; never part of the conversation).
    /// `note` says what it cost.
    Side {
        label: String,
        question: String,
        answer: Option<Result<String, String>>,
        note: String,
    },
    /// A compaction: what it did, and the summary the conversation goes on from.
    Compacted {
        head: String,
        summary: String,
    },
}

/// `/ask` answers as they arrive: (item id, answer or error).
pub type SideAnswers =
    std::sync::Arc<std::sync::Mutex<Vec<(u64, Result<(String, String), String>)>>>;

/// What the input's pop-up lists.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MenuKind {
    Command,
    /// A live session, after `/ask `.
    Peer,
    /// A file, after `@`.
    File,
    /// A feature of `.bp/features.md`, after `#`.
    Feature,
}

/// Completion data loaded in the background.
#[derive(Default)]
pub struct Completions {
    /// Raised when something arrives, for redraws.
    pub gen: u64,
    peers: Option<(Instant, Vec<crate::socket::Peer>)>,
    /// Projects whose newest session is closed, found with the peers.
    closed: Vec<crate::side::Closed>,
    peers_loading: bool,
    /// File lists by source: "" for this project, else a session id.
    files: std::collections::HashMap<String, Vec<String>>,
    files_loading: std::collections::HashSet<String>,
    /// The features of the indexes here and below, with when they were read.
    features: Option<(Instant, Vec<crate::features::Feature>)>,
    features_loading: bool,
}

/// One open `question` call.
pub struct Ask {
    pub id: String,
    pub questions: Vec<Question>,
    /// The question being answered.
    pub at: usize,
    pub cursor: usize,
    pub chosen: Vec<bool>,
    pub custom: String,
    pub answers: Vec<Vec<String>>,
}

pub struct Question {
    pub text: String,
    pub header: String,
    pub options: Vec<(String, String)>,
    pub multiple: bool,
}

impl Ask {
    fn from(id: String, v: &Value) -> Self {
        let questions: Vec<Question> = v
            .as_array()
            .into_iter()
            .flatten()
            .map(|q| Question {
                text: q
                    .get("question")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                header: q
                    .get("header")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                options: q
                    .get("options")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .map(|o| {
                        (
                            o.get("label")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            o.get("description")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                        )
                    })
                    .collect(),
                multiple: q.get("multiple").and_then(Value::as_bool).unwrap_or(false),
            })
            .collect();
        let n = questions.first().map(|q| q.options.len()).unwrap_or(0);
        Ask {
            id,
            questions,
            at: 0,
            cursor: 0,
            chosen: vec![false; n],
            custom: String::new(),
            answers: Vec::new(),
        }
    }

    pub fn current(&self) -> Option<&Question> {
        self.questions.get(self.at)
    }

    /// Record the current question's answer; true when all are answered.
    fn commit(&mut self) -> bool {
        let Some(q) = self.current() else { return true };
        // On the line for one's own answer with nothing typed: no answer yet.
        if !q.multiple && self.custom.trim().is_empty() && self.cursor >= q.options.len() {
            return false;
        }
        let mut a: Vec<String> = Vec::new();
        if !self.custom.trim().is_empty() {
            a.push(self.custom.trim().to_string());
        } else if q.multiple {
            a = q
                .options
                .iter()
                .zip(&self.chosen)
                .filter(|(_, c)| **c)
                .map(|((l, _), _)| l.clone())
                .collect();
        } else if let Some((l, _)) = q.options.get(self.cursor) {
            a.push(l.clone());
        }
        self.answers.push(a);
        self.at += 1;
        self.cursor = 0;
        self.custom.clear();
        self.chosen = vec![false; self.current().map(|q| q.options.len()).unwrap_or(0)];
        self.at >= self.questions.len()
    }
}

pub struct Entry {
    /// Unique for the session, so rendering can cache by it.
    pub id: u64,
    pub item: Item,
    /// Bumped on every change, so rendering can cache wrapped lines.
    pub version: u64,
}

type QuietLoopResults = std::sync::Arc<std::sync::Mutex<Vec<(u32, Result<String, String>)>>>;

pub struct App {
    pub handle: Handle,
    pub jobs: mpsc::UnboundedSender<Job>,
    pub items: Vec<Entry>,
    pub input: Input,
    next_id: u64,
    /// Lines the transcript is scrolled up from the bottom.
    pub scroll: usize,
    /// Streamed text not shown yet: (is thinking, text). Revealed a few
    /// characters a frame so output flows instead of arriving in bursts.
    backlog: std::collections::VecDeque<(bool, String)>,
    /// `/sessions`: the list to pick another session from.
    pub picker: Option<Picker>,
    /// Leave this session for another: `Some(id)`, or `None` for a new one.
    pub switch: Option<Option<String>>,
    /// The session's MCP servers; `/mcp` switches them.
    pub mcp: Option<std::sync::Arc<bp_tools::mcp::Mcp>>,
    /// How fast the model answers this session.
    pub speed: Speed,
    /// How the prompt cache served it.
    pub cache: CacheWatch,
    pub spend: Spend,
    /// For list prices.
    pub prices: bp_llm::Registry,
    /// The model's task list (`todowrite`): (content, status), shown above
    /// the input until it is all done and the user moves on.
    pub todos: Vec<(String, String)>,
    /// Skills found at start: in the `/` menu, run as `/name args`.
    pub skills: std::sync::Arc<Vec<bp_tools::skills::Skill>>,
    /// Subagents started with `task`: the live panel and `/agents`.
    pub fleet: Option<std::sync::Arc<bp_tools::fleet::Fleet>>,
    /// `/mcp` list open, with its highlighted row.
    pub mcp_sel: Option<usize>,
    /// `/loop`: prompts repeated in this session.
    pub loops: Vec<super::loops::Loop>,
    loop_next_id: u32,
    /// When a main-session loop run was sent whose turn has not ended yet.
    loop_started: Option<Instant>,
    /// The loop id that owns the currently running main-session turn.
    active_loop_id: Option<u32>,
    /// `self.items.len()` when `active_loop_id` was dispatched, so we only
    /// inspect replies produced by *this* run (never stale prior replies).
    active_loop_items_len: usize,
    /// Completed results from isolated `--quiet` loop runs.
    quiet_loop_results: QuietLoopResults,
    /// Cancellation tokens for in-flight isolated `--quiet` loop runs.
    quiet_loop_cancels: std::collections::HashMap<u32, tokio_util::sync::CancellationToken>,
    /// Throttle polling `~/.bp/jobs.json` for active-session jobs (no daemon needed).
    last_job_poll: Option<Instant>,
    /// `/side`: the side conversation, while one is open.
    pub side_chat: Option<super::side_chat::SideChat>,
    /// Builds side conversations.
    pub children: Option<std::sync::Arc<crate::child::Children>>,
    /// Hard USD budget guardrail (`--max-cost` / `/budget`).
    pub budget: Option<std::sync::Arc<bp_core::budget::Budget>>,
    /// Reverse Mode controller (`--reverse` / `/reverse`).
    pub reverse: Option<std::sync::Arc<bp_tools::reverse::ReverseController>>,
    /// `/tui`: the highlighted row of the settings panel, while it is open.
    pub settings_sel: Option<usize>,
    /// `/tui` and `/mcp`: switches made with Space, applied on Enter (row
    /// key → on). Esc drops them.
    pub pending: std::collections::BTreeMap<String, bool>,
    /// What the TUI shows (`/tui`).
    pub prefs: super::settings::Prefs,
    /// `/goal`: pursued by the runner after every turn.
    pub goal: crate::goal::SharedGoal,
    /// `/summary`: what the agent is doing, above the input.
    pub summary: crate::summary::Shared,
    /// The session's title, kept current (`/rename`).
    pub titles: crate::title::Shared,
    /// `/ask` answers as they arrive: (item id, answer).
    pub side: SideAnswers,
    /// Live sessions and file lists for the input's pop-up.
    pub completions: std::sync::Arc<std::sync::Mutex<Completions>>,
    /// The completions' `gen` last drawn.
    pub completions_seen: u64,
    /// The summary's `gen` last drawn.
    pub summary_seen: u64,
    /// Read attached images' text (OCR) and send it along.
    pub image_ocr: bool,
    /// OCR results by image path, filled in the background.
    pub ocr_texts: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, String>>>,
    /// Where the summary was drawn: a click there opens its history.
    pub summary_area: Option<ratatui::layout::Rect>,
    /// The transcript's area and its rows as last drawn, for selecting.
    pub transcript_area: ratatui::layout::Rect,
    pub screen_rows: Vec<String>,
    /// Text being or just selected with the mouse: (anchor, end).
    pub selection: Option<(super::select::Pos, super::select::Pos)>,
    selecting: bool,
    /// A word for the input's title, for a moment ("Copied 120 characters").
    pub toast: Option<(String, Instant)>,
    /// The summary history open, scrolled up this many entries.
    pub summary_view: Option<usize>,
    /// Highlighted row of the slash-command menu.
    pub menu_sel: usize,
    /// Input text for which Esc closed the menu.
    menu_dismissed: Option<String>,
    pub state: SessionState,
    pub state_msg: Option<String>,
    pub steers: Vec<PendingItem>,
    pub rejected: Vec<PendingItem>,
    pub queued: Vec<PendingItem>,
    pub model: String,
    pub thinking: String,
    pub plan: bool,
    pub modes: std::sync::Arc<bp_tools::mode::Modes>,
    pub context_tokens: u64,
    pub context_limit: u64,
    pub session_id: String,
    pub cwd: String,
    pub quit: bool,
    last_ctrl_c: Option<Instant>,
    /// Steers taken by Esc, sent as a new turn once the abort lands.
    resend: Option<PendingInput>,
    pub started: Instant,
    /// When the running turn began; with its output tokens so far (finished
    /// messages) and the characters of the one streaming now.
    pub turn_started: Option<Instant>,
    pub turn_tokens: u64,
    pub stream_chars: usize,
    pub dirty: bool,
    pub ask: Option<Ask>,
    pub questions: Option<std::sync::Arc<bp_tools::agents::Questions>>,
    pub title: Option<String>,
    /// Images attached to the next message: (path, mime).
    pub images: Vec<(String, String)>,
}

/// A pasted path, if it names an image file: quotes, `file://` and
/// backslash-escaped spaces (how Finder drops paths) are undone.
pub fn image_path(pasted: &str) -> Option<(String, String)> {
    let t = pasted.trim().trim_matches(['"', '\'']);
    let t = t.strip_prefix("file://").unwrap_or(t).replace("\\ ", " ");
    if t.contains('\n') {
        return None;
    }
    let lower = t.to_ascii_lowercase();
    let mime = [
        ("png", "image/png"),
        ("jpg", "image/jpeg"),
        ("jpeg", "image/jpeg"),
        ("gif", "image/gif"),
        ("webp", "image/webp"),
    ]
    .iter()
    .find(|(e, _)| lower.ends_with(&format!(".{e}")))?
    .1;
    std::path::Path::new(&t)
        .is_file()
        .then(|| (t.to_string(), mime.to_string()))
}

/// The text in an image, by OCR (macOS Vision via JXA; empty when none, or not on macOS).
fn ocr(path: &str) -> String {
    bp_llm::image_text(path)
}

/// One image's OCR text as it goes with the message.
const OCR_MAX_CHARS: usize = 3000;
/// Marks where the OCR texts start in a sent message (hidden in the UI).
pub const OCR_MARK: &str = "\n\n<image-text ";

/// The clipboard's image (a screenshot), saved as a PNG under ~/.bp/tmp.
fn clipboard_image() -> Option<(String, String)> {
    let dir = bp_core::config::state_dir().join("tmp");
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join(format!(
        "paste-{}.png",
        chrono::Local::now().format("%Y%m%d-%H%M%S")
    ));
    let script = format!(
        "try\nset d to the clipboard as «class PNGf»\nset f to open for access POSIX file \"{}\" with write permission\nwrite d to f\nclose access f\nreturn \"ok\"\nend try",
        path.display()
    );
    let out = std::process::Command::new("osascript")
        .arg("-e")
        .arg(script)
        .output()
        .ok()?;
    (String::from_utf8_lossy(&out.stdout).trim() == "ok" && path.is_file())
        .then(|| (path.display().to_string(), "image/png".into()))
}

/// Response speed, per model request: time to the first token (network,
/// queueing, a slow start) and output tokens a second once it streams.
/// How the provider's prompt cache served this session: a request that
/// mostly missed it is pointed out, with the likely reason, since it is
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Lightweight structural snapshot of a sent request's prefix, used by `/cache`
/// to pinpoint the exact divergence point when a prompt cache misses.
#[derive(Debug, Clone)]
pub struct PrefixSnapshot {
    pub model: String,
    pub thinking: Option<bp_llm::ThinkingLevel>,
    pub fingerprint: u64,
    pub system_bytes: usize,
    pub system_hash: u64,
    pub system_lines: Vec<String>,
    pub tool_names: Vec<String>,
    pub tools_hash: u64,
    pub msg_hashes: Vec<(bp_types::Role, u64, usize)>,
}

impl PrefixSnapshot {
    pub fn from_sent(s: &bp_core::Sent) -> Self {
        let mut tools_h: u64 = 0xcbf29ce484222325;
        let mut tool_names = Vec::with_capacity(s.tools.len());
        for t in &s.tools {
            tool_names.push(t.name.clone());
            for chunk in [
                t.name.as_bytes(),
                t.description.as_bytes(),
                &serde_json::to_vec(&t.parameters).unwrap_or_default(),
            ] {
                for &b in chunk {
                    tools_h ^= b as u64;
                    tools_h = tools_h.wrapping_mul(0x100000001b3);
                }
            }
        }
        let msg_hashes = s
            .context
            .iter()
            .map(|m| {
                let raw = serde_json::to_vec(m).unwrap_or_default();
                (m.role, fnv1a(&raw), raw.len())
            })
            .collect();
        PrefixSnapshot {
            model: s.model.label(),
            thinking: s.thinking,
            fingerprint: s.fingerprint,
            system_bytes: s.system.len(),
            system_hash: fnv1a(s.system.as_bytes()),
            system_lines: s.system.lines().map(str::to_string).collect(),
            tool_names,
            tools_hash: tools_h,
            msg_hashes,
        }
    }

    /// Pinpoints the earliest layer where `self` diverged from `prev`'s prefix.
    /// `None` means `prev`'s prefix is byte-identical inside `self`.
    pub fn diff_from(&self, prev: &PrefixSnapshot) -> Option<String> {
        if prev.model != self.model && !prev.model.ends_with('/') {
            return Some(format!("model changed ({} → {})", prev.model, self.model));
        }
        if prev.thinking != self.thinking {
            let fmt = |t: Option<bp_llm::ThinkingLevel>| t.map(|l| l.as_str()).unwrap_or("default");
            return Some(format!("thinking level changed ({} → {})", fmt(prev.thinking), fmt(self.thinking)));
        }
        if prev.system_hash != self.system_hash {
            let max = prev.system_lines.len().max(self.system_lines.len());
            for i in 0..max {
                let a = prev.system_lines.get(i).map(String::as_str);
                let b = self.system_lines.get(i).map(String::as_str);
                if a != b {
                    let clip = |s: Option<&str>| -> String {
                        match s {
                            Some(t) => {
                                let p: String = t.chars().take(60).collect();
                                format!("{p:?}")
                            }
                            None => "<EOF>".into(),
                        }
                    };
                    return Some(format!(
                        "system prompt diverged at line {} ({} → {} B): {} → {}",
                        i + 1,
                        prev.system_bytes,
                        self.system_bytes,
                        clip(a),
                        clip(b)
                    ));
                }
            }
            return Some(format!(
                "system prompt bytes changed ({} → {} B)",
                prev.system_bytes, self.system_bytes
            ));
        }
        if prev.tools_hash != self.tools_hash {
            let added: Vec<&str> = self
                .tool_names
                .iter()
                .filter(|t| !prev.tool_names.contains(t))
                .map(String::as_str)
                .collect();
            let removed: Vec<&str> = prev
                .tool_names
                .iter()
                .filter(|t| !self.tool_names.contains(t))
                .map(String::as_str)
                .collect();
            if !added.is_empty() || !removed.is_empty() {
                let mut parts = Vec::new();
                if !added.is_empty() {
                    parts.push(format!("added [{}]", added.join(", ")));
                }
                if !removed.is_empty() {
                    parts.push(format!("removed [{}]", removed.join(", ")));
                }
                return Some(format!("tool list changed ({})", parts.join("; ")));
            }
            return Some(format!(
                "tool schema or order changed ({} tools)",
                self.tool_names.len()
            ));
        }
        let common = prev.msg_hashes.len().min(self.msg_hashes.len());
        for i in 0..common {
            let (r1, h1, b1) = prev.msg_hashes[i];
            let (r2, h2, b2) = self.msg_hashes[i];
            if r1 != r2 || h1 != h2 {
                return Some(format!(
                    "message #{} ({:?}) mutated in-place ({} → {} B)",
                    i + 1,
                    r2,
                    b1,
                    b2
                ));
            }
        }
        if self.msg_hashes.len() < prev.msg_hashes.len() {
            return Some(format!(
                "message history shortened ({} → {} messages; compaction or /undo)",
                prev.msg_hashes.len(),
                self.msg_hashes.len()
            ));
        }
        None
    }
}

/// billed at the full input price.
#[derive(Default)]
pub struct CacheWatch {
    /// The previous request: when it ended, its model, and its input —
    /// what the next request could find in the cache (what it adds is new
    /// either way).
    last: Option<(std::time::SystemTime, String, u64, Option<u64>)>,
    pub read: u64,
    pub write: u64,
    pub total_input: u64,
    pub requests: u32,
    pub missed: u64,
    pub misses: u32,
    pub saved_usd: f64,
    pub missed_usd: f64,
    prev_snap: Option<PrefixSnapshot>,
    last_snap: Option<PrefixSnapshot>,
    last_diff: Option<String>,
    last_miss_detail: Option<String>,
}

/// A miss below this many input tokens is not worth a word.
const MISS_MIN: u64 = 20_000;

impl CacheWatch {
    /// For a resumed session: when its last request was.
    pub fn resumed(
        &mut self,
        at: std::time::SystemTime,
        model: String,
        input: u64,
        prefix: Option<u64>,
    ) {
        self.last = Some((at, model, input, prefix));
    }

    /// After a compaction: the history was rewritten on purpose, so the
    /// next request has nothing to find; it starts the count afresh.
    pub fn rebuilt(&mut self) {
        self.last = None;
        self.prev_snap = None;
        self.last_snap = None;
        self.last_diff = Some("prefix rebuilt intentionally (compaction)".into());
    }

    /// Record the latest request's structural prefix snapshot for `/cache`.
    pub fn note_snapshot(&mut self, sent: &bp_core::Sent) {
        let next = PrefixSnapshot::from_sent(sent);
        if let Some(prev) = &self.last_snap {
            self.last_diff = next.diff_from(prev);
        }
        self.prev_snap = self.last_snap.replace(next);
    }

    /// After a request; `Some(notice)` when most of its input missed.
    /// `prefix`: the request's system-prompt-and-tools fingerprint, when known.
    /// `price`: the model's list price, when known.
    pub fn note(
        &mut self,
        u: &bp_types::Usage,
        model: &str,
        prefix: Option<u64>,
        price: Option<&bp_llm::models::Price>,
    ) -> Option<String> {
        let now = std::time::SystemTime::now();
        let total = u.input + u.cache_read + u.cache_write;
        let prev = self.last.replace((now, model.to_string(), total, prefix));
        self.requests += 1;
        self.total_input += total;
        self.read += u.cache_read;
        self.write += u.cache_write;
        if let Some(p) = price {
            if u.cache_read > 0 || u.cache_write > 0 {
                self.saved_usd += p.cache_net_savings(u);
            }
        }
        let (prev_at, prev_model, cacheable, prev_prefix) = prev?;
        if cacheable < MISS_MIN || u.cache_read * 2 >= cacheable {
            return None;
        }
        let uncached = cacheable - u.cache_read.min(cacheable);
        self.missed += uncached;
        self.misses += 1;
        let why = if let Some(d) = &self.last_diff {
            d.clone()
        } else if prev_model != model && !prev_model.ends_with('/') {
            format!("the model changed ({prev_model} → {model}); caches are per model")
        } else if prev_prefix.zip(prefix).is_some_and(|(a, b)| a != b) {
            "bp's system prompt or tool list changed since then (an update, an MCP server switched), so the prefix differs".to_string()
        } else {
            let gap = now
                .duration_since(prev_at)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            if gap >= 30 * 60 {
                format!(
                    "the last request was {} ago, and the provider had dropped it",
                    duration(gap)
                )
            } else {
                format!("prefix was byte-identical (last request {} ago): likely provider TTL expiry or upstream routing change", duration(gap))
            }
        };
        let extra = price
            .map(|p| {
                let m = p.missed(uncached, total);
                self.missed_usd += m;
                format!(
                    " (~{} more than from the cache, at list price)",
                    bp_llm::models::dollars(m)
                )
            })
            .unwrap_or_default();
        let msg = format!(
            "⚠ {} Cache miss: of the {} tokens the cache could have served, {}% came from it — {why}. {} tokens billed at the full input price{extra}.",
            chrono::Local::now().format("%H:%M:%S"),
            short_count(cacheable),
            u.cache_read.min(cacheable) * 100 / cacheable,
            short_count(uncached)
        );
        self.last_miss_detail = Some(format!(
            "{} ({}% hit of {} cacheable): {why}{extra}",
            chrono::Local::now().format("%H:%M:%S"),
            u.cache_read.min(cacheable) * 100 / cacheable,
            short_count(cacheable),
        ));
        Some(msg)
    }

    pub fn report(&self) -> String {
        let all = self.read + self.missed;
        if all == 0 {
            return "cache: no requests yet".into();
        }
        format!(
            "cache: {} input served from it · {} it could have served missed it, in {} request(s)",
            short_count(self.read),
            short_count(self.missed),
            self.misses
        )
    }

    /// Detailed Prompt Cache X-Ray report for `/cache`.
    pub fn xray(&self) -> String {
        if self.requests == 0 {
            return "Prompt cache X-Ray: no requests sent yet.".into();
        }
        let hit_pct = (self.read * 100).checked_div(self.total_input).unwrap_or(0);
        let mut lines = vec![
            format!(
                "Prompt Cache X-Ray ({} request(s))",
                self.requests
            ),
            format!(
                "  tokens:  {} total input · {} cache read ({hit_pct}% hit) · {} cache write · {} misses",
                short_count(self.total_input),
                short_count(self.read),
                short_count(self.write),
                self.misses
            ),
        ];
        if self.saved_usd.abs() > 0.0 || self.missed_usd > 0.0 {
            let net = if self.saved_usd < 0.0 {
                format!("-{}", bp_llm::models::dollars(-self.saved_usd))
            } else {
                bp_llm::models::dollars(self.saved_usd)
            };
            lines.push(format!(
                "  savings: net ~{net} from cache · ~{} extra on misses (list price)",
                bp_llm::models::dollars(self.missed_usd)
            ));
        }
        if let Some(s) = &self.last_snap {
            let think = s.thinking.map(|l| l.as_str()).unwrap_or("default");
            lines.push(format!(
                "  prefix:  fp {:016x} · model {} · thinking {think} · system {} B ({} lines) · {} tools · {} messages",
                s.fingerprint,
                s.model,
                s.system_bytes,
                s.system_lines.len(),
                s.tool_names.len(),
                s.msg_hashes.len()
            ));
        }
        match &self.last_diff {
            Some(d) => lines.push(format!("  last delta: {d}")),
            None if self.prev_snap.is_some() => {
                lines.push("  last delta: byte-identical prefix (optimal cache reuse)".into())
            }
            None => {}
        }
        if let Some(m) = &self.last_miss_detail {
            lines.push(format!("  last miss:  {m}"));
        }
        lines.join("\n")
    }
}

/// What the session's requests cost, at list prices.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Spend {
    pub usd: f64,
    pub priced: u32,
    /// Requests of models with no list price.
    pub unpriced: u32,
}

impl Spend {
    pub fn add(&mut self, price: Option<&bp_llm::models::Price>, u: &bp_types::Usage) {
        match price {
            Some(p) => {
                self.usd += p.cost(u);
                self.priced += 1;
            }
            None => self.unpriced += 1,
        }
    }

    pub fn report(&self) -> String {
        if self.priced == 0 {
            return if self.unpriced == 0 {
                "cost: no requests yet".into()
            } else {
                "cost: unknown — no list price for this model (add a [[price]] to ~/.config/bp/models.toml)".into()
            };
        }
        let rest = if self.unpriced > 0 {
            format!(
                "; {} request(s) of models without a list price not counted",
                self.unpriced
            )
        } else {
            String::new()
        };
        format!("cost: ~{} at list prices, {} request(s){rest} (side questions, summaries and subagents not included; a relay may bill otherwise)", bp_llm::models::dollars(self.usd), self.priced)
    }
}

#[derive(Debug, Default, Clone)]
pub struct Speed {
    sent: Option<Instant>,
    first: Option<Instant>,
    /// Time to first token, in seconds, one per request.
    pub ttft: Vec<f64>,
    /// Output tokens per second, one per request long enough to measure.
    pub tps: Vec<f64>,
}

impl Speed {
    /// Notes the first token of a request; passes the delta on.
    fn first_token(&mut self, d: Delta) -> Delta {
        if let (Some(sent), None) = (self.sent, self.first) {
            let now = Instant::now();
            self.first = Some(now);
            self.ttft.push(now.duration_since(sent).as_secs_f64());
        }
        d
    }

    fn end(&mut self, output_tokens: Option<u64>) {
        if let (Some(first), Some(n)) = (self.first, output_tokens) {
            let secs = first.elapsed().as_secs_f64();
            // Too short a stream says nothing about speed.
            if secs >= 0.3 && n >= 10 {
                self.tps.push(n as f64 / secs);
            }
        }
        self.sent = None;
        self.first = None;
    }

    pub fn avg(v: &[f64]) -> Option<f64> {
        (!v.is_empty()).then(|| v.iter().sum::<f64>() / v.len() as f64)
    }

    /// "⏱ 1.4s · 52 t/s": averages for the status line.
    pub fn short(&self) -> Option<String> {
        let ttft = Self::avg(&self.ttft)?;
        let tps = Self::avg(&self.tps)
            .map(|t| format!(" · {t:.0} t/s"))
            .unwrap_or_default();
        Some(format!("⏱ {ttft:.1}s{tps}"))
    }

    /// The details `/status` shows.
    pub fn report(&self) -> String {
        let line = |name: &str, v: &[f64], unit: &str, digits: usize| -> String {
            match Self::avg(v) {
                None => format!("{name}: no samples yet"),
                Some(a) => {
                    let min = v.iter().cloned().fold(f64::INFINITY, f64::min);
                    let max = v.iter().cloned().fold(0.0, f64::max);
                    format!("{name}: last {:.*}{unit} · avg {a:.*}{unit} · best {:.*}{unit} · worst {:.*}{unit} · {} requests", digits, v[v.len() - 1], digits, digits, if unit == "s" { min } else { max }, digits, if unit == "s" { max } else { min }, v.len())
                }
            }
        };
        format!(
            "{}\n  {}",
            line("first token", &self.ttft, "s", 1),
            line("output speed", &self.tps, " t/s", 0)
        )
    }
}

/// "48s", "1m 19s", "1h 2m".
pub fn duration(secs: u64) -> String {
    match secs {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m {}s", s / 60, s % 60),
        s => format!("{}h {}m", s / 3600, s % 3600 / 60),
    }
}

/// "759", "1.2k", "34k".
pub fn short_count(n: u64) -> String {
    match n {
        n if n < 1000 => n.to_string(),
        n if n < 10_000 => format!("{:.1}k", n as f64 / 1000.0),
        n => format!("{}k", n / 1000),
    }
}

/// The task list in a todowrite result: `(content, status)` pairs.
pub fn parse_todos(output: &str) -> Option<Vec<(String, String)>> {
    let v: Value = serde_json::from_str(output.trim()).ok()?;
    Some(
        v.as_array()?
            .iter()
            .filter_map(|t| {
                Some((
                    t.get("content")?.as_str()?.to_string(),
                    t.get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("pending")
                        .to_string(),
                ))
            })
            .collect(),
    )
}

/// One line describing a tool call.
pub fn summarize(name: &str, args: &Value) -> String {
    let s = |k: &str| {
        args.get(k)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    let first_line = |t: String| t.lines().next().unwrap_or("").to_string();
    match name {
        "read" | "write" | "edit" => s("filePath"),
        "bash" => first_line(s("command")),
        "grep" => {
            let p = s("path");
            if p.is_empty() {
                s("pattern")
            } else {
                format!("{} in {p}", s("pattern"))
            }
        }
        "glob" => s("pattern"),
        "find_file" => s("query"),
        "check" | "test" => s("target"),
        "task" => format!("{}: {}", s("subagent_type"), s("description")),
        "task_result" | "bash_output" | "kill_shell" => s("id"),
        "apply_patch" => {
            let input = s("input");
            let files: Vec<&str> = input
                .lines()
                .filter_map(|l| {
                    ["*** Update File: ", "*** Add File: ", "*** Delete File: "]
                        .iter()
                        .find_map(|p| l.strip_prefix(p))
                })
                .map(str::trim)
                .collect();
            files.join(", ")
        }
        // The questions, not their JSON.
        "question" => {
            let qs: Vec<String> = args
                .get("questions")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|q| q.get("question").and_then(Value::as_str))
                .map(str::to_string)
                .collect();
            match qs.as_slice() {
                [] => String::new(),
                [one] => first_line(one.clone()),
                [first, rest @ ..] => {
                    format!("{} (+{} more)", first_line(first.clone()), rest.len())
                }
            }
        }
        "todowrite" => {
            let list = args
                .get("todos")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let st = |t: &Value| {
                t.get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string()
            };
            let done = list.iter().filter(|t| st(t) == "completed").count();
            match list
                .iter()
                .find(|t| st(t) == "in_progress")
                .and_then(|t| t.get("content"))
                .and_then(Value::as_str)
            {
                Some(c) => format!("{done}/{} · now: {c}", list.len()),
                None => format!("{done}/{} done", list.len()),
            }
        }
        _ => {
            let t = args.to_string();
            if t.len() > 80 {
                format!(
                    "{}…",
                    &t[..t.char_indices().nth(80).map(|(i, _)| i).unwrap_or(t.len())]
                )
            } else {
                t
            }
        }
    }
}

impl App {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        handle: Handle,
        jobs: mpsc::UnboundedSender<Job>,
        model: String,
        thinking: String,
        context_limit: u64,
        session_id: String,
        cwd: String,
        modes: std::sync::Arc<bp_tools::mode::Modes>,
    ) -> Self {
        App {
            handle,
            jobs,
            items: Vec::new(),
            input: Input::default(),
            next_id: 0,
            scroll: 0,
            backlog: Default::default(),
            menu_sel: 0,
            goal: Default::default(),
            summary: Default::default(),
            titles: Default::default(),
            side: Default::default(),
            completions: Default::default(),
            completions_seen: 0,
            summary_seen: 0,
            image_ocr: cfg!(target_os = "macos"),
            ocr_texts: Default::default(),
            summary_area: None,
            summary_view: None,
            mcp: None,
            mcp_sel: None,
            settings_sel: None,
            side_chat: None,
            transcript_area: Default::default(),
            screen_rows: Vec::new(),
            selection: None,
            selecting: false,
            toast: None,
            loops: Vec::new(),
            loop_next_id: 0,
            loop_started: None,
            active_loop_id: None,
            active_loop_items_len: 0,
            quiet_loop_results: Default::default(),
            quiet_loop_cancels: Default::default(),
            last_job_poll: None,
            children: None,
            budget: None,
            reverse: None,
            pending: Default::default(),
            prefs: Default::default(),
            fleet: None,
            skills: Default::default(),
            todos: Vec::new(),
            speed: Speed::default(),
            cache: CacheWatch::default(),
            spend: Spend::default(),
            prices: bp_core::config::registry().unwrap_or_else(|_| bp_llm::Registry::builtin()),
            picker: None,
            switch: None,
            menu_dismissed: None,
            state: SessionState::Idle,
            state_msg: None,
            steers: Vec::new(),
            rejected: Vec::new(),
            queued: Vec::new(),
            model,
            thinking,
            plan: false,
            modes,
            context_tokens: 0,
            context_limit,
            session_id,
            cwd,
            quit: false,
            last_ctrl_c: None,
            resend: None,
            started: Instant::now(),
            turn_started: None,
            turn_tokens: 0,
            stream_chars: 0,
            dirty: true,
            ask: None,
            questions: None,
            title: None,
            images: Vec::new(),
        }
    }

    pub fn running(&self) -> bool {
        self.handle.is_running()
    }

    pub fn push(&mut self, item: Item) {
        self.next_id += 1;
        self.items.push(Entry {
            id: self.next_id,
            item,
            version: 0,
        });
        self.dirty = true;
    }

    fn drop_open(&mut self, pos: usize) {
        self.items.remove(pos);
    }

    /// Whether streamed text is still waiting to be shown.
    pub fn animating(&self) -> bool {
        !self.backlog.is_empty()
    }

    /// Moves part of the backlog into the open answer: a twelfth of it per
    /// 16 ms frame, at least one character, so a burst plays out over
    /// ~200 ms and bridges the pauses between a gateway's bursts.
    pub fn animate(&mut self) {
        let total: usize = self.backlog.iter().map(|(_, t)| t.chars().count()).sum();
        let mut budget = (total / 12).max(1);
        while budget > 0 {
            let Some((thinking, text)) = self.backlog.front_mut() else {
                break;
            };
            let thinking = *thinking;
            let n = text.chars().count();
            let chunk: String = if n <= budget {
                let t = std::mem::take(text);
                self.backlog.pop_front();
                t
            } else {
                let cut = text
                    .char_indices()
                    .nth(budget)
                    .map(|(i, _)| i)
                    .unwrap_or(text.len());
                text.drain(..cut).collect()
            };
            budget = budget.saturating_sub(n);
            self.reveal(thinking, &chunk);
        }
        self.dirty = true;
    }

    /// Shows all streamed text at once (before anything that follows it).
    fn flush_backlog(&mut self) {
        while let Some((thinking, text)) = self.backlog.pop_front() {
            self.reveal(thinking, &text);
        }
    }

    fn reveal(&mut self, is_thinking: bool, t: &str) {
        if let Some(e) = self.last_assistant_open() {
            if let Item::Assistant { text, thinking, .. } = &mut e.item {
                if is_thinking {
                    thinking.push_str(t);
                } else {
                    text.push_str(t);
                }
                e.version += 1;
            }
        }
    }

    pub fn notice(&mut self, s: impl Into<String>) {
        self.push(Item::Notice(s.into()));
    }

    /// `/export [file]`: this session as Markdown (`bp export --md`), to
    /// `file` (relative to the session's directory) or `bp-<id>.md` there.
    fn export(&mut self, arg: &str) {
        let r = export_to(&self.session_id, std::path::Path::new(&self.cwd), arg);
        match r {
            Ok(p) => self.notice(format!("Exported to {}", p.display())),
            Err(e) => self.notice(format!("Export: {e:#}")),
        }
    }

    fn last_assistant_open(&mut self) -> Option<&mut Entry> {
        self.items
            .iter_mut()
            .rev()
            .find(|e| matches!(e.item, Item::Assistant { done: false, .. }))
    }

    pub fn on_event(&mut self, ev: AgentEvent) {
        self.dirty = true;
        if !matches!(
            ev,
            AgentEvent::MessageUpdate { .. }
                | AgentEvent::PendingUpdate { .. }
                | AgentEvent::State { .. }
        ) {
            self.flush_backlog();
        }
        match ev {
            AgentEvent::UserMessage { text, images, .. } => self.push(Item::User { text, images }),
            AgentEvent::MessageStart { .. } => {
                // A request goes out (a retry starts the clock again).
                self.speed.sent = Some(Instant::now());
                self.speed.first = None;
                // A retried or preempted request starts over.
                if let Some(pos) = self
                    .items
                    .iter()
                    .rposition(|e| matches!(e.item, Item::Assistant { done: false, .. }))
                {
                    self.drop_open(pos);
                }
                self.push(Item::Assistant {
                    text: String::new(),
                    thinking: String::new(),
                    done: false,
                });
            }
            AgentEvent::TurnStart { .. } => {
                self.turn_started = Some(Instant::now());
                self.turn_tokens = 0;
                self.stream_chars = 0;
            }
            AgentEvent::MessageUpdate { delta } => match self.speed.first_token(delta) {
                Delta::Text { text } => {
                    self.stream_chars += text.chars().count();
                    self.backlog.push_back((false, text));
                }
                Delta::Thinking { text } => {
                    self.stream_chars += text.chars().count();
                    self.backlog.push_back((true, text));
                }
                Delta::ToolCall { .. } => {}
            },
            AgentEvent::MessageEnd { message } => {
                self.speed
                    .end(message.meta.usage.as_ref().map(|u| u.output));
                self.stream_chars = 0;
                if let Some(u) = &message.meta.usage {
                    self.turn_tokens += u.output;
                }
                if let Some(u) = message.meta.usage {
                    if u.context_tokens() > 0 {
                        self.context_tokens = u.context_tokens();
                    }
                }
                let final_text = message.text();
                let final_thinking: String = message
                    .parts
                    .iter()
                    .filter_map(|p| match p {
                        bp_types::Part::Thinking { text, .. } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n\n");
                if let Some(pos) = self
                    .items
                    .iter()
                    .rposition(|e| matches!(e.item, Item::Assistant { done: false, .. }))
                {
                    let streamed = matches!(&self.items[pos].item, Item::Assistant { thinking, .. } if !thinking.trim().is_empty());
                    if final_text.trim().is_empty() && final_thinking.trim().is_empty() && !streamed
                    {
                        self.drop_open(pos);
                    } else if let Item::Assistant {
                        text,
                        thinking,
                        done,
                    } = &mut self.items[pos].item
                    {
                        *text = final_text;
                        if !final_thinking.trim().is_empty() {
                            *thinking = final_thinking;
                        }
                        *done = true;
                        self.items[pos].version += 1;
                    }
                }
                if let Some(u) = message.meta.usage {
                    let model = format!(
                        "{}/{}",
                        message.meta.provider.as_deref().unwrap_or(""),
                        message.meta.model.as_deref().unwrap_or("")
                    );
                    let sent = self.handle.sent.lock().unwrap().clone();
                    let prefix = sent.as_ref().map(|s| s.fingerprint);
                    if let Some(s) = &sent {
                        self.cache.note_snapshot(s);
                    }
                    let price = message
                        .meta
                        .model
                        .as_deref()
                        .and_then(|m| self.prices.resolve(m).0.price);
                    self.spend.add(price.as_ref(), &u);
                    if let Some(n) = self.cache.note(&u, &model, prefix, price.as_ref()) {
                        self.notice(n);
                    }
                }
            }
            AgentEvent::ToolExecutionStart { id, name, args } => {
                // Paths inside the project read better relative to it.
                let summary = summarize(&name, &args).replace(&format!("{}/", self.cwd), "");
                let command = args
                    .get("command")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let path = args
                    .get("filePath")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .replace(&format!("{}/", self.cwd), "");
                self.push(Item::Tool {
                    id,
                    name,
                    summary,
                    command,
                    path,
                    status: ToolStatus::Running,
                    output: String::new(),
                    diff: Value::Null,
                });
            }
            AgentEvent::ToolExecutionEnd {
                id,
                name,
                output,
                is_error,
                metadata,
                ..
            } => {
                // The tool echoes the whole list back: the panel's source.
                if name == "todowrite" && !is_error {
                    if let Some(list) = parse_todos(&output) {
                        self.todos = list;
                    }
                }
                if let Some(e) = self
                    .items
                    .iter_mut()
                    .rev()
                    .find(|e| matches!(&e.item, Item::Tool { id: i, .. } if *i == id))
                {
                    if let Item::Tool {
                        status,
                        output: o,
                        summary,
                        diff,
                        ..
                    } = &mut e.item
                    {
                        *status = if is_error {
                            ToolStatus::Error
                        } else {
                            ToolStatus::Ok
                        };
                        *o = output;
                        if let Some(rows) = metadata
                            .get("diff")
                            .and_then(Value::as_array)
                            .filter(|r| !r.is_empty())
                        {
                            *diff = Value::Array(rows.clone());
                        }
                        // apply_patch: one diff per file, paths read from the project.
                        if let Some(files) = metadata.get("files").and_then(Value::as_array) {
                            let cwd = format!("{}/", self.cwd);
                            *diff = Value::Array(
                                files.iter().map(|f| serde_json::json!({"path": f["path"].as_str().unwrap_or("").replace(&cwd, ""), "kind": f["kind"], "diff": f["diff"]})).collect(),
                            );
                        }
                        // What a subagent cost, so it is never a surprise.
                        if let Some(t) = metadata.get("tokens").and_then(Value::as_u64) {
                            summary.push_str(&format!("  ({}k tokens)", t.div_ceil(1000)));
                        }
                        e.version += 1;
                    }
                }
            }
            AgentEvent::PendingUpdate {
                steers,
                rejected,
                queued,
            } => {
                self.steers = steers;
                self.rejected = rejected;
                self.queued = queued;
            }
            AgentEvent::State { state, message } => {
                self.state = state;
                self.state_msg = message.filter(|m| m != "settled");
            }
            AgentEvent::TurnEnd {
                reason,
                usage,
                duration_ms,
                ..
            } => {
                self.loop_turn_ended(reason);
                self.turn_started = None;
                if reason != TurnEndReason::Aborted {
                    let at = chrono::Local::now().format("%-I:%M %p");
                    self.push(Item::Done(format!(
                        "Worked for {} · ↓ {} tokens · done {at}",
                        duration(duration_ms / 1000),
                        short_count(usage.output)
                    )));
                }
                if reason == TurnEndReason::Aborted {
                    if let Some(p) = self.resend.take() {
                        self.notice("Interrupted to submit your message.");
                        let _ = self.jobs.send(Job::Prompt(p));
                    } else {
                        self.notice("Interrupted.");
                    }
                }
                // Drop a half-streamed answer that never produced anything;
                // keep what it did stream.
                if let Some(pos) = self
                    .items
                    .iter()
                    .rposition(|e| matches!(&e.item, Item::Assistant { done: false, .. }))
                {
                    if let Item::Assistant {
                        text,
                        thinking,
                        done,
                    } = &mut self.items[pos].item
                    {
                        if text.trim().is_empty() && thinking.trim().is_empty() {
                            self.drop_open(pos);
                        } else {
                            *done = true;
                            self.items[pos].version += 1;
                        }
                    }
                }
            }
            AgentEvent::CompactionStart { reason } => {
                self.notice(format!("Compacting context ({reason})…"))
            }
            AgentEvent::CompactionEnd {
                tokens_before,
                tokens_after,
                kept_visible_items,
                usage,
                summary,
            } => {
                self.context_tokens = tokens_after;
                self.cache.rebuilt();
                let mut seen = 0usize;
                let mut cut = self.items.len();
                for (i, e) in self.items.iter().enumerate().rev() {
                    if matches!(
                        e.item,
                        Item::User { .. } | Item::Assistant { .. } | Item::Tool { .. }
                    ) {
                        seen += 1;
                        if seen == kept_visible_items {
                            cut = i;
                            break;
                        }
                    }
                }
                if kept_visible_items == 0 || seen < kept_visible_items {
                    cut = self.items.len();
                }
                let tail = self.items.split_off(cut);
                self.items.clear();
                let cost = usage
                    .map(|u| {
                        let total = u.input + u.cache_read + u.cache_write;
                        format!(
                            " · the summary read {} input, {}% from the cache",
                            short_count(total),
                            (u.cache_read * 100).checked_div(total).unwrap_or(0)
                        )
                    })
                    .unwrap_or_default();
                let head = format!(
                    "Context compacted: ~{}k → ~{}k tokens{cost}",
                    tokens_before / 1000,
                    tokens_after / 1000
                );
                match summary {
                    Some(summary) => self.push(Item::Compacted { head, summary }),
                    None => self.notice(head),
                }
                self.items.extend(tail);
                self.scroll = 0;
            }
            AgentEvent::RetryStart {
                attempt,
                delay_ms,
                error,
            } => {
                self.state_msg = Some(format!(
                    "retrying in {}s ({attempt}): {}",
                    delay_ms / 1000,
                    error.chars().take(80).collect::<String>()
                ));
            }
            AgentEvent::Question { id, questions } => {
                self.ask = Some(Ask::from(id.clone(), &questions));
                self.auto_answer(id, questions);
            }
            AgentEvent::QuestionAnswered { id } => {
                if self.ask.as_ref().is_some_and(|a| a.id == id) {
                    self.ask = None;
                }
            }
            AgentEvent::Title { title } => self.title = Some(title),
            AgentEvent::ModelChanged {
                model,
                thinking,
                context,
            } => {
                self.model = model;
                self.thinking = thinking;
                self.context_limit = context;
            }
            AgentEvent::Error { message } => self.push(Item::Error(message)),
            AgentEvent::Notice { message } => self.notice(message),
            _ => {}
        }
    }

    fn submit(&mut self, text: String) {
        if text.trim().is_empty() {
            return;
        }
        // In a side conversation, everything typed is a question for it.
        if self.in_side() {
            let t = text.trim();
            // `side …` here is a question too, the word dropped as /side's is.
            let q = ["/side", "side", "/btw", "btw"]
                .iter()
                .find_map(|p| {
                    t.strip_prefix(p)
                        .filter(|r| r.starts_with(char::is_whitespace))
                })
                .map(str::trim)
                .unwrap_or(t);
            if q.is_empty() {
                return;
            }
            if t.starts_with('/') && !t.starts_with("/side") && !t.starts_with("/btw") {
                return self.notice(format!("Commands do not run in a side conversation: {} goes back to the main one, Ctrl+C closes this.", side_key_label()));
            }
            let q = crate::side::attach_files(std::path::Path::new(&self.cwd), q);
            if let Some(s) = &mut self.side_chat {
                s.ask(q);
            }
            self.scroll = 0;
            return;
        }
        // An input method may put a space before what is typed (one that
        // spaces English from Chinese): ` /status` is still the command.
        let text = if text.trim_start().starts_with('/') {
            text.trim_start().to_string()
        } else {
            text
        };
        self.scroll = 0;
        // Finished agents and a finished task list leave once the user
        // moves on.
        if let Some(f) = &self.fleet {
            f.dismiss_finished();
        }
        if !self.todos.is_empty()
            && self
                .todos
                .iter()
                .all(|(_, s)| s == "completed" || s == "cancelled")
        {
            self.todos.clear();
        }
        // `/features check` and a `/features` with nothing to update are
        // notices; the check runs git, off the input's thread.
        let cwd = std::path::PathBuf::from(&self.cwd);
        if text.trim() == "/features check" {
            let tx = self.handle.clone();
            tokio::task::spawn_blocking(move || {
                tx.emit(AgentEvent::Notice {
                    message: crate::features::check_text(&cwd),
                })
            });
            return;
        }
        if let Some(n) = crate::features::up_to_date(&cwd, &text) {
            return self.notice(n);
        }
        // `/init`: the AGENTS.md request, sent as a message.
        let text = crate::init::expand(&text)
            .or_else(|| crate::review::expand(&text))
            .or_else(|| crate::features::expand(&cwd, &text))
            .unwrap_or(text);
        // `/oracle q`: the agent asks its oracle and reports back.
        let text = oracle_expand(&text).unwrap_or(text);
        if text.starts_with('/') && self.command(&text) {
            return;
        }
        // `model go1 v4.1` without the slash: a line naming a model switches
        // to it; one naming none is a message.
        if let Some(q) = bare_model_query(&text) {
            let rows = self.model_rows().unwrap_or_default();
            if !model_hits(rows.iter().map(|r| r.id.as_str()), q).is_empty() {
                return self.model_by_query(q.to_string());
            }
        }
        // `/skill-name args`: the skill's instructions go with the message.
        let text = bp_tools::skills::invocation(&self.skills, &text).unwrap_or(text);
        // `#id` naming an indexed feature: its entry goes with the message.
        let text = crate::features::attach(std::path::Path::new(&self.cwd), &text);
        // A lone `/word` is a mistyped command, not a message (a path has
        // more slashes).
        let t = text.trim();
        if t.starts_with('/') && !t.contains(char::is_whitespace) && !t[1..].contains('/') {
            self.notice(format!("Unknown command {t}. Type / to see the commands."));
            return;
        }
        // The images whose mark is still in the text, with their numbers.
        let marked: Vec<(usize, (String, String))> = std::mem::take(&mut self.images)
            .into_iter()
            .enumerate()
            .filter(|(i, _)| text.contains(&format!("[Image #{}]", i + 1)))
            .map(|(i, img)| (i + 1, img))
            .collect();
        let text = self.with_ocr(
            text,
            &marked
                .iter()
                .map(|(n, (p, _))| (*n, p.clone()))
                .collect::<Vec<_>>(),
        );
        let images: Vec<(String, String)> = marked.into_iter().map(|(_, img)| img).collect();
        let mut p = PendingInput::new(text);
        p.images = images;
        match self.handle.try_steer(p) {
            Ok(true) => {}
            Ok(false) => {
                self.notice(
                    "The turn cannot take messages right now; it will be sent when the turn ends.",
                );
            }
            Err(p) => {
                let _ = self.jobs.send(Job::Prompt(p));
            }
        }
    }

    /// Slash commands. Returns false for unknown ones (sent as text).
    fn command(&mut self, line: &str) -> bool {
        let mut parts = line[1..].splitn(2, char::is_whitespace);
        let cmd = parts.next().unwrap_or("");
        let arg = parts.next().unwrap_or("").trim().to_string();
        let busy_ok = matches!(
            cmd,
            "help"
                | "quit"
                | "exit"
                | "plan"
                | "build"
                | "status"
                | "clear"
                | "goal"
                | "budget"
                | "cache"
                | "reverse"
                | "audit"
                | "auto"
                | "summary"
                | "side"
                | "btw"
                | "ask"
                | "ps"
                | "kill"
                | "memory"
                | "mcp"
                | "agents"
                | "agent"
                | "tui"
                | "loop"
                | "export"
        );
        if (self.running() || self.goal_driving())
            && !busy_ok
            && !cmd.is_empty()
            && KNOWN.contains(&cmd)
        {
            self.notice(format!("'/{cmd}' is disabled while a task is in progress."));
            return true;
        }
        match cmd {
            "help" => self.notice(HELP),
            "quit" | "exit" => self.quit = true,
            "plan" => self.set_plan(true),
            "build" => self.set_plan(false),
            "undo" => {
                let _ = self.jobs.send(Job::Undo);
            }
            "redo" => {
                let _ = self.jobs.send(Job::Redo);
            }
            "compact" => {
                let _ = self.jobs.send(Job::Compact);
            }
            "export" => self.export(&arg),
            "model" if !arg.is_empty() => self.model_by_query(arg),
            "model" => self.open_models(),
            "thinking" if !arg.is_empty() => {
                let _ = self.jobs.send(Job::SetThinking(arg));
            }
            "clear" => {
                self.items.clear();
                self.scroll = 0;
                self.dirty = true;
            }
            "goal" => self.goal_command(&arg),
            "budget" => self.budget_command(&arg),
            "cache" => self.notice(self.cache.xray()),
            "reverse" => self.reverse_command(&arg),
            "audit" => self.audit_command(&arg),
            "auto" => self.auto_command(&arg),
            "side" | "btw" => self.side_command(&arg),
            "ps" => self.ps(),
            // `/rename <title>` names the session for good; `/rename` alone
            // has the model title it from what it is about now.
            "rename" if !arg.is_empty() => {
                let t: String = arg.chars().take(80).collect();
                self.titles.lock().unwrap().by_user = true;
                self.handle.set_title(&t, "user");
                self.notice(format!("Session renamed: {t}"));
            }
            "rename" => {
                self.titles.lock().unwrap().by_user = false;
                let h = self.handle.clone();
                self.notice("Retitling the session…");
                tokio::spawn(async move {
                    match crate::title::ask(&h, &tokio_util::sync::CancellationToken::new()).await {
                        Some(t) => {
                            h.set_title(&t, "auto");
                            h.emit(AgentEvent::Notice {
                                message: format!("Session renamed: {t}"),
                            });
                        }
                        None => h.emit(AgentEvent::Notice {
                            message: "No title: nothing said yet, or the model did not answer."
                                .into(),
                        }),
                    }
                });
            }
            "memory" => {
                let cwd = std::path::PathBuf::from(&self.cwd);
                let index = bp_core::memory::index(&cwd);
                let body = if index.trim().is_empty() {
                    "nothing remembered yet for this project".to_string()
                } else {
                    index.trim_end().to_string()
                };
                self.notice(format!(
                    "Memory: {}\n{body}\n(the agent keeps it; `memory = false` turns it off)",
                    bp_core::memory::dir_for(&cwd).display()
                ));
            }
            "kill" => self.kill_terminal(&arg),
            "ask" => self.ask_peer(&arg),
            "summary" => {
                let mut s = self.summary.lock().unwrap();
                let on = match arg.as_str() {
                    "on" => true,
                    "off" => false,
                    _ => !s.on,
                };
                s.set(on);
                drop(s);
                self.notice(if on {
                    "≡ Summary on: what the agent is doing shows above the input, refreshed after each turn and every 20s while it works. It reuses the session's cached context; /status shows what it costs. /summary again turns it off."
                } else {
                    "≡ Summary off."
                });
            }
            "mcp" => match &self.mcp {
                Some(m) if !m.is_empty() => {
                    self.pending.clear();
                    self.mcp_sel = Some(0);
                }
                _ => self.notice(
                    "No MCP servers configured. Add `[mcp.<name>]` in ~/.config/bp/config.toml (`bp config`).",
                ),
            },
            "sessions" => self.open_picker(),
            "loop" => self.loop_command(&arg),
            "tui" => {
                self.pending.clear();
                self.settings_sel = Some(0);
            }
            "agents" => self.open_agents(),
            "agent" => self.agent_command(&arg),
            "new" => {
                self.switch = Some(None);
                self.quit = true;
            }
            "resume" => self.open_all_sessions(&arg),
            "status" => {
                let s = format!(
                    "model {}  thinking {}  mode {}  context ~{}k / {}k  session {}",
                    self.model,
                    self.thinking,
                    if self.plan { "plan" } else { "build" },
                    self.context_tokens / 1000,
                    self.context_limit / 1000,
                    self.session_id
                );
                let mut s = format!(
                    "{s}\n{}\n  {}\n  {}",
                    self.speed.report(),
                    self.cache.report(),
                    self.spend.report()
                );
                if let Some(r) = self.summary.lock().unwrap().report() {
                    s = format!("{s}\n{r}");
                }
                self.notice(s);
            }
            _ => return false,
        }
        true
    }

    fn set_plan(&mut self, on: bool) {
        self.plan = on;
        self.modes.set(if on {
            bp_tools::mode::Mode::Plan
        } else {
            bp_tools::mode::Mode::Build
        });
        self.notice(if on {
            "Plan mode: read-only; the plan goes to .bp/plans/."
        } else {
            "Build mode."
        });
    }

    /// Esc / Ctrl-C while running.
    fn interrupt(&mut self, send_steers: bool) {
        // A goal check counts as running: Esc stops it (the goal stays).
        if let Some(g) = self.goal.lock().unwrap().as_ref().filter(|g| g.checking) {
            g.cancel.cancel();
        }
        let steers = self.handle.inbox.take_steers();
        if send_steers && !steers.is_empty() {
            for s in &steers {
                self.handle.mark_pending(&s.client_id, "merged");
            }
            self.resend = Some(merge(steers));
            self.handle.abort();
            self.handle.emit_pending();
            return;
        }
        // Everything pending, plus the draft, back into the input.
        let mut all = steers;
        all.extend(self.handle.inbox.take_all());
        for p in &all {
            self.handle.mark_pending(&p.client_id, "restored");
        }
        self.restore_pending(all);
        self.handle.abort();
        self.handle.emit_pending();
    }

    /// Keys while a question is open.
    fn on_ask_key(&mut self, k: KeyEvent) {
        if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
            if let Some(ask) = self.ask.take() {
                if let Some(b) = &self.questions {
                    b.dismiss(&ask.id);
                }
            }
            self.handle.abort();
            return;
        }
        let Some(ask) = self.ask.as_mut() else { return };
        let n = ask.current().map(|q| q.options.len()).unwrap_or(0);
        // The options, then (at `n`) the line for one's own answer; j/k
        // move on the options, and are letters on that line.
        if let Some(d) = list_step(&k, ask.cursor < n && ask.custom.is_empty(), true) {
            ask.cursor = (ask.cursor as isize + d).clamp(0, n as isize) as usize;
            return;
        }
        match k.code {
            KeyCode::Char(' ')
                if ask.custom.is_empty()
                    && ask.cursor < n
                    && ask.current().is_some_and(|q| q.multiple) =>
            {
                if let Some(c) = ask.chosen.get_mut(ask.cursor) {
                    *c = !*c;
                }
            }
            KeyCode::Char(c) if c.is_ascii_digit() && ask.custom.is_empty() => {
                let i = c.to_digit(10).unwrap_or(0) as usize;
                if i >= 1 && i <= n {
                    ask.cursor = i - 1;
                }
            }
            KeyCode::Char(c) => {
                ask.custom.push(c);
                ask.cursor = n;
            }
            KeyCode::Backspace => {
                ask.custom.pop();
            }
            KeyCode::Enter => {
                if ask.commit() {
                    let done = self.ask.take().unwrap();
                    if let Some(b) = &self.questions {
                        b.answer(&done.id, done.answers);
                    }
                }
            }
            KeyCode::Esc => {
                let id = ask.id.clone();
                self.ask = None;
                if let Some(b) = &self.questions {
                    b.dismiss(&id);
                }
            }
            _ => {}
        }
    }

    pub fn on_key(&mut self, k: KeyEvent) {
        self.dirty = true;
        debug_key(&k);
        // A key ends the mark a selection left on screen.
        self.selection = None;
        if self.ask.is_some() {
            self.on_ask_key(k);
            return;
        }
        if self.picker.is_some() {
            self.on_picker_key(k);
            return;
        }
        if self.mcp_sel.is_some() {
            self.on_mcp_key(k);
            return;
        }
        if self.settings_sel.is_some() {
            self.on_settings_key(k);
            return;
        }
        if self.summary_view.is_some() && self.on_summary_key(k) {
            return;
        }
        if self.on_side_key(k) {
            return;
        }
        if self.on_bare_key(k) || self.on_menu_key(k) {
            return;
        }
        self.key(k);
        self.refresh_completions();
        // Esc closes the menu for the text it was closed on, no longer.
        if self
            .menu_dismissed
            .as_ref()
            .is_some_and(|d| *d != self.input.text())
        {
            self.menu_dismissed = None;
        }
    }

    fn key(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let alt = k.modifiers.contains(KeyModifiers::ALT);
        let shift = k.modifiers.contains(KeyModifiers::SHIFT);
        match k.code {
            KeyCode::Enter if shift || alt => self.input.insert('\n'),
            KeyCode::Char('j') if ctrl => self.input.insert('\n'),
            KeyCode::Enter => {
                let t = self.input.take();
                self.submit(t);
            }
            KeyCode::Tab => {
                let t = self.input.take();
                if t.trim().is_empty() {
                    return;
                }
                if self.running() {
                    self.handle.queue(PendingInput::new(t));
                } else {
                    self.submit(t);
                }
            }
            KeyCode::BackTab => {
                let p = !self.plan;
                self.set_plan(p);
            }
            KeyCode::Esc => {
                if self.running() {
                    self.interrupt(true);
                }
            }
            KeyCode::Char('c') if ctrl => {
                if self.running() {
                    self.interrupt(false);
                } else if !self.input.is_empty() {
                    self.input.clear();
                } else if self.last_ctrl_c.is_some_and(|t| t.elapsed().as_secs() < 2) {
                    self.quit = true;
                } else {
                    self.last_ctrl_c = Some(Instant::now());
                    self.notice("Press Ctrl-C again to quit.");
                }
            }
            KeyCode::Char('d') if ctrl && self.input.is_empty() && !self.running() => {
                self.quit = true
            }
            KeyCode::Left if shift => self.pull_back(),
            KeyCode::Up if alt => self.pull_back(),
            KeyCode::Char('a') if ctrl => self.input.home(),
            KeyCode::Char('e') if ctrl => self.input.end(),
            KeyCode::Char('w') if ctrl => self.input.delete_word(),
            KeyCode::Char('u') if ctrl => self.input.kill_line(),
            KeyCode::Char('l') if ctrl => {}
            KeyCode::Char('v') if ctrl => match clipboard_image() {
                Some(img) => self.attach(img),
                None => self.notice("No image on the clipboard."),
            },
            KeyCode::Backspace if self.input.is_empty() && !self.images.is_empty() => {
                self.images.pop();
            }
            KeyCode::Left if alt || ctrl => self.input.word_left(),
            KeyCode::Right if alt || ctrl => self.input.word_right(),
            KeyCode::Char('b') if alt => self.input.word_left(),
            KeyCode::Char('f') if alt => self.input.word_right(),
            KeyCode::Char(c)
                if !k
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::SUPER | KeyModifiers::ALT) =>
            {
                self.input.insert(c)
            }
            KeyCode::Backspace if alt || ctrl => self.input.delete_word(),
            KeyCode::Backspace => self.input.backspace(),
            KeyCode::Delete => self.input.delete(),
            KeyCode::Left => self.input.left(),
            KeyCode::Right => self.input.right(),
            KeyCode::Home => self.input.home(),
            // Back to the latest message from however far up the transcript
            // is scrolled; plain End stays the input's.
            KeyCode::End if ctrl => self.scroll = 0,
            KeyCode::End => self.input.end(),
            KeyCode::PageUp => self.scroll += 10,
            KeyCode::PageDown => self.scroll = self.scroll.saturating_sub(10),
            KeyCode::Up => self.input.up(),
            KeyCode::Down => self.input.down(),
            _ => {}
        }
    }

    /// Commands matching what is typed after a leading `/`, while the
    /// name is still being typed.
    pub fn menu(&self) -> Vec<MenuItem> {
        let text = self.input.text();
        if self.menu_dismissed.as_deref() == Some(text.as_str()) {
            return Vec::new();
        }
        // Leading spaces aside: an input method may add one (see `submit`).
        let text = text.trim_start();
        if let Some(items) = self.completion_menu(text) {
            return items;
        }
        // A side conversation takes questions, not commands.
        if self.in_side() {
            return Vec::new();
        }
        let Some(typed) = command_form(text) else {
            return Vec::new();
        };
        // After the name: the values its argument takes, if it has a set.
        if let Some((cmd, rest)) = typed.split_once(' ') {
            if rest.contains(char::is_whitespace) {
                return Vec::new();
            }
            return arg_choices(cmd)
                .iter()
                .filter(|(v, _)| v.starts_with(rest))
                .map(|(v, about)| MenuItem {
                    name: format!("{cmd} {v}"),
                    arg: None,
                    about: about.to_string(),
                    kind: MenuKind::Command,
                })
                .collect();
        }
        let mut items: Vec<MenuItem> = COMMANDS
            .iter()
            .filter(|c| c.name.starts_with(typed))
            .map(|c| MenuItem {
                name: c.name.to_string(),
                arg: c.arg,
                about: c.about.to_string(),
                kind: MenuKind::Command,
            })
            .collect();
        // Then skills: by any part of the name, there may be a hundred. Not
        // without the slash: a word of a message would match too many.
        if !text.starts_with('/') {
            return items;
        }
        let lower = typed.to_lowercase();
        items.extend(
            self.skills
                .iter()
                .filter(|s| {
                    s.name.to_lowercase().contains(&lower)
                        && !COMMANDS.iter().any(|c| c.name == s.name)
                })
                .map(|s| MenuItem {
                    name: s.name.clone(),
                    arg: Some("[args]"),
                    about: format!("skill · {}", s.description.replace('\n', " ")),
                    kind: MenuKind::Command,
                }),
        );
        items
    }

    /// Keys for the open menu; false when the menu is closed or the key is
    /// not one it uses.
    fn on_menu_key(&mut self, k: KeyEvent) -> bool {
        let menu = self.menu();
        if menu.is_empty() {
            return false;
        }
        let sel = self.menu_sel.min(menu.len() - 1);
        // Ctrl+n / Ctrl+p as in a vim completion menu (j/k are the input's,
        // Ctrl+j its newline).
        if let Some(d) = list_step(&k, false, false) {
            self.menu_sel = (sel as isize + d).rem_euclid(menu.len() as isize) as usize;
            return true;
        }
        if !k.modifiers.difference(KeyModifiers::SHIFT).is_empty() {
            return false;
        }
        // Typed without the slash, Enter and Esc are `on_bare_key`'s.
        if !self.input.text().trim_start().starts_with('/')
            && matches!(k.code, KeyCode::Enter | KeyCode::Esc)
        {
            return false;
        }
        match k.code {
            KeyCode::Esc => {
                self.menu_dismissed = Some(self.input.text());
                // Esc still interrupts a running turn.
                if self.running() {
                    self.interrupt(true);
                }
            }
            KeyCode::Tab | KeyCode::Enter if menu[sel].kind != MenuKind::Command => {
                self.complete(&menu[sel])
            }
            KeyCode::Tab => self.complete(&menu[sel]),
            // A required argument (`<…>`) is asked for; an optional one
            // (`[…]`) is not, once the whole name is typed.
            KeyCode::Enter
                if menu[sel].arg.is_some_and(|a| a.starts_with('<'))
                    || self.input.text() != format!("/{}", menu[sel].name)
                        && menu[sel].arg.is_some() =>
            {
                self.complete(&menu[sel])
            }
            KeyCode::Enter => {
                self.input.clear();
                self.submit(format!("/{}", menu[sel].name));
            }
            _ => return false,
        }
        true
    }

    /// A command typed without its slash (`bare_command`): Enter runs it,
    /// Esc makes the line a message; any other line is not this key's.
    fn on_bare_key(&mut self, k: KeyEvent) -> bool {
        if !k.modifiers.difference(KeyModifiers::SHIFT).is_empty() {
            return false;
        }
        let Some(cmd) = self.bare_command() else {
            return false;
        };
        match k.code {
            KeyCode::Enter => {
                self.input.clear();
                self.submit(cmd);
                true
            }
            KeyCode::Esc => {
                self.menu_dismissed = Some(self.input.text());
                true
            }
            _ => false,
        }
    }

    /// The input, typed without its slash, when the line is a command: a
    /// command's name alone (`status`), or a name that takes an argument
    /// with one (`auto fix the tests`, `side what is this`, `thinking high`).
    /// What Enter runs; the input's title says so, and Esc keeps the line a
    /// message.
    pub fn bare_command(&self) -> Option<String> {
        let text = self.input.text();
        if text.trim_start().starts_with('/')
            || self.menu_dismissed.as_deref() == Some(text.as_str())
        {
            return None;
        }
        let t = text.trim();
        let (name, rest) = t.split_once(' ').unwrap_or((t, ""));
        let c = find_command(name)?;
        let whole = if rest.is_empty() {
            !c.arg.is_some_and(|a| a.starts_with('<'))
        } else {
            c.arg.is_some()
        };
        whole.then(|| format!("/{t}"))
    }

    /// Whether a goal is being pursued (a turn, or the check between turns).
    pub fn goal_active(&self) -> bool {
        self.goal.lock().unwrap().is_some()
    }

    /// A goal or auto is driving the work (set, and not paused).
    pub fn goal_driving(&self) -> bool {
        self.goal
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|g| !g.paused)
    }

    fn goal_command(&mut self, arg: &str) {
        match arg {
            "" => {
                let text = match self.goal.lock().unwrap().as_ref() {
                    None => "No goal set. /goal <condition> sets one; bp then works until a separate check finds it met.".to_string(),
                    Some(g) => format!(
                        "◎ Goal: {}\n  {} turns · {} · ↓ {} tokens{}",
                        g.condition,
                        g.turns,
                        duration(g.started.elapsed().as_secs()),
                        short_count(g.tokens),
                        g.last_reason.as_deref().map(|r| format!("\n  last check: {r}")).unwrap_or_default()
                    ),
                };
                self.notice(text);
            }
            "clear" | "stop" | "off" | "reset" | "none" | "cancel" => {
                let old = self.goal.lock().unwrap().take();
                if let Some(g) = &old {
                    g.cancel.cancel();
                    g.announce(
                        &self.handle,
                        "stop",
                        None,
                        Some("cleared by the user".into()),
                    );
                }
                let had = old.is_some();
                self.notice(if had {
                    "◎ Goal cleared."
                } else {
                    "No goal set."
                });
            }
            condition => match crate::goal::Goal::parse(condition) {
                Ok(g) => {
                    let desc = g.describe();
                    let prompt = g.initial_prompt();
                    g.announce(&self.handle, "start", None, None);
                    *self.goal.lock().unwrap() = Some(g);
                    self.notice(format!("◎ Goal set: {desc}"));
                    let p = PendingInput::new(prompt);
                    if let Some(g) = self.goal.lock().unwrap().as_ref() {
                        g.record_run(&self.handle, &p);
                    }
                    match self.handle.try_steer(p) {
                        Ok(true) => {}
                        Ok(false) => {
                            self.notice("The goal will start when the current turn ends.");
                        }
                        Err(p) => {
                            let _ = self.jobs.send(Job::Prompt(p));
                        }
                    }
                }
                Err(e) => self.notice(format!("Invalid /goal: {e}")),
            },
        }
    }

    fn budget_command(&mut self, arg: &str) {
        let Some(b) = &self.budget else {
            self.notice("Budget tracking is unavailable.");
            return;
        };
        let a = arg.trim();
        if a.is_empty() {
            let s = b.snapshot();
            let cap = match s.limit_usd {
                Some(v) => format!("${v:.2}"),
                None => "off".into(),
            };
            let unpriced = if s.unpriced_requests > 0 {
                format!(" ({} unpriced)", s.unpriced_requests)
            } else {
                String::new()
            };
            self.notice(format!(
                "Budget: spent ${:.4} across {} request(s){unpriced} · cap: {cap} (`/budget <usd>` or `/budget off`)",
                s.spent_usd, s.requests
            ));
            return;
        }
        if a.eq_ignore_ascii_case("off") || a.eq_ignore_ascii_case("clear") || a == "0" {
            b.set_limit(None);
            self.notice("Budget cap cleared.");
            return;
        }
        let cleaned = a.trim_start_matches('$');
        match cleaned.parse::<f64>().ok().filter(|v| v.is_finite() && *v > 0.0) {
            Some(usd) => {
                b.set_limit(Some(usd));
                let s = b.snapshot();
                self.notice(format!(
                    "Budget cap set to ${usd:.2} (spent ${:.4} so far).",
                    s.spent_usd
                ));
            }
            None => self.notice("Usage: /budget <usd> (e.g. /budget 2.5) or /budget off"),
        }
    }

    /// `/auto [goal]`: a supervisor drives the work after every turn.
    /// `/auto` alone shows it (or, when off, starts it from the conversation
    /// as it stands); `/auto stop` ends it.
    fn auto_command(&mut self, arg: &str) {
        // `add <note>` while auto runs: kept for every decision from the next.
        if let Some(note) = arg
            .strip_prefix("add")
            .filter(|r| r.is_empty() || r.starts_with(char::is_whitespace))
            .map(str::trim)
        {
            let mut goal = self.goal.lock().unwrap();
            match goal.as_mut().filter(|g| g.mode == crate::goal::Mode::Auto) {
                Some(g) if !note.is_empty() => {
                    g.notes.push(note.to_string());
                    g.record_notes(&self.handle);
                    let n = g.notes.len();
                    drop(goal);
                    return self.notice(format!("⟳ Noted for auto ({n}): {note}\n  The supervisor keeps it from its next decision on, and checks it is done before stopping."));
                }
                Some(g) => {
                    let text = if g.notes.is_empty() {
                        "⟳ No notes yet: auto add <note> adds one.".to_string()
                    } else {
                        format!(
                            "⟳ Auto notes:\n{}",
                            g.notes
                                .iter()
                                .map(|n| format!("  - {n}"))
                                .collect::<Vec<_>>()
                                .join("\n")
                        )
                    };
                    drop(goal);
                    return self.notice(text);
                }
                None if note.is_empty() => {
                    drop(goal);
                    return self.notice(
                        "Auto is not running: auto add <note> adds a note to a running auto.",
                    );
                }
                // Not running: `auto add a login page` is a goal like any other.
                None => {}
            }
        }
        let active = self.goal.lock().unwrap().clone();
        match arg {
            "stop" | "off" | "clear" | "cancel" => {
                let old = self.goal.lock().unwrap().take();
                if let Some(g) = &old {
                    g.cancel.cancel();
                    g.announce(
                        &self.handle,
                        "stop",
                        None,
                        Some("stopped by the user".into()),
                    );
                }
                self.notice(match old {
                    Some(g) => format!("{} {} stopped.", g.glyph(), g.label()),
                    None => "Auto is not running.".into(),
                });
            }
            "" if active.is_some() => {
                let g = active.unwrap();
                let goal = if g.condition.is_empty() {
                    "(keep the current work going)".into()
                } else {
                    g.condition.clone()
                };
                let c = &g.checks;
                let total = c.input + c.cache_read + c.cache_write;
                let checks = (c.cache_read * 100)
                    .checked_div(total)
                    .map(|pct| {
                        format!(
                            "\n  supervisor input {} cached ({pct}%) + {} new",
                            short_count(c.cache_read),
                            short_count(c.input + c.cache_write)
                        )
                    })
                    .unwrap_or_default();
                self.notice(
                    format!(
                        "{} {}: {goal}\n  {} of {} turns · {} · ↓ {} tokens{checks}{}",
                        g.glyph(),
                        g.label(),
                        g.turns,
                        g.max_turns(),
                        duration(g.started.elapsed().as_secs()),
                        short_count(g.tokens),
                        g.last_reason
                            .as_deref()
                            .map(|r| format!("\n  last: {r}"))
                            .unwrap_or_default()
                    ) + &g
                        .notes
                        .iter()
                        .map(|n| format!("\n  note: {n}"))
                        .collect::<String>(),
                );
            }
            "" => {
                if !self
                    .items
                    .iter()
                    .any(|e| matches!(e.item, Item::Assistant { .. }))
                {
                    return self
                        .notice("Nothing to carry on yet. /auto <goal> starts towards a goal.");
                }
                let g = crate::goal::Goal::auto("");
                g.announce(&self.handle, "start", None, None);
                *self.goal.lock().unwrap() = Some(g);
                self.notice("⟳ Auto on: a supervisor keeps the current work going after every turn. /auto stop ends it.");
                if !self.running() {
                    let _ = self.jobs.send(Job::Pursue);
                }
            }
            goal => {
                let g = crate::goal::Goal::auto(goal);
                g.announce(&self.handle, "start", None, None);
                *self.goal.lock().unwrap() = Some(g);
                self.notice(format!("⟳ Auto on: {goal}\n  A supervisor writes the next step after every turn, up to {} turns. /auto stop ends it.", crate::goal::auto_max_turns()));
                let p = PendingInput::new(goal.to_string());
                if let Some(g) = self.goal.lock().unwrap().as_ref() {
                    g.record_run(&self.handle, &p);
                }
                if self.running() {
                    if !self.handle.steer(p) {
                        self.notice("Auto will start when the current turn ends.");
                    }
                } else {
                    let _ = self.jobs.send(Job::Prompt(p));
                }
            }
        }
    }

    /// `/ps`: the background terminals, running ones first.
    fn ps(&mut self) {
        let t = bp_tools::terminals::global();
        let mut list = t.list();
        if list.is_empty() {
            return self.notice("No background terminals. The agent starts them with bash `run_in_background` (dev servers, watchers).");
        }
        list.sort_by_key(|v| (!v.running, v.id.len(), v.id.clone()));
        let mut s = format!(
            "Background terminals: {} running of {}",
            t.running(),
            list.len()
        );
        for v in &list {
            let cmd: String = v
                .command
                .lines()
                .next()
                .unwrap_or("")
                .chars()
                .take(60)
                .collect();
            s.push_str(&format!(
                "\n  {:<5} {:<20} {cmd}",
                v.id,
                bp_tools::terminals::state(v)
            ));
            if !v.last_line.is_empty() {
                s.push_str(&format!(
                    "\n        └ {}",
                    v.last_line.chars().take(90).collect::<String>()
                ));
            }
        }
        s.push_str(
            "\n  /kill <id> stops one, /kill all stops every one; they stop when bp exits too.",
        );
        self.notice(s);
    }

    /// `/kill <id>|all`: stop background terminals.
    fn kill_terminal(&mut self, arg: &str) {
        let t = bp_tools::terminals::global();
        match arg {
            "" => self.notice("/kill <id> stops a background terminal, /kill all stops all of them. /ps lists them."),
            "all" => {
                let n = t.kill_all();
                self.notice(if n == 0 { "No background terminal is running.".to_string() } else { format!("Stopping {n} background terminal(s).") });
            }
            id => {
                if t.kill(id) {
                    self.notice(format!("Stopping {id}."));
                } else {
                    self.notice(format!("{id} is not a running background terminal. /ps lists them."));
                }
            }
        }
    }

    /// `/side [question]` (or `/btw`): the side conversation, opened (or
    /// shown again), with the question asked in it.
    fn side_command(&mut self, question: &str) {
        if self.side_chat.is_none() {
            let Some(children) = self.children.clone() else {
                return self.notice("No side conversations here.");
            };
            match children.side_agent() {
                Ok(agent) => {
                    self.side_chat =
                        Some(super::side_chat::SideChat::start(agent, &mut self.next_id))
                }
                Err(e) => return self.notice(e),
            }
        }
        self.scroll = 0;
        let cwd = self.cwd.clone();
        let s = self.side_chat.as_mut().unwrap();
        s.viewing = true;
        if !question.trim().is_empty() {
            s.ask(crate::side::attach_files(
                std::path::Path::new(&cwd),
                question.trim(),
            ));
        }
    }

    fn audit_command(&mut self, arg: &str) {
        let mode = arg.trim().to_ascii_lowercase();
        let with_ai = matches!(mode.as_str(), "ai" | "--ai");
        if !mode.is_empty() && !with_ai {
            return self.notice(format!("Usage: /audit [ai] (got `{mode}`)"));
        }
        if with_ai && (self.running() || self.goal_driving()) {
            return self.notice("`/audit ai` cannot start while another turn is running; run `/audit` for the offline report or wait until idle.");
        }
        if with_ai {
            // Force read-only Plan Mode so the AI triage cannot mutate host files.
            self.set_plan(true);
            self.notice("⛨ Running offline host security & AI supply-chain audit (read-only Plan Mode ON for AI triage)…");
        } else {
            self.notice("⛨ Running offline host security & AI supply-chain audit (0 tokens, read-only)…");
        }
        let h = self.handle.clone();
        let jobs = self.jobs.clone();
        tokio::spawn(async move {
            let res = tokio::task::spawn_blocking(crate::audit::run_audit)
                .await
                .map_err(|e| format!("audit task failed: {e}"))
                .and_then(|r| r.map_err(|e| e.to_string()));
            match res {
                Ok(report) => {
                    if with_ai {
                        h.emit(AgentEvent::Notice {
                            message: format!(
                                "⛨ Offline audit finished ({} HIGH, {} MED, {} LOW). Sending redacted report for read-only AI triage…",
                                report.summary.high, report.summary.medium, report.summary.low
                            ),
                        });
                        let _ = jobs.send(Job::Prompt(PendingInput::new(report.render_ai_prompt())));
                    } else {
                        h.emit(AgentEvent::Notice {
                            message: format!(
                                "{}\n\nTip: run `/audit ai` for read-only AI triage, or `/reverse on` to inspect any suspicious binary.",
                                report.render_text()
                            ),
                        });
                    }
                }
                Err(e) => h.emit(AgentEvent::Notice {
                    message: format!("⛨ Audit failed: {e}"),
                }),
            }
        });
    }

    fn reverse_command(&mut self, arg: &str) {
        let Some(rev) = self.reverse.clone() else {
            return self.notice("Reverse Mode controller is unavailable in this session.");
        };
        let trimmed = arg.trim();
        match trimmed {
            "" | "status" => self.notice(rev.status_text()),
            "on" => {
                rev.set_active(true);
                self.notice(format!("◈ Reverse Mode enabled.\n{}", rev.status_text()));
            }
            "off" => {
                rev.set_active(false);
                self.notice("◈ Reverse Mode disabled (state remains saved in .bp/reverse/state.json).");
            }
            "pack" => self.notice(rev.pack_status()),
            "doctor" => {
                let h = self.handle.clone();
                self.notice("◈ Running Reverse Mode doctor…");
                tokio::spawn(async move {
                    let msg = tokio::task::spawn_blocking(|| {
                        crate::reverse_setup::doctor(crate::reverse_setup::DEFAULT_BROWSER_URL)
                    })
                    .await
                    .map_err(|e| format!("doctor task failed: {e}"))
                    .and_then(|r| r.map_err(|e| e.to_string()));
                    match msg {
                        Ok(report) => h.emit(AgentEvent::Notice { message: report }),
                        Err(e) => h.emit(AgentEvent::Notice { message: format!("◈ Reverse doctor failed: {e}") }),
                    }
                });
            }
            s if s == "setup web" || s.starts_with("setup web ") => {
                let mut opts = crate::reverse_setup::WebSetupOptions::default();
                let rest = s.strip_prefix("setup web").unwrap_or("").trim();
                let mut parts = rest.split_whitespace();
                while let Some(tok) = parts.next() {
                    match tok {
                        "--managed-chrome" => opts.managed_chrome = true,
                        "--reinstall" => opts.reinstall = true,
                        "--enable" => opts.enable = true,
                        "--clean" => opts.clean = true,
                        "--browser-url" => {
                            if let Some(u) = parts.next() {
                                opts.browser_url = u.to_string();
                            }
                        }
                        _ => {}
                    }
                }
                let h = self.handle.clone();
                let mcp = self.mcp.clone();
                let clean = opts.clean;
                self.notice(if clean {
                    "◈ Cleaning bp-managed Web Reverse MCPs…"
                } else {
                    "◈ Setting up Web Reverse MCPs (`chrome-devtools` & `js-reverse`) in background…"
                });
                tokio::spawn(async move {
                    let res = tokio::task::spawn_blocking(move || crate::reverse_setup::setup_web(&opts))
                        .await
                        .map_err(|e| format!("setup task failed: {e}"))
                        .and_then(|r| r.map_err(|e| e.to_string()));
                    match res {
                        Ok(outcome) => {
                            let mut note = outcome.render();
                            if !clean {
                                if let Some(mcp) = mcp {
                                    for (name, cfg) in &outcome.servers {
                                        mcp.register_server(name.clone(), cfg.clone(), true);
                                    }
                                    rev.set_mcp_servers(mcp.inventory());
                                    note.push_str("\n\n◈ Hot-loaded `chrome-devtools` and `js-reverse` into this session (connecting now; tools available on the next turn).");
                                }
                            }
                            h.emit(AgentEvent::Notice { message: note });
                        }
                        Err(e) => h.emit(AgentEvent::Notice {
                            message: format!("◈ Web Reverse MCP setup failed: {e}"),
                        }),
                    }
                });
            }
            other => self.notice(format!(
                "Usage: /reverse [on|off|status|pack|setup web|doctor] (got `{other}`)"
            )),
        }
    }

    /// Restore persisted loops on `--resume`.
    pub fn restore_loops(&mut self, next_id: u32, restored: Vec<super::loops::Loop>) {
        self.loop_next_id = self.loop_next_id.max(next_id);
        self.loops = restored;
        self.dirty = true;
    }

    /// Cancel all in-flight isolated `--quiet` loop checks (called on exit).
    pub fn cancel_quiet_loops(&mut self) {
        for (_, tok) in self.quiet_loop_cancels.drain() {
            tok.cancel();
        }
    }

    fn save_loops(&self) {
        super::loops::save_snapshot(&self.handle, self.loop_next_id, &self.loops);
    }

    /// `/loop [--quiet] [--persist] [--max N] [--after 5m] [interval|"cron"] <prompt>`,
    /// `/loop` (list), `/loop pause|resume|run|stop [id]`.
    fn loop_command(&mut self, arg: &str) {
        use super::loops::{self, Loop, LoopAction, LoopSchedule};
        let action = match loops::parse_action(arg) {
            Ok(a) => a,
            Err(e) => return self.notice(e),
        };
        let now = chrono::Utc::now();
        match action {
            LoopAction::List => {
                let mut lines: Vec<String> = self.loops.iter().map(|l| l.describe(now)).collect();
                let persisted = bp_core::jobs::list_session_jobs(&self.session_id);
                for j in persisted {
                    let next = j
                        .next_run_at
                        .map(|t| {
                            let secs = (t - now).num_seconds().max(0) as u64;
                            if secs == 0 {
                                "due now".into()
                            } else {
                                format!("next in {}", duration(secs))
                            }
                        })
                        .unwrap_or_else(|| "-".into());
                    let runs = match j.max_runs {
                        Some(m) => format!("{}/{m} runs", j.runs),
                        None => format!("{} run(s)", j.runs),
                    };
                    let preview = j.prompt.lines().next().unwrap_or("");
                    lines.push(format!(
                        "⏰ {} [persist] · {} · {runs} · {next} · {preview}",
                        j.id,
                        j.describe()
                    ));
                }
                let text = if lines.is_empty() {
                    "No loops or scheduled jobs.\n  /loop 5m <prompt>                 repeat every 5m\n  /loop --quiet 5m <prompt>         isolated check (silent on NO_CHANGE)\n  /loop \"*/10 * * * *\" <prompt>     cron expression\n  /loop <prompt>                    self-paced (agent picks NEXT: delay)\n  /loop --persist 15m <prompt>      save to ~/.bp/jobs.json\n  /loop pause|resume|run|stop [id]  manage loops".to_string()
                } else {
                    lines.join("\n")
                };
                self.notice(text);
            }
            LoopAction::Stop(which) => {
                if let Some(ref target) = which {
                    // Allow cancelling a persistent job id (e.g. `j1a2b3c4`) directly.
                    if target.starts_with('j') && target.parse::<u32>().is_err() {
                        match bp_core::jobs::cancel_session_job(&self.session_id, target) {
                            Ok(true) => return self.notice(format!("⏰ Scheduled job {target} cancelled.")),
                            Ok(false) => return self.notice(format!("No scheduled job {target} in this session: `/loop` lists them.")),
                            Err(e) => return self.notice(format!("Could not cancel {target}: {e}")),
                        }
                    }
                }
                let before = self.loops.len();
                match which.as_deref() {
                    None => {
                        self.cancel_quiet_loops();
                        self.loops.clear();
                        self.active_loop_id = None;
                        self.loop_started = None;
                    }
                    Some(n) => {
                        let id = n.parse::<u32>().ok();
                        if let Some(id) = id {
                            if let Some(tok) = self.quiet_loop_cancels.remove(&id) {
                                tok.cancel();
                            }
                            if self.active_loop_id == Some(id) {
                                self.active_loop_id = None;
                            }
                        }
                        self.loops.retain(|l| id != Some(l.id));
                    }
                }
                let gone = before - self.loops.len();
                if gone > 0 {
                    self.save_loops();
                }
                self.notice(if gone == 0 {
                    "No such loop: `/loop` lists them.".to_string()
                } else {
                    format!("⟲ {gone} loop(s) stopped.")
                });
            }
            LoopAction::Pause(which) => {
                let mut changed = 0usize;
                for l in &mut self.loops {
                    if which.is_none_or(|id| l.id == id) && !l.paused {
                        l.paused = true;
                        l.pause_reason = Some("user".into());
                        if let Some(tok) = self.quiet_loop_cancels.remove(&l.id) {
                            tok.cancel();
                            l.running = false;
                            l.running_since = None;
                        }
                        changed += 1;
                    }
                }
                if changed > 0 {
                    self.save_loops();
                }
                self.notice(if changed == 0 {
                    "No active loop to pause: `/loop` lists them.".to_string()
                } else {
                    format!("⟲ Paused {changed} loop(s). Use `/loop resume` to continue.")
                });
            }
            LoopAction::Resume(which) => {
                let mut changed = 0usize;
                for l in &mut self.loops {
                    if which.is_none_or(|id| l.id == id) && l.paused {
                        l.paused = false;
                        l.pause_reason = None;
                        l.consecutive_failures = 0;
                        if l.next_at <= now {
                            l.next_at = now;
                        }
                        changed += 1;
                    }
                }
                if changed > 0 {
                    self.save_loops();
                    self.notice(format!("⟲ Resumed {changed} loop(s)."));
                    self.loop_tick();
                } else {
                    self.notice("No paused loop to resume: `/loop` lists them.");
                }
            }
            LoopAction::RunNow(id) => {
                let Some(l) = self.loops.iter_mut().find(|l| l.id == id) else {
                    return self.notice(format!("No loop #{id}: `/loop` lists them."));
                };
                if l.running {
                    return self.notice(format!("⟲ Loop #{id} is already running."));
                }
                l.paused = false;
                l.pause_reason = None;
                l.consecutive_failures = 0;
                l.next_at = now;
                self.save_loops();
                self.notice(format!("⟲ Triggering loop #{id} now."));
                self.loop_tick();
            }
            LoopAction::Create(spec) => {
                let prompt = spec.prompt.as_str();
                // A command repeats as the message it sends; one that sends none
                // (`/compact`) cannot loop.
                let message = if prompt.starts_with('/') {
                    match crate::init::expand(prompt)
                        .or_else(|| crate::review::expand(prompt))
                        .or_else(|| crate::features::expand(std::path::Path::new(&self.cwd), prompt))
                        .or_else(|| oracle_expand(prompt))
                        .or_else(|| bp_tools::skills::invocation(&self.skills, prompt))
                    {
                        Some(m) => m,
                        None => {
                            return self.notice(format!(
                                "{prompt} sends no message, so it cannot loop: messages, /review, /init, /oracle and skills can."
                            ))
                        }
                    }
                } else {
                    prompt.to_string()
                };

                if spec.persist {
                    let sched = match &spec.schedule {
                        LoopSchedule::Every { secs } => bp_core::jobs::Schedule::Every { secs: *secs as i64 },
                        LoopSchedule::Cron { expr } => bp_core::jobs::Schedule::Cron { expr: expr.clone() },
                        LoopSchedule::SelfPaced => unreachable!(),
                    };
                    let first = match spec.after {
                        Some(d) => now + chrono::Duration::seconds(d.as_secs() as i64),
                        None => spec.schedule.next_after(now),
                    };
                    let job = bp_core::jobs::Job {
                        id: bp_core::jobs::new_job_id(),
                        name: prompt.chars().take(40).collect(),
                        schedule: sched,
                        cwd: std::path::PathBuf::from(&self.cwd),
                        prompt: message,
                        model: None,
                        target: format!("session:{}", self.session_id),
                        created_by: "user".into(),
                        enabled: true,
                        expires_at: None,
                        max_runs: spec.max_runs,
                        runs: 0,
                        timeout_secs: 1800,
                        next_run_at: Some(first),
                        created_at: now,
                        worktree: false,
                        max_cost: None,
                    };
                    let id = job.id.clone();
                    let desc = job.describe();
                    if let Err(e) = bp_core::jobs::update(move |js| {
                        js.push(job);
                        Ok(())
                    }) {
                        return self.notice(format!("Could not save persistent job: {e}"));
                    }
                    let daemon_note = match crate::sched::ensure() {
                        Ok(_) => "scheduler daemon is active (continues even after closing this session)".to_string(),
                        Err(_) => "runs in this session while open (start `bp scheduler run` for offline runs)".to_string(),
                    };
                    return self.notice(format!(
                        "⏰ Persistent job {id} ({desc}): {prompt}\n  First run {}; {daemon_note}.\n  `/loop` lists, `/loop stop {id}` removes it.",
                        first.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M")
                    ));
                }

                let mut full_message = message;
                if spec.quiet {
                    full_message = format!("{full_message}\n\n{}", loops::QUIET_NOTE);
                }
                if matches!(spec.schedule, LoopSchedule::SelfPaced) {
                    full_message = format!("{full_message}\n\n{}", loops::PACE_NOTE);
                }
                let next_at = match spec.after {
                    Some(d) => now + chrono::Duration::seconds(d.as_secs() as i64),
                    None => match &spec.schedule {
                        LoopSchedule::Cron { .. } => spec.schedule.next_after(now),
                        _ => now,
                    },
                };
                self.loop_next_id += 1;
                let id = self.loop_next_id;
                let pace = match &spec.schedule {
                    LoopSchedule::Every { secs } => format!("every {}", duration(*secs)),
                    LoopSchedule::Cron { expr } => format!("cron `{expr}`"),
                    LoopSchedule::SelfPaced => "at a pace the agent picks (NEXT: line)".into(),
                };
                let mut tags = Vec::new();
                if spec.quiet {
                    tags.push("quiet/isolated".to_string());
                }
                if let Some(m) = spec.max_runs {
                    tags.push(format!("max {m} runs"));
                }
                if let Some(a) = spec.after {
                    tags.push(format!("starts in {}", duration(a.as_secs())));
                }
                let tag_str = if tags.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", tags.join(", "))
                };
                self.loops.push(Loop {
                    id,
                    label: prompt.to_string(),
                    message: full_message,
                    schedule: spec.schedule,
                    quiet: spec.quiet,
                    paused: false,
                    pause_reason: None,
                    next_at,
                    started_at: now,
                    runs: 0,
                    max_runs: spec.max_runs,
                    consecutive_failures: 0,
                    running: false,
                    running_since: None,
                });
                self.save_loops();
                self.notice(format!(
                    "⟲ Loop #{id} {pace}{tag_str}: {prompt}\n  `/loop` lists · `/loop pause|resume|run|stop {id}` manages it."
                ));
                self.loop_tick();
            }
        }
    }

    /// Runs due loops:
    /// - Isolated `--quiet` loops run in a clean background agent without
    ///   blocking or polluting the main conversation.
    /// - Main-session loops run only between turns (never queued on top of one),
    ///   skipping missed occurrences while busy.
    pub fn loop_tick(&mut self) {
        use super::loops;
        let now = chrono::Utc::now();
        let mono = Instant::now();
        let before = self.loops.len();
        self.loops.retain(|l| !l.expired(now));
        if self.loops.len() != before {
            self.save_loops();
        }
        // Watchdog: if a main-session loop dispatch somehow never started a turn
        // within START_GRACE, clear its stuck running state so it doesn't freeze.
        if self.loop_started.is_some_and(|t| mono.duration_since(t) >= loops::START_GRACE)
            && !self.running()
        {
            if let Some(aid) = self.active_loop_id.take() {
                if let Some(l) = self.loops.iter_mut().find(|l| l.id == aid) {
                    l.running = false;
                    l.running_since = None;
                    l.next_at = l.schedule.next_after(now);
                }
            }
            self.loop_started = None;
        }

        // 1. Dispatch due isolated `--quiet` loops independently of main-turn state.
        if let Some(children) = self.children.clone() {
            let due_quiet: Vec<usize> = (0..self.loops.len())
                .filter(|&i| {
                    let l = &self.loops[i];
                    l.quiet && !l.paused && !l.running && l.next_at <= now
                })
                .collect();
            for i in due_quiet {
                let l = &mut self.loops[i];
                l.runs += 1;
                l.running = true;
                l.running_since = Some(mono);
                if !matches!(l.schedule, loops::LoopSchedule::SelfPaced) {
                    l.next_at = l.schedule.next_after(now);
                }
                let id = l.id;
                let msg = l.message.clone();
                let cancel = tokio_util::sync::CancellationToken::new();
                self.quiet_loop_cancels.insert(id, cancel.clone());
                let results = self.quiet_loop_results.clone();
                let ch = children.clone();
                tokio::spawn(async move {
                    let mut agent = ch.isolated_loop_agent();
                    let h = agent.handle();
                    let c_watch = cancel.clone();
                    let aborter = tokio::spawn(async move {
                        c_watch.cancelled().await;
                        h.abort();
                    });
                    let out = agent.run_turn(PendingInput::new(msg)).await;
                    aborter.abort();
                    let res = match out.reason {
                        TurnEndReason::Aborted => Err("__cancelled__".into()),
                        TurnEndReason::Error => Err("isolated check failed on an error".into()),
                        _ => {
                            let text = agent
                                .messages
                                .iter()
                                .rev()
                                .find(|m| m.role == bp_types::Role::Assistant && !m.text().trim().is_empty())
                                .map(|m| m.text())
                                .unwrap_or_default();
                            Ok(text)
                        }
                    };
                    results.lock().unwrap().push((id, res));
                });
                self.save_loops();
            }
        }

        // 2. Dispatch at most one due main-session loop when idle.
        let busy = self.running()
            || self.goal_driving()
            || self.active_loop_id.is_some()
            || self
                .loop_started
                .is_some_and(|t| mono.duration_since(t) < loops::START_GRACE);
        if busy {
            return;
        }
        let due = (0..self.loops.len())
            .filter(|&i| {
                let l = &self.loops[i];
                !l.quiet && !l.paused && !l.running && l.next_at <= now
            })
            .min_by_key(|&i| self.loops[i].next_at);
        if let Some(i) = due {
            let l = &mut self.loops[i];
            l.runs += 1;
            l.running = true;
            l.running_since = Some(mono);
            if !matches!(l.schedule, loops::LoopSchedule::SelfPaced) {
                l.next_at = l.schedule.next_after(now);
            }
            let (id, runs, p) = (l.id, l.runs, PendingInput::new(l.message.clone()));
            self.loop_started = Some(mono);
            self.active_loop_id = Some(id);
            self.active_loop_items_len = self.items.len();
            self.notice(format!("⟲ Loop #{id}, run {runs}"));
            let _ = self.jobs.send(Job::Prompt(p));
            self.save_loops();
        }
    }

    /// Consume completed isolated `--quiet` loop runs.
    pub fn drain_quiet_loops(&mut self) {
        let done: Vec<(u32, Result<String, String>)> =
            std::mem::take(&mut *self.quiet_loop_results.lock().unwrap());
        for (id, res) in done {
            self.finish_quiet_loop(id, res);
        }
    }

    /// Settle one completed isolated `--quiet` loop run (extracted for unit testing).
    pub fn finish_quiet_loop(&mut self, id: u32, res: Result<String, String>) {
        use super::loops;
        self.quiet_loop_cancels.remove(&id);
        let Some(i) = self.loops.iter().position(|l| l.id == id) else {
            return;
        };
        let now = chrono::Utc::now();
        self.loops[i].running = false;
        self.loops[i].running_since = None;
        match res {
            Err(e) if e == "__cancelled__" => {
                self.save_loops();
            }
            Err(e) => {
                let l = &mut self.loops[i];
                l.consecutive_failures += 1;
                if l.consecutive_failures >= loops::MAX_CONSECUTIVE_FAILURES {
                    l.paused = true;
                    l.pause_reason = Some(format!("{} consecutive errors", l.consecutive_failures));
                    let lid = l.id;
                    self.notice(format!(
                        "⟲ Loop #{lid} auto-paused after {} errors ({e}). Use `/loop resume {lid}` to retry.",
                        loops::MAX_CONSECUTIVE_FAILURES
                    ));
                } else {
                    if matches!(l.schedule, loops::LoopSchedule::SelfPaced) {
                        l.next_at = now + chrono::Duration::seconds(loops::PACE_DEFAULT.as_secs() as i64);
                    }
                    let lid = l.id;
                    self.notice(format!("⟲ Loop #{lid} quiet check error: {e}"));
                }
                self.save_loops();
            }
            Ok(reply) => {
                self.loops[i].consecutive_failures = 0;
                let label = self.loops[i].label.clone();
                if loops::is_quiet_ok(&reply) {
                    self.toast = Some((format!("⟲ Loop #{id}: no change"), Instant::now()));
                } else {
                    let body = loops::strip_next_line(&reply);
                    self.notice(format!("⟲ Loop #{id} alert ({label}):\n{body}"));
                }
                self.settle_loop_post_run(i, Some(&reply), now);
            }
        }
    }

    /// After a main-session turn ends: settle whichever loop owns this turn.
    fn loop_turn_ended(&mut self, reason: TurnEndReason) {
        use super::loops;
        self.loop_started = None;
        let Some(id) = self.active_loop_id.take() else {
            return;
        };
        let start_len = self.active_loop_items_len;
        let Some(i) = self.loops.iter().position(|l| l.id == id) else {
            return;
        };
        let now = chrono::Utc::now();
        self.loops[i].running = false;
        self.loops[i].running_since = None;

        match reason {
            TurnEndReason::Aborted => {
                let l = &mut self.loops[i];
                l.paused = true;
                l.pause_reason = Some("interrupted".into());
                self.notice(format!(
                    "⟲ Loop #{id} paused (interrupted). Use `/loop resume {id}` to continue or `/loop stop {id}` to drop it."
                ));
                self.save_loops();
            }
            TurnEndReason::Error | TurnEndReason::DoomLoop => {
                let l = &mut self.loops[i];
                l.consecutive_failures += 1;
                if l.consecutive_failures >= loops::MAX_CONSECUTIVE_FAILURES {
                    l.paused = true;
                    l.pause_reason = Some(format!("{} consecutive errors", l.consecutive_failures));
                    self.notice(format!(
                        "⟲ Loop #{id} auto-paused after {} consecutive errors. Use `/loop resume {id}` to retry.",
                        loops::MAX_CONSECUTIVE_FAILURES
                    ));
                } else if matches!(l.schedule, loops::LoopSchedule::SelfPaced) {
                    l.next_at = now + chrono::Duration::seconds(loops::PACE_DEFAULT.as_secs() as i64);
                    self.notice(format!(
                        "⟲ Loop #{id} failed; retrying in {}.",
                        duration(loops::PACE_DEFAULT.as_secs())
                    ));
                }
                self.save_loops();
            }
            TurnEndReason::Stop | TurnEndReason::MaxSteps => {
                self.loops[i].consecutive_failures = 0;
                // Only inspect assistant text added during *this* run (never stale history).
                let slice = self.items.get(start_len..).unwrap_or(&[]);
                let reply = slice.iter().rev().find_map(|e| match &e.item {
                    Item::Assistant { text, .. } if !text.trim().is_empty() => Some(text.clone()),
                    _ => None,
                });
                self.settle_loop_post_run(i, reply.as_deref(), now);
            }
        }
    }

    fn settle_loop_post_run(&mut self, i: usize, reply: Option<&str>, now: chrono::DateTime<chrono::Utc>) {
        use super::loops::{self, LoopSchedule};
        let id = self.loops[i].id;
        let max_reached = self.loops[i]
            .max_runs
            .is_some_and(|m| self.loops[i].runs >= m);
        if max_reached {
            let l = self.loops.remove(i);
            self.notice(format!(
                "⟲ Loop #{} finished ({} run(s) completed).",
                l.id, l.runs
            ));
            self.save_loops();
            return;
        }
        if matches!(self.loops[i].schedule, LoopSchedule::SelfPaced) {
            match reply.and_then(loops::parse_next) {
                Some(None) => {
                    let l = self.loops.remove(i);
                    self.notice(format!(
                        "⟲ Loop #{} ended: the agent said no more runs are needed.",
                        l.id
                    ));
                }
                Some(Some(d)) => {
                    self.loops[i].next_at = now + chrono::Duration::seconds(d.as_secs() as i64);
                }
                None => {
                    self.loops[i].next_at =
                        now + chrono::Duration::seconds(loops::PACE_DEFAULT.as_secs() as i64);
                    self.notice(format!(
                        "⟲ Loop #{id}: no `NEXT:` line found; scheduling next run in {}.",
                        duration(loops::PACE_DEFAULT.as_secs())
                    ));
                }
            }
        }
        self.save_loops();
    }

    /// Deliver due jobs targeting this live session directly from `~/.bp/jobs.json`
    /// when the session is idle — makes `schedule` and `/loop --persist` work on
    /// Linux, containers, and SSH without requiring macOS launchd.
    pub fn poll_session_jobs(&mut self) {
        if self.running() || self.goal_driving() || self.active_loop_id.is_some() {
            return;
        }
        let mono = Instant::now();
        if self
            .last_job_poll
            .is_some_and(|t| mono.duration_since(t) < std::time::Duration::from_secs(2))
        {
            return;
        }
        self.last_job_poll = Some(mono);
        let due = match bp_core::jobs::take_due_for_session(&self.session_id, chrono::Utc::now()) {
            Ok(v) if !v.is_empty() => v,
            _ => return,
        };
        for job in due {
            self.notice(format!("⏰ Scheduled job {} ({})", job.id, job.describe()));
            let _ = self.jobs.send(Job::Scheduled(Box::new(crate::sched::LiveJob::new(job, None))));
        }
    }

    /// Whether the screen shows the side conversation.
    pub fn in_side(&self) -> bool {
        self.side_chat.as_ref().is_some_and(|s| s.viewing)
    }

    /// The transcript on screen: the side conversation's or the main one.
    pub fn shown_items(&self) -> &[Entry] {
        match &self.side_chat {
            Some(s) if s.viewing => &s.items,
            _ => &self.items,
        }
    }

    /// What the side conversation did since the last frame.
    pub fn drain_side_chat(&mut self) {
        if let Some(s) = &mut self.side_chat {
            if s.drain(&mut self.next_id, &self.cwd, &self.prices) {
                self.dirty = true;
            }
        }
    }

    /// Keys of the side conversation: Cmd+; (Ctrl+; off macOS) switches views
    /// (from either), Ctrl+C or Ctrl+D on an empty input closes it, Esc stops
    /// an answer.
    fn on_side_key(&mut self, k: KeyEvent) -> bool {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        // Cmd+; (Ctrl+; off macOS), as Claude Code's side chat has it; Ctrl+/
        // stays an alias, arriving as `/`, `_` or `7` in some terminals. Under
        // rmux Cmd+; arrives as ESC ; — Alt+; — since it has no Super key.
        if k.code == KeyCode::Char(';')
            && k.modifiers
                .intersects(side_toggle_modifier() | KeyModifiers::ALT)
            || ctrl
                && matches!(
                    k.code,
                    KeyCode::Char('/') | KeyCode::Char('_') | KeyCode::Char('7')
                )
        {
            match &mut self.side_chat {
                Some(s) => s.viewing = !s.viewing,
                None => self.notice("No side conversation: side <question> opens one."),
            }
            self.scroll = 0;
            return true;
        }
        if !self.in_side() {
            return false;
        }
        match k.code {
            KeyCode::Char('c') | KeyCode::Char('d') if ctrl && self.input.is_empty() => {
                self.side_chat = None;
                self.scroll = 0;
                self.notice("Side conversation closed.");
                true
            }
            KeyCode::Char('c') if ctrl => {
                self.input.clear();
                true
            }
            KeyCode::Esc if self.side_chat.as_ref().is_some_and(|s| s.busy) => {
                if let Some(s) = &self.side_chat {
                    s.handle.abort();
                }
                true
            }
            // Nothing to stop, nothing typed: back to the main conversation
            // (the side stays; the toggle key or side returns to it). Works
            // whatever a terminal makes of the meta key.
            KeyCode::Esc if self.input.is_empty() => {
                if let Some(s) = &mut self.side_chat {
                    s.viewing = false;
                }
                self.scroll = 0;
                true
            }
            _ => false,
        }
    }

    /// `/ask <project> <question>`: another live session answers on its own
    /// context (`@path` there means its files), its work undisturbed.
    fn ask_peer(&mut self, arg: &str) {
        let (name, question) = arg
            .split_once(char::is_whitespace)
            .map(|(n, q)| (n.to_string(), q.trim().to_string()))
            .unwrap_or((arg.to_string(), String::new()));
        if name.is_empty() || question.is_empty() {
            return self.notice("/ask <project> <question>: another bp session answers on its own context, without stopping its work. Type `/ask ` to pick one; @path picks its files.");
        }
        let closed = {
            let c = self.completions.lock().unwrap();
            let all = crate::side::reachable(
                c.peers.as_ref().map(|(_, p)| p.as_slice()).unwrap_or(&[]),
                &c.closed,
            );
            crate::side::resolve(&all, &name).is_ok_and(|i| !all[i].live)
        };
        let label = if closed {
            format!("ask {name} (closed)")
        } else {
            format!("ask {name}")
        };
        self.push(Item::Side {
            label,
            question: question.clone(),
            answer: None,
            note: String::new(),
        });
        let (id, side, me) = (self.next_id, self.side.clone(), self.session_id.clone());
        let budget = self.budget.clone();
        let from = std::path::Path::new(&self.cwd)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        tokio::spawn(async move {
            let r = async {
                let peers = crate::socket::peers(&me).await;
                let live: Vec<String> = peers.iter().map(|p| p.cwd.clone()).collect();
                let me2 = me.clone();
                let closed =
                    tokio::task::spawn_blocking(move || crate::side::closed_sessions(&live, &me2))
                        .await
                        .unwrap_or_default();
                let i = crate::side::resolve(&crate::side::reachable(&peers, &closed), &name)?;
                if budget.as_ref().is_some_and(|b| b.exceeded()) { return Err("Budget exhausted".to_string()); }
                let Some(peer) = peers.get(i) else {
                    // Not open: its newest session, read from disk.
                    let (a, u, usd) = crate::side::ask_closed(
                        &closed[i - peers.len()],
                        &question,
                        &from,
                        &tokio_util::sync::CancellationToken::new(),
                    )
                    .await?;
                    if let Some(b) = &budget { b.charge_estimate(usd, u); }
                    return Ok((
                        a,
                        crate::side::cost_note(u.input + u.cache_write, u.cache_read, usd),
                    ));
                };
                let cmd = serde_json::json!({"type": "ask", "question": question, "from": from});
                let v =
                    crate::socket::send_path(&peer.path, &cmd, std::time::Duration::from_secs(600))
                        .await
                        .ok_or("no answer: the session closed, or took over 10 minutes")?;
                match v["data"]["answer"].as_str() {
                    Some(a) => {
                        let u = &v["data"]["usage"];
                        if let Some(b) = &budget {
                            b.charge_estimate(u["usd"].as_f64(), serde_json::from_value(u.clone()).unwrap_or_default());
                        }
                        Ok((
                            a.to_string(),
                            crate::side::cost_note(
                                u["input"].as_u64().unwrap_or(0)
                                    + u["cache_write"].as_u64().unwrap_or(0),
                                u["cache_read"].as_u64().unwrap_or(0),
                                u["usd"].as_f64(),
                            ),
                        ))
                    }
                    None => Err(v["error"]
                        .as_str()
                        .unwrap_or("the session could not answer")
                        .to_string()),
                }
            }
            .await;
            side.lock().unwrap().push((id, r));
        });
    }

    /// Answers that arrived for `/ask`.
    pub fn drain_side(&mut self) {
        let done: Vec<_> = std::mem::take(&mut *self.side.lock().unwrap());
        for (id, r) in done {
            if let Some(e) = self.items.iter_mut().find(|e| e.id == id) {
                if let Item::Side { answer, note, .. } = &mut e.item {
                    *answer = Some(r.map(|(a, n)| {
                        *note = n;
                        a
                    }));
                    e.version += 1;
                    self.dirty = true;
                }
            }
        }
    }

    /// The pop-up for `/ask ` (live sessions), `@` (files) and `#` (features),
    /// when the input is at one of them.
    fn completion_menu(&self, text: &str) -> Option<Vec<MenuItem>> {
        let last = if text.ends_with(char::is_whitespace) {
            ""
        } else {
            text.rsplit(char::is_whitespace).next().unwrap_or("")
        };
        // Before taking the lock: `files_source` takes it too.
        let source = if last.starts_with('@') {
            Some(self.files_source(text)?)
        } else {
            None
        };
        let c = self.completions.lock().unwrap();
        if let Some(typed) = last.strip_prefix('#') {
            let features = c
                .features
                .as_ref()
                .map(|(_, f)| f.as_slice())
                .unwrap_or(&[]);
            if features.iter().any(|f| f.id == typed) {
                return None;
            }
            let items: Vec<MenuItem> = crate::features::matching(features, typed)
                .into_iter()
                .map(|f| MenuItem {
                    name: f.id.clone(),
                    arg: None,
                    about: match f.drift_label() {
                        Some(d) => format!("{d} · {}", f.about),
                        None => f.about.clone(),
                    },
                    kind: MenuKind::Feature,
                })
                .collect();
            return (!items.is_empty()).then_some(items);
        }
        if let (Some(typed), Some(source)) = (last.strip_prefix('@'), source) {
            let files = c.files.get(&source)?;
            // A whole path typed: nothing to pick, Enter sends.
            if files.iter().any(|f| f == typed) {
                return None;
            }
            let items = crate::side::match_files(files, typed)
                .into_iter()
                .take(50)
                .map(|f| MenuItem {
                    name: f.clone(),
                    arg: None,
                    about: String::new(),
                    kind: MenuKind::File,
                })
                .collect();
            return Some(items);
        }
        let typed = text.strip_prefix("/ask ")?;
        if typed.contains(char::is_whitespace) {
            return None;
        }
        let lower = typed.to_lowercase();
        let peers = c.peers.as_ref().map(|(_, p)| p.as_slice()).unwrap_or(&[]);
        let all = crate::side::reachable(peers, &c.closed);
        let home = dirs::home_dir()
            .map(|h| h.display().to_string())
            .unwrap_or_default();
        // Live ones first, then closed: a question to those reads their
        // whole context, from the cache only if something used it lately.
        let items = (0..all.len())
            .filter_map(|i| {
                let name = crate::side::handle(&all, i);
                if !name.to_lowercase().contains(&lower) {
                    return None;
                }
                let about = match peers.get(i) {
                    Some(p) => {
                        let what = p.summary.lines().next().unwrap_or("");
                        let state = if p.running {
                            "working".to_string()
                        } else {
                            format!("idle {}", duration(p.idle))
                        };
                        format!(
                            "{state} · ~{} · {} · {what}",
                            short_count(p.context),
                            p.model
                        )
                    }
                    None => {
                        let c = &c.closed[i - peers.len()];
                        format!(
                            "closed · last used {} ago · ~{} · {}",
                            duration(c.idle),
                            short_count(c.context),
                            c.model
                        )
                    }
                };
                // Two of the same name: where each one is, first.
                let about = if name.contains('@') {
                    let cwd = &all[i].cwd;
                    let cwd = if !home.is_empty() && cwd.starts_with(&home) {
                        format!("~{}", &cwd[home.len()..])
                    } else {
                        cwd.clone()
                    };
                    format!("{cwd} · {about}")
                } else {
                    about
                };
                Some(MenuItem {
                    name,
                    arg: None,
                    about,
                    kind: MenuKind::Peer,
                })
            })
            .collect();
        Some(items)
    }

    /// Whose files `@` lists: "" for this project, else the `/ask` target's
    /// session id (`None` until that session is known).
    fn files_source(&self, text: &str) -> Option<String> {
        let Some(rest) = text.strip_prefix("/ask ") else {
            return Some(String::new());
        };
        let name = rest.split_whitespace().next()?;
        let c = self.completions.lock().unwrap();
        let all = crate::side::reachable(&c.peers.as_ref()?.1, &c.closed);
        crate::side::resolve(&all, name)
            .ok()
            .map(|i| all[i].session_id.clone())
    }

    /// Loads what the pop-up is about to need: the live sessions once
    /// `/ask` is typed (again when 3 s old), a file list at `@`.
    fn refresh_completions(&mut self) {
        let text = self.input.text();
        let comp = self.completions.clone();
        if text.starts_with("/ask") {
            let mut c = comp.lock().unwrap();
            let stale = c
                .peers
                .as_ref()
                .is_none_or(|(t, _)| t.elapsed() > std::time::Duration::from_secs(3));
            if stale && !c.peers_loading {
                c.peers_loading = true;
                let (me, comp) = (self.session_id.clone(), comp.clone());
                tokio::spawn(async move {
                    let peers = crate::socket::peers(&me).await;
                    let live: Vec<String> = peers.iter().map(|p| p.cwd.clone()).collect();
                    let closed = tokio::task::spawn_blocking(move || {
                        crate::side::closed_sessions(&live, &me)
                    })
                    .await
                    .unwrap_or_default();
                    let mut c = comp.lock().unwrap();
                    c.closed = closed;
                    c.peers = Some((Instant::now(), peers));
                    c.peers_loading = false;
                    c.gen += 1;
                });
            }
        }
        let last = if text.ends_with(char::is_whitespace) {
            ""
        } else {
            text.rsplit(char::is_whitespace).next().unwrap_or("")
        };
        // `#`: the feature indexes here and in the projects below, looked
        // for again once 3 s old (so a `/features` just run shows up), off
        // the input's thread — the walk below can take a moment.
        if last.starts_with('#') {
            let mut c = comp.lock().unwrap();
            let stale = c
                .features
                .as_ref()
                .is_none_or(|(t, _)| t.elapsed() > std::time::Duration::from_secs(3));
            if stale && !c.features_loading {
                c.features_loading = true;
                let (cwd, comp) = (self.cwd.clone(), comp.clone());
                tokio::spawn(async move {
                    let features = tokio::task::spawn_blocking(move || {
                        crate::features::load_all(std::path::Path::new(&cwd))
                    })
                    .await
                    .unwrap_or_default();
                    let mut c = comp.lock().unwrap();
                    c.features = Some((Instant::now(), features));
                    c.features_loading = false;
                    c.gen += 1;
                });
            }
            return;
        }
        if !last.starts_with('@') {
            return;
        }
        let Some(source) = self.files_source(&text) else {
            return;
        };
        let mut c = comp.lock().unwrap();
        if c.files.contains_key(&source) || c.files_loading.contains(&source) {
            return;
        }
        c.files_loading.insert(source.clone());
        let peer = c.peers.as_ref().and_then(|(_, p)| {
            p.iter()
                .find(|p| p.session_id == source)
                .map(|p| p.path.clone())
        });
        // A closed project's files are read here, from its folder.
        let cwd = c
            .closed
            .iter()
            .find(|x| x.session_id == source)
            .map(|x| x.cwd.clone())
            .unwrap_or_else(|| self.cwd.clone());
        let comp = comp.clone();
        tokio::spawn(async move {
            let files = match peer {
                None => tokio::task::spawn_blocking(move || {
                    crate::side::list_files(std::path::Path::new(&cwd))
                })
                .await
                .unwrap_or_default(),
                Some(path) => crate::socket::send_path(
                    &path,
                    &serde_json::json!({"type": "files"}),
                    std::time::Duration::from_secs(10),
                )
                .await
                .and_then(|v| {
                    v["data"]["files"].as_array().map(|a| {
                        a.iter()
                            .filter_map(|f| f.as_str().map(str::to_string))
                            .collect()
                    })
                })
                .unwrap_or_default(),
            };
            let mut c = comp.lock().unwrap();
            c.files_loading.remove(&source);
            c.files.insert(source, files);
            c.gen += 1;
        });
    }

    /// Auto mode on: the supervisor answers the agent's question instead of
    /// the user (who may still answer first).
    fn auto_answer(&mut self, id: String, questions: Value) {
        let Some(g) = self
            .goal
            .lock()
            .unwrap()
            .clone()
            .filter(|g| g.mode == crate::goal::Mode::Auto)
        else {
            return;
        };
        let Some(bridge) = self.questions.clone() else {
            return;
        };
        let (handle, goal) = (self.handle.clone(), self.goal.clone());
        self.notice(
            "⟳ Auto: the supervisor answers the agent's question (you can still answer first).",
        );
        tokio::spawn(async move {
            let (answers, used) = crate::goal::answer_questions(&handle, &g, &questions).await;
            if let Some(cur) = goal.lock().unwrap().as_mut() {
                cur.checks.add(&used);
            }
            let shown: Vec<String> = answers.iter().map(|a| a.join(", ")).collect();
            if bridge.answer(&id, answers) {
                let _ = handle.events.send(AgentEvent::Notice {
                    message: format!("⟳ auto answered: {}", shown.join(" · ")),
                });
            }
        });
    }

    /// Space in `/tui` or `/mcp`: the row switched in the pending set (back
    /// to where it is now: no change pending).
    fn toggle_pending(&mut self, key: &str, now: bool) {
        let want = !self.pending.get(key).copied().unwrap_or(now);
        if want == now {
            self.pending.remove(key);
        } else {
            self.pending.insert(key.to_string(), want);
        }
    }

    /// `/mcp`: ↑↓ move, Space switch, Enter apply for this session, Esc drop.
    fn on_mcp_key(&mut self, k: KeyEvent) {
        let (Some(mcp), Some(sel)) = (self.mcp.clone(), self.mcp_sel) else {
            return;
        };
        let list = mcp.status();
        let n = list.len().max(1);
        let sel = sel.min(n - 1);
        if let Some(d) = list_step(&k, true, true) {
            self.mcp_sel = Some((sel as isize + d).rem_euclid(n as isize) as usize);
            return;
        }
        match k.code {
            KeyCode::Esc => {
                self.pending.clear();
                self.mcp_sel = None;
            }
            KeyCode::Char('g') => self.mcp_sel = Some(0),
            KeyCode::Char('G') => self.mcp_sel = Some(n - 1),
            KeyCode::Char(' ') => {
                if let Some(s) = list.get(sel) {
                    self.toggle_pending(&s.name, s.active);
                }
            }
            KeyCode::Enter => {
                self.mcp_sel = None;
                let pending = std::mem::take(&mut self.pending);
                for s in list
                    .iter()
                    .filter(|s| pending.get(&s.name).is_some_and(|on| *on != s.active))
                {
                    mcp.set_active(&s.name, !s.active);
                    let what = if s.active { "off" } else { "on" };
                    // Mid-turn the user's word carries: as a message into the
                    // turn, read after the current tool. Idle, the next
                    // request carries a reminder instead (the MCP hook).
                    if self.running() {
                        let about = s
                            .description
                            .as_deref()
                            .map(|d| format!(" ({d})"))
                            .unwrap_or_default();
                        let text = if s.active {
                            format!("{MCP_PREFIX}I turned off MCP server `{}`: its tools are gone; carry on without them.", s.name)
                        } else {
                            format!(
                                "{MCP_PREFIX}I just turned on MCP server `{}`{about}; its tools ({}__*) are in your tool list now. Use them from your next step for what they cover, instead of the way you were doing it (scripts, curl, Playwright, AppleScript and the like).",
                                s.name,
                                bp_tools::mcp::tool_name(&s.name, "x").trim_end_matches("__x")
                            )
                        };
                        self.handle.steer(PendingInput::new(text));
                        self.notice(format!("◇ MCP {} {what}: told the running agent.", s.name));
                    } else {
                        self.notice(format!(
                            "◇ MCP {} {what}: the agent is told at its next step.",
                            s.name
                        ));
                    }
                }
            }
            _ => {}
        }
    }

    /// `/tui`: ↑↓ move, Space switch, Enter save to config.toml, Esc drop.
    fn on_settings_key(&mut self, k: KeyEvent) {
        let Some(sel) = self.settings_sel else { return };
        let n = super::settings::ROWS.len();
        if let Some(d) = list_step(&k, true, true) {
            self.settings_sel = Some((sel as isize + d).rem_euclid(n as isize) as usize);
            return;
        }
        match k.code {
            KeyCode::Esc => {
                self.pending.clear();
                self.settings_sel = None;
            }
            KeyCode::Char('g') => self.settings_sel = Some(0),
            KeyCode::Char('G') => self.settings_sel = Some(n - 1),
            KeyCode::Char(' ') => {
                let key = super::settings::ROWS[sel].0;
                let now = self.setting(key);
                self.toggle_pending(key, now);
            }
            KeyCode::Enter => {
                self.settings_sel = None;
                let pending = std::mem::take(&mut self.pending);
                let mut saved = Vec::new();
                for (key, name, _) in super::settings::ROWS {
                    let Some(&on) = pending.get(*key) else {
                        continue;
                    };
                    if *key == "summary" {
                        self.summary.lock().unwrap().set(on);
                    } else {
                        self.prefs.set(key, on);
                    }
                    let state = if on { "on" } else { "off" };
                    match super::settings::save(key, on) {
                        Ok(()) => saved.push(format!("{name} {state}")),
                        Err(e) => self.notice(format!("{name}: {state} for now, not saved: {e:#}")),
                    }
                }
                self.dirty = true;
                if !saved.is_empty() {
                    self.notice(format!("Saved to config.toml: {}", saved.join(", ")));
                }
            }
            _ => {}
        }
    }

    /// A `/tui` or `/mcp` row as it will be once Enter applies the pending
    /// switches, and whether it differs from now.
    pub fn pending_or(&self, key: &str, now: bool) -> (bool, bool) {
        match self.pending.get(key) {
            Some(&on) => (on, on != now),
            None => (now, false),
        }
    }

    /// Whether a `/tui` row is on.
    pub fn setting(&self, key: &str) -> bool {
        if key == "summary" {
            self.summary.lock().unwrap().on
        } else {
            self.prefs.get(key)
        }
    }

    /// `/agents`: the subagents of this session, newest first.
    fn open_agents(&mut self) {
        let Some(f) = &self.fleet else { return };
        let rows: Vec<PickRow> = f
            .views()
            .into_iter()
            .rev()
            .map(|r| PickRow {
                title: format!("{} · {} · {}{}", r.id, r.kind, r.description, r.worktree.as_ref().map(|w| format!(" · {}", w.branch)).unwrap_or_default()),
                meta: format!(
                    "{:?} · {} · {}k tokens",
                    r.status,
                    duration(r.elapsed.as_secs()),
                    r.tokens.div_ceil(1000)
                )
                .to_lowercase(),
                id: r.id,
            })
            .collect();
        if rows.is_empty() {
            return self.notice("No subagents in this session yet.");
        }
        self.picker = Some(Picker {
            rows,
            sel: 0,
            filter: String::new(),
            kind: PickKind::Agents,
        });
    }

    /// `/agent <id> <message>` steers a running agent; `/agent <id> stop`.
    fn agent_command(&mut self, arg: &str) {
        let Some(f) = self.fleet.clone() else { return };
        let (id, rest) = arg
            .split_once(char::is_whitespace)
            .map(|(a, b)| (a, b.trim()))
            .unwrap_or((arg, ""));
        let r = match rest {
            "" => f.preview(id),
            "diff" => {
                let id = id.to_string();
                let h = self.handle.clone();
                tokio::spawn(async move {
                    let message = match crate::worktree::preview(&f, &id).await {
                        Ok((s, _)) if s.is_empty() => format!("Agent {id}: no changes."),
                        Ok((s, cut)) => format!("Agent {id} diff:\n{s}{}", if cut { "\n(preview truncated)" } else { "" }),
                        Err(e) => format!("Agent {id}: {e}"),
                    };
                    h.emit(AgentEvent::Notice { message });
                });
                return;
            }
            "stop" => f.stop(id).map(|_| format!("Stopping agent {id}.")),
            msg => f.steer(id, msg).map(|_| format!("Sent to agent {id}.")),
        };
        match r {
            Ok(m) | Err(m) => self.notice(m),
        }
    }

    /// `/model <query>`: the one model `model_hits` finds switches; several
    /// open the list filtered by the query; none passes a `provider/model`
    /// through as typed.
    fn model_by_query(&mut self, query: String) {
        let rows = match self.model_rows() {
            Ok(r) => r,
            Err(e) => return self.notice(format!("Model: {e}")),
        };
        match model_hits(rows.iter().map(|r| r.id.as_str()), &query).as_slice() {
            [id] => {
                let _ = self.jobs.send(Job::SetModel(id.to_string()));
            }
            [] if query.contains('/') => {
                let _ = self.jobs.send(Job::SetModel(query));
            }
            [] => self.notice(format!("Model: nothing matches `{query}`")),
            _ => {
                self.picker = Some(Picker {
                    rows,
                    sel: 0,
                    filter: query,
                    kind: PickKind::Models,
                })
            }
        }
    }

    /// `/model`: every provider/model on offer, the current one first.
    fn open_models(&mut self) {
        let rows = match self.model_rows() {
            Ok(r) => r,
            Err(e) => return self.notice(format!("Model: {e}")),
        };
        if rows.is_empty() {
            return self.notice("No models configured.");
        }
        self.picker = Some(Picker {
            rows,
            sel: 0,
            filter: String::new(),
            kind: PickKind::Models,
        });
    }

    fn model_rows(&self) -> anyhow::Result<Vec<PickRow>> {
        let cfg = bp_core::Config::load(std::path::Path::new(&self.cwd))?;
        let rows: Vec<PickRow> = cfg
            .provider
            .iter()
            .flat_map(|(p, pc)| pc.models.iter().map(move |m| (p, pc, m)))
            .map(|(p, pc, m)| {
                let id = format!("{p}/{m}");
                let c = pc.catalog.get(m);
                let mut meta = Vec::new();
                if let Some(n) = c.and_then(|c| c.context) {
                    meta.push(format!("{} ctx", short_count(n)));
                }
                if c.and_then(|c| c.reasoning) == Some(true) {
                    meta.push("reasoning".into());
                }
                if c.and_then(|c| c.vision) == Some(true) {
                    meta.push("vision".into());
                }
                if let Some(s) = &pc.source {
                    meta.push(format!("from {s}"));
                }
                let current = id == self.model;
                PickRow {
                    title: format!("{}{id}", if current { "● " } else { "" }),
                    meta: meta.join(" · "),
                    id,
                }
            })
            .collect();
        // The config's `models` list, when it has one: those, in its order.
        let mut rows = cfg.listed(rows, |r| r.id.as_str());
        rows.sort_by_key(|r| !r.title.starts_with('●'));
        Ok(rows)
    }

    fn open_picker(&mut self) {
        let rows = bp_core::index::sync()
            .and_then(|_| bp_core::index::list(Some(std::path::Path::new(&self.cwd)), false, 100))
            .unwrap_or_default();
        let rows = self.pick_rows(rows);
        if rows.is_empty() {
            self.notice("No other sessions in this project yet.");
        } else {
            self.picker = Some(Picker {
                rows,
                sel: 0,
                filter: String::new(),
                kind: PickKind::Sessions,
            });
        }
    }

    /// `/resume [query]`: the recent sessions of every project, each marked
    /// with its project and narrowed by the query, if any; switching to one
    /// goes to that project. Resuming by id is `bp --resume <id>`.
    fn open_all_sessions(&mut self, query: &str) {
        let rows = bp_core::index::sync()
            .and_then(|_| bp_core::index::list(None, false, 200))
            .unwrap_or_default();
        let rows = self.pick_rows(rows);
        if rows.is_empty() {
            self.notice("No other sessions yet.");
        } else {
            self.picker = Some(Picker {
                rows,
                sel: 0,
                filter: query.to_string(),
                kind: PickKind::Sessions,
            });
        }
    }

    fn pick_rows(&self, rows: Vec<bp_core::index::SessionRow>) -> Vec<PickRow> {
        rows.into_iter()
            .filter(|r| r.id != self.session_id)
            .map(|r| {
                // Another project's session names its project.
                let project = if r.cwd == self.cwd {
                    String::new()
                } else {
                    let p = r.git_root.as_deref().unwrap_or(&r.cwd);
                    let name = std::path::Path::new(p)
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned());
                    format!("{} · ", name.unwrap_or_else(|| p.to_string()))
                };
                PickRow {
                    title: r.title.clone().unwrap_or_else(|| "(untitled)".into()),
                    meta: format!(
                        "{project}{} · {}t · {}",
                        crate::sessions::rel_time(&r.updated_at),
                        r.turns,
                        crate::sessions::short_id(&r.id)
                    ),
                    id: r.id,
                }
            })
            .collect()
    }

    fn on_picker_key(&mut self, k: KeyEvent) {
        let Some(p) = self.picker.as_mut() else {
            return;
        };
        let n = p.visible().len();
        match k.code {
            KeyCode::Esc => self.picker = None,
            _ if n > 0 && list_step(&k, false, true).is_some() => {
                p.sel = (p.sel as isize + list_step(&k, false, true).unwrap())
                    .rem_euclid(n as isize) as usize
            }
            KeyCode::Enter => {
                if let Some(r) = p.visible().get(p.sel.min(n.saturating_sub(1))) {
                    match p.kind {
                        PickKind::Sessions => {
                            self.switch = Some(Some(r.id.clone()));
                            self.quit = true;
                        }
                        PickKind::Models => {
                            let _ = self.jobs.send(Job::SetModel(r.id.clone()));
                        }
                        PickKind::Agents => self.input.set(&format!("/agent {} ", r.id)),
                    }
                }
                self.picker = None;
            }
            KeyCode::Backspace => {
                p.filter.pop();
                p.sel = 0;
            }
            KeyCode::Char(c) if !k.modifiers.contains(KeyModifiers::CONTROL) => {
                p.filter.push(c);
                p.sel = 0;
            }
            _ => {}
        }
    }

    fn complete(&mut self, c: &MenuItem) {
        match c.kind {
            MenuKind::Command => {
                let space = if c.arg.is_some() { " " } else { "" };
                self.input.set(&format!("/{}{space}", c.name));
            }
            MenuKind::Peer => self.input.set(&format!("/ask {} ", c.name)),
            MenuKind::File | MenuKind::Feature => {
                let text = self.input.text();
                let last = text.rsplit(char::is_whitespace).next().unwrap_or("");
                let sigil = if c.kind == MenuKind::Feature {
                    '#'
                } else {
                    '@'
                };
                self.input.set(&format!(
                    "{}{sigil}{} ",
                    &text[..text.len() - last.len()],
                    c.name
                ));
            }
        }
        self.menu_sel = 0;
        self.refresh_completions();
    }

    /// Shift+← / Alt+↑: the newest queued message back into the input.
    fn pull_back(&mut self) {
        let Some(p) = self.handle.inbox.pop_last() else {
            return;
        };
        self.handle.mark_pending(&p.client_id, "restored");
        self.handle.emit_pending();
        self.restore_pending(vec![p]);
    }

    fn restore_pending(&mut self, mut pending: Vec<PendingInput>) {
        let draft = self.input.text();
        if !draft.trim().is_empty() || !self.images.is_empty() {
            let mut p = PendingInput::new(draft);
            p.images = std::mem::take(&mut self.images);
            pending.push(p);
        }
        if pending.is_empty() {
            return;
        }
        let restored = merge(pending);
        self.input.set(&restored.text);
        self.images = restored.images;
    }

    pub fn on_mouse(&mut self, m: MouseEvent) {
        let a = self.transcript_area;
        // The transcript cell under the mouse, kept inside the area.
        let cell = (
            m.row.clamp(a.y, a.bottom().saturating_sub(1)) - a.y,
            m.column.clamp(a.x, a.right().saturating_sub(1)) - a.x,
        );
        match m.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let at = ratatui::layout::Position {
                    x: m.column,
                    y: m.row,
                };
                if self.summary_area.is_some_and(|r| r.contains(at)) {
                    self.summary_view = if self.summary_view.is_some() {
                        None
                    } else {
                        Some(0)
                    };
                } else if a.contains(at) {
                    self.selection = Some((cell, cell));
                    self.selecting = true;
                } else {
                    self.selection = None;
                }
            }
            MouseEventKind::Drag(MouseButton::Left) if self.selecting => {
                if let Some((start, _)) = self.selection {
                    self.selection = Some((start, cell));
                }
            }
            // Letting go copies what was dragged over; a click selects nothing.
            MouseEventKind::Up(MouseButton::Left) if self.selecting => {
                self.selecting = false;
                match self.selection {
                    Some((start, end)) if start != end => {
                        let text = super::select::text_of(&self.screen_rows, start, end);
                        let n = text.chars().count();
                        let said = if n == 0 {
                            "Nothing to copy".to_string()
                        } else if super::select::copy(&text) {
                            format!("Copied {n} characters")
                        } else {
                            "Could not copy".to_string()
                        };
                        self.toast = Some((said, Instant::now()));
                    }
                    _ => self.selection = None,
                }
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                if self.selection.is_some() && !self.selecting =>
            {
                self.selection = None;
                if m.kind == MouseEventKind::ScrollUp {
                    self.scroll += 3
                } else {
                    self.scroll = self.scroll.saturating_sub(3)
                }
            }
            MouseEventKind::ScrollUp if self.summary_view.is_some() => self.scroll_summary(1),
            MouseEventKind::ScrollDown if self.summary_view.is_some() => self.scroll_summary(-1),
            MouseEventKind::ScrollUp => self.scroll += 3,
            MouseEventKind::ScrollDown => self.scroll = self.scroll.saturating_sub(3),
            _ => return,
        }
        self.dirty = true;
    }

    /// Up (`by` > 0, older) or down the summary history, within its ends.
    fn scroll_summary(&mut self, by: isize) {
        let n = self.summary.lock().unwrap().history.len();
        let max = n.saturating_sub(SUMMARY_ROWS);
        if let Some(v) = &mut self.summary_view {
            *v = v.saturating_add_signed(by).min(max);
        }
    }

    /// The summary history's keys; `false` passes the key on (and closes it).
    fn on_summary_key(&mut self, k: KeyEvent) -> bool {
        // The input still takes letters here: Ctrl+n/p, Ctrl+j/k scroll too.
        if let Some(d) = list_step(&k, false, true) {
            self.scroll_summary(-d);
            return true;
        }
        match k.code {
            KeyCode::PageUp => self.scroll_summary(SUMMARY_ROWS as isize),
            KeyCode::PageDown => self.scroll_summary(-(SUMMARY_ROWS as isize)),
            KeyCode::Home => self.scroll_summary(isize::MAX / 2),
            KeyCode::End => self.summary_view = Some(0),
            KeyCode::Esc => self.summary_view = None,
            _ => {
                self.summary_view = None;
                return false;
            }
        }
        true
    }

    pub fn on_paste(&mut self, s: String) {
        match image_path(&s) {
            Some(img) => self.attach(img),
            None => self.input.insert_str(&s),
        }
        self.dirty = true;
    }

    /// An image into the message: kept, and `[Image #n]` put at the cursor,
    /// as other agents show it. Deleting the mark leaves the image out. Its
    /// text is read (OCR) meanwhile, to go along with it.
    fn attach(&mut self, img: (String, String)) {
        if self.image_ocr {
            let (path, texts) = (img.0.clone(), self.ocr_texts.clone());
            std::thread::spawn(move || {
                let t = ocr(&path);
                texts.lock().unwrap().insert(path, t);
            });
        }
        self.images.push(img);
        self.input
            .insert_str(&format!("[Image #{}] ", self.images.len()));
    }

    /// The OCR text of the images going out, appended to the message: lets
    /// any model (one that cannot see images too) read what they say.
    /// Waits up to 2 s for a reading still going on.
    fn with_ocr(&self, text: String, marked: &[(usize, String)]) -> String {
        if !self.image_ocr || marked.is_empty() {
            return text;
        }
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        while Instant::now() < deadline
            && marked
                .iter()
                .any(|(_, p)| !self.ocr_texts.lock().unwrap().contains_key(p))
        {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let texts = self.ocr_texts.lock().unwrap();
        let mut out = text;
        for (n, path) in marked {
            let Some(t) = texts.get(path).filter(|t| !t.trim().is_empty()) else {
                continue;
            };
            let t: String = t.chars().take(OCR_MAX_CHARS).collect();
            out.push_str(&format!("{OCR_MARK}image=\"{n}\" source=\"macOS OCR, may contain errors\">\n{t}\n</image-text>"));
        }
        out
    }
}

/// Write session `id` as Markdown to `file` (`~/` and relative to `cwd`
/// allowed), or to `cwd/bp-<short id>.md`; returns where it went.
fn export_to(id: &str, cwd: &std::path::Path, file: &str) -> anyhow::Result<std::path::PathBuf> {
    let session = bp_core::session::find_by_id(id)
        .ok_or_else(|| anyhow::anyhow!("this session is not recorded"))?;
    let file = file.trim();
    let path = match file.strip_prefix("~/") {
        _ if file.is_empty() => cwd.join(format!("bp-{}.md", crate::sessions::short_id(id))),
        Some(rest) => dirs::home_dir().unwrap_or_default().join(rest),
        None => cwd.join(file),
    };
    std::fs::write(&path, crate::sessions::markdown(&session)?)
        .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
    Ok(path)
}

/// Summaries shown at once in the history view.
pub const SUMMARY_ROWS: usize = 10;

const KNOWN: &[&str] = &[
    "loop", "reverse", "audit", "tui", "oracle", "memory", "ps", "kill", "side", "btw", "ask", "summary", "auto",
    "agents", "agent", "mcp", "goal", "budget", "cache", "help", "quit", "exit", "plan", "build", "undo", "redo",
    "compact", "model", "thinking", "clear", "status", "sessions", "new", "resume", "rename",
    "export",
];

pub struct PickRow {
    pub id: String,
    pub title: String,
    pub meta: String,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PickKind {
    Sessions,
    Models,
    Agents,
}

pub struct Picker {
    pub kind: PickKind,
    pub rows: Vec<PickRow>,
    pub sel: usize,
    /// Typed text narrowing the rows by title or id.
    pub filter: String,
}

impl Picker {
    pub fn visible(&self) -> Vec<&PickRow> {
        let f = self.filter.to_lowercase();
        self.rows
            .iter()
            .filter(|r| {
                f.is_empty()
                    || r.title.to_lowercase().contains(&f)
                    || r.id.starts_with(&f)
                    || r.meta.to_lowercase().contains(&f)
                    || (self.kind == PickKind::Models && model_matches(&r.id, &f))
            })
            .collect()
    }
}

/// The query of a one-line `model <query>`.
fn bare_model_query(text: &str) -> Option<&str> {
    let q = text.trim().strip_prefix("model ")?.trim();
    (!q.is_empty() && !q.contains('\n')).then_some(q)
}

/// The models `/model <query>` means: an exact id; else those `model_matches`
/// finds that begin with the query's first letter (`go1 v4.1` is
/// `go1/deepseek-v4.1-flash`, not `opencode-go/…`), or failing that all of them.
pub fn model_hits<'a>(ids: impl Iterator<Item = &'a str>, query: &str) -> Vec<&'a str> {
    let ids: Vec<&str> = ids.collect();
    if let Some(id) = ids.iter().find(|id| **id == query) {
        return vec![id];
    }
    let hits: Vec<&str> = ids
        .into_iter()
        .filter(|id| model_matches(id, query))
        .collect();
    let first = query
        .trim_start()
        .chars()
        .next()
        .map(|c| c.to_lowercase().to_string())
        .unwrap_or_default();
    let anchored: Vec<&str> = hits
        .iter()
        .copied()
        .filter(|id| id.to_lowercase().starts_with(&first))
        .collect();
    if anchored.is_empty() {
        hits
    } else {
        anchored
    }
}

/// Every whitespace-separated word of `query` appears in `id` in order,
/// letters not necessarily adjacent: `go14.1` and `go1 v4.1` both find
/// `go1/deepseek-v4.1-flash`.
pub fn model_matches(id: &str, query: &str) -> bool {
    let id = id.to_lowercase();
    !query.trim().is_empty()
        && query.to_lowercase().split_whitespace().all(|w| {
            let mut rest = id.chars();
            w.chars().all(|c| rest.any(|x| x == c))
        })
}

/// What a message bp sends on the user's behalf about MCP starts with.
pub const MCP_PREFIX: &str = "[mcp] ";

/// A row of the `/` menu: a command, or a skill.
pub struct MenuItem {
    pub name: String,
    pub arg: Option<&'static str>,
    pub about: String,
    pub kind: MenuKind,
}

pub struct Command {
    pub name: &'static str,
    pub arg: Option<&'static str>,
    pub about: &'static str,
}

/// A step up (-1) or down (1) in a list: the arrows, Ctrl+p / Ctrl+n, and
/// — where nothing is typed into the list — `k` / `j` (`letters`), and
/// Ctrl+k / Ctrl+j where those mean nothing else (`ctrl_jk`).
fn list_step(k: &KeyEvent, letters: bool, ctrl_jk: bool) -> Option<isize> {
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    let bare = k.modifiers.difference(KeyModifiers::SHIFT).is_empty();
    match k.code {
        KeyCode::Up if bare => Some(-1),
        KeyCode::Down if bare => Some(1),
        KeyCode::Char('p') if ctrl => Some(-1),
        KeyCode::Char('n') if ctrl => Some(1),
        KeyCode::Char('k') if ctrl && ctrl_jk => Some(-1),
        KeyCode::Char('j') if ctrl && ctrl_jk => Some(1),
        KeyCode::Char('k') if letters && bare => Some(-1),
        KeyCode::Char('j') if letters && bare => Some(1),
        _ => None,
    }
}

/// `BP_DEBUG_KEYS=1`: each key as the terminal delivered it, appended to
/// `~/.bp/logs/keys.log` — to see what a key combination arrives as.
fn debug_key(k: &KeyEvent) {
    static ON: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var("BP_DEBUG_KEYS").is_ok_and(|v| v == "1"));
    if !*ON {
        return;
    }
    use std::io::Write;
    let path = bp_core::config::state_dir().join("logs/keys.log");
    let _ = std::fs::create_dir_all(path.parent().unwrap());
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(
            f,
            "{} {:?} {:?} {:?}",
            chrono::Local::now().format("%H:%M:%S"),
            k.code,
            k.modifiers,
            k.kind
        );
    }
}

/// The key that opens or switches the side conversation, as Claude Code's
/// `/btw` has it: Cmd+; on macOS, Ctrl+; elsewhere. Ctrl+/ stays an alias.
pub fn side_toggle_modifier() -> KeyModifiers {
    if cfg!(target_os = "macos") {
        KeyModifiers::SUPER
    } else {
        KeyModifiers::CONTROL
    }
}

/// That key as the hints and prompts write it: "Cmd+;" or "Ctrl+;".
pub fn side_key_label() -> &'static str {
    if cfg!(target_os = "macos") {
        "Cmd+;"
    } else {
        "Ctrl+;"
    }
}

/// `/oracle q` as the message to send: the agent asks its oracle.
fn oracle_expand(text: &str) -> Option<String> {
    let q = text
        .trim()
        .strip_prefix("/oracle")
        .filter(|r| r.starts_with(char::is_whitespace))?;
    Some(format!("<command-name>/oracle</command-name>\nAsk the oracle (task, subagent_type \"oracle\", run_in_background false) the question below, with what you know that bears on it. Then tell me its answer as it gave it, and where you see it differently.\n\nARGUMENTS: {}", q.trim()))
}

/// The input as a command, without its slash: after `/`, or a line whose
/// first word starts a command's name (`au` → auto). Letters only, so a
/// message in Chinese, or one that matches nothing, is left alone.
fn command_form(text: &str) -> Option<&str> {
    if let Some(t) = text.strip_prefix('/') {
        return Some(t);
    }
    let first = text.split(' ').next()?;
    (!first.is_empty()
        && first.chars().all(|c| c.is_ascii_lowercase())
        && COMMANDS.iter().any(|c| c.name.starts_with(first)))
    .then_some(text)
}

/// The values a command's argument takes, offered after its name.
fn arg_choices(cmd: &str) -> &'static [(&'static str, &'static str)] {
    match cmd {
        "thinking" => &[
            ("off", "no thinking"),
            ("low", "think briefly"),
            ("medium", "think some"),
            ("high", "think hard"),
            ("max", "think hardest"),
        ],
        "auto" => &[
            ("stop", "end auto mode"),
            (
                "add",
                "a note the supervisor keeps while auto runs (e.g. commit at the end)",
            ),
        ],
        "goal" => &[
            ("clear", "drop the goal"),
            ("--verify", "deterministic shell command check"),
            ("--verify-timeout", "timeout for one check, in seconds or 10m"),
            ("--max-turns", "maximum work and check cycles"),
        ],
        "budget" => &[("off", "remove USD spend cap")],
        "audit" => &[("ai", "run offline audit and hand redacted findings to the model in read-only Plan Mode")],
        "reverse" => &[
            ("on", "enable Reverse Mode (Startup Gate + evidence + playbooks)"),
            ("off", "disable Reverse Mode"),
            ("status", "show current gate, phase, evidence, and circuit breaker"),
            ("pack", "show built-in and local overlay playbook pack status"),
            ("setup web", "install & hot-load chrome-devtools + js-reverse MCP servers"),
            ("doctor", "diagnose runtimes, Web Reverse MCPs, and Chrome CDP 9222"),
        ],
        "summary" => &[("on", "show what the agent is doing"), ("off", "hide it")],
        "kill" => &[("all", "stop every background terminal")],
        "loop" => &[
            ("--quiet", "isolated check (silent on NO_CHANGE)"),
            ("--persist", "persist to ~/.bp/jobs.json"),
            ("pause", "pause loop(s) (or: loop pause <id>)"),
            ("resume", "resume paused loop(s)"),
            ("run", "trigger a loop immediately (loop run <id>)"),
            ("stop", "stop every loop (or: loop stop <id>)"),
        ],
        _ => &[],
    }
}

/// A command by name; `btw` is the side conversation's other name (Codex's
/// too), kept out of the menu.
pub fn find_command(name: &str) -> Option<&'static Command> {
    let name = if name == "btw" { "side" } else { name };
    COMMANDS.iter().find(|c| c.name == name)
}

/// What the `/` menu offers, in the order shown.
pub const COMMANDS: &[Command] = &[
    Command {
        name: "model",
        arg: None,
        about: "pick a model (or /model <query>: openai gpt-5)",
    },
    Command {
        name: "thinking",
        arg: Some("<off|low|high|max>"),
        about: "set thinking level",
    },
    Command {
        name: "goal",
        arg: Some("[--verify \"<cmd>\"] [--verify-timeout 10m] [--max-turns N] [condition]|clear"),
        about: "work until verify command / check finds the goal met",
    },
    Command {
        name: "budget",
        arg: Some("[usd|off]"),
        about: "view or set the shared estimated USD budget",
    },
    Command {
        name: "cache",
        arg: None,
        about: "Prompt Cache X-Ray: hit rate, savings, and exact prefix divergence",
    },
    Command {
        name: "loop",
        arg: Some("[--quiet|--persist] [interval|\"cron\"] <prompt>|pause|resume|run|stop"),
        about: "repeat a prompt or /command on a schedule, self-paced, or isolated quiet check",
    },
    Command {
        name: "reverse",
        arg: Some("[on|off|status|pack|setup web|doctor]"),
        about: "toggle Reverse Mode, inspect packs, or install/hot-load Web Reverse MCPs",
    },
    Command {
        name: "audit",
        arg: Some("[ai]"),
        about: "local-first host security & AI/MCP/Skill supply-chain audit (read-only, 0 tokens offline)",
    },
    Command {
        name: "auto",
        arg: Some("[goal|stop]"),
        about: "a supervisor drives the work after every turn",
    },
    Command {
        name: "oracle",
        arg: Some("<question>"),
        about: "a second opinion from a stronger model, via the agent",
    },
    Command {
        name: "memory",
        arg: None,
        about: "what this project's memory holds",
    },
    Command {
        name: "init",
        arg: Some("[notes]"),
        about: "write or improve this project's AGENTS.md",
    },
    Command {
        name: "features",
        arg: Some("[notes]"),
        about: "index this project's features in .bp/features.md, for #id",
    },
    Command {
        name: "review",
        arg: Some("[notes]"),
        about: "the oracle reviews the uncommitted changes; nothing is edited",
    },
    Command {
        name: "ps",
        arg: None,
        about: "background terminals: what runs, for how long, its last line",
    },
    Command {
        name: "kill",
        arg: Some("<id|all>"),
        about: "stop a background terminal, or all of them",
    },
    Command {
        name: "side",
        arg: Some("[question]"),
        about: "a side conversation on this session's context, with its tools; not added to it",
    },
    Command {
        name: "ask",
        arg: Some("<project> <question>"),
        about: "another live bp session answers on its own context",
    },
    Command {
        name: "summary",
        arg: Some("[on|off]"),
        about: "what the agent is doing, in two lines above the input",
    },
    Command {
        name: "mcp",
        arg: None,
        about: "switch MCP servers on or off for this session",
    },
    Command {
        name: "tui",
        arg: None,
        about: "what the screen shows: task list, summary, thinking, diffs, speed",
    },
    Command {
        name: "agents",
        arg: None,
        about: "background subagents: steer or stop one",
    },
    Command {
        name: "sessions",
        arg: None,
        about: "switch to another session of this project",
    },
    Command {
        name: "new",
        arg: None,
        about: "start a new session",
    },
    Command {
        name: "resume",
        arg: Some("[query]"),
        about: "switch to a session of any project (pick from the list)",
    },
    Command {
        name: "rename",
        arg: Some("[title]"),
        about: "name this session; alone, have the model title it from what it is about now",
    },
    Command {
        name: "plan",
        arg: None,
        about: "read-only planning mode",
    },
    Command {
        name: "build",
        arg: None,
        about: "back to build mode",
    },
    Command {
        name: "undo",
        arg: None,
        about: "revert the last turn's file changes",
    },
    Command {
        name: "redo",
        arg: None,
        about: "reapply what /undo reverted",
    },
    Command {
        name: "compact",
        arg: None,
        about: "summarize the conversation to free context",
    },
    Command {
        name: "export",
        arg: Some("[file]"),
        about: "save this session as Markdown (bp-<id>.md here by default)",
    },
    Command {
        name: "status",
        arg: None,
        about: "model, mode, context and session",
    },
    Command {
        name: "clear",
        arg: None,
        about: "clear the screen",
    },
    Command {
        name: "help",
        arg: None,
        about: "keys and commands",
    },
    Command {
        name: "quit",
        arg: None,
        about: "exit bp",
    },
];

const HELP: &str = "Enter send (while running: steer into the turn) · Tab queue for after the turn · Esc interrupt (sends pending steers now) · Shift+← / Alt+↑ edit last queued · Shift+Tab plan/build · Alt+Enter or Ctrl-J newline · PgUp/PgDn or wheel scroll · drag to select and copy (Option-drag: the terminal's selection) · Ctrl+End jump to latest · Ctrl-C twice quit
/sessions /new /resume [query] /plan /build /undo /redo /compact /export [file] /model <provider/model> /thinking <level> /status /clear /quit";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_writes_the_session_as_markdown_where_asked() {
        use bp_core::session::{EntryBody, SessionFile};
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let _g = bp_core::session::tests_env::home(home.path());
        let mut s = SessionFile::create(cwd.path(), None).unwrap();
        s.append(EntryBody::Message {
            message: bp_types::Message::user("what is up"),
        })
        .unwrap();
        s.append(EntryBody::Message {
            message: bp_types::Message::assistant(vec![bp_types::Part::Text {
                text: "all good".into(),
            }]),
        })
        .unwrap();
        let id = s.header.id.clone();
        let p = export_to(&id, cwd.path(), "").unwrap();
        assert_eq!(
            p,
            cwd.path()
                .join(format!("bp-{}.md", crate::sessions::short_id(&id)))
        );
        let md = std::fs::read_to_string(&p).unwrap();
        assert!(
            md.contains("**User**\n\nwhat is up\n") && md.contains("**Assistant**\n\nall good\n"),
            "{md}"
        );
        assert_eq!(
            export_to(&id, cwd.path(), " notes.md ").unwrap(),
            cwd.path().join("notes.md")
        );
        assert!(export_to("no-such-session", cwd.path(), "").is_err());
    }

    #[test]
    fn commands_are_offered_without_the_slash_and_run_only_when_whole() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            bp_core::Handle::detached(),
            tx,
            "m".into(),
            "high".into(),
            1000,
            "s".into(),
            "/tmp".into(),
            Default::default(),
        );
        let names = |app: &App| app.menu().into_iter().map(|m| m.name).collect::<Vec<_>>();
        app.input.set("au");
        assert_eq!(names(&app), ["audit", "auto"]);
        assert_eq!(app.bare_command(), None, "a prefix is not a command");
        app.input.set("auto ");
        assert_eq!(names(&app), ["auto stop", "auto add"]);
        app.input.set("/thinking h");
        assert_eq!(
            names(&app),
            ["thinking high"],
            "the slash form gets the values too"
        );
        app.input.set("auto stop");
        assert_eq!(app.bare_command().as_deref(), Some("/auto stop"));
        app.input.set("status");
        assert_eq!(app.bare_command().as_deref(), Some("/status"));
        app.input.set("side what is this");
        assert_eq!(
            app.bare_command().as_deref(),
            Some("/side what is this"),
            "free text needs no slash"
        );
        app.input.set("btw what is this");
        assert_eq!(
            app.bare_command().as_deref(),
            Some("/btw what is this"),
            "btw is side's other name"
        );
        app.input.set("auto 把测试修好");
        assert_eq!(app.bare_command().as_deref(), Some("/auto 把测试修好"));
        app.input.set("btw, the tests fail");
        assert_eq!(app.bare_command(), None, "`btw,` is a message");
        app.input.set("status of the build");
        assert_eq!(
            app.bare_command(),
            None,
            "a command taking nothing, followed by words, is a message"
        );
        // A space an input method put first changes nothing.
        app.input.set(" au");
        assert_eq!(names(&app), ["audit", "auto"]);
        app.input.set(" auto stop");
        assert_eq!(app.bare_command().as_deref(), Some("/auto stop"));
        app.input.set(" /thinking h");
        assert_eq!(names(&app), ["thinking high"]);
        // Messages stay messages.
        for m in ["add tests for it", "修一下 auto 的 bug", "Auto mode"] {
            app.input.set(m);
            assert!(app.menu().is_empty() && app.bare_command().is_none(), "{m}");
        }
        // Enter on a whole command runs it; Esc first makes it a message.
        let key = |c| KeyEvent::new(c, crossterm::event::KeyModifiers::NONE);
        app.input.set("compact");
        assert!(app.on_bare_key(key(KeyCode::Enter)));
        assert!(matches!(rx.try_recv(), Ok(Job::Compact)) && app.input.text().is_empty());
        app.input.set("compact");
        assert!(app.on_bare_key(key(KeyCode::Esc)));
        assert!(app.bare_command().is_none() && app.menu().is_empty());
        assert!(
            !app.on_bare_key(key(KeyCode::Enter)) && !app.on_menu_key(key(KeyCode::Enter)),
            "Enter then sends it as text"
        );
    }

    #[test]
    fn tui_settings_wait_for_enter_and_esc_drops_them() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            bp_core::Handle::detached(),
            tx,
            "m".into(),
            "high".into(),
            1000,
            "s".into(),
            "/tmp".into(),
            Default::default(),
        );
        let key = |c| KeyEvent::new(c, crossterm::event::KeyModifiers::NONE);
        app.command("/tui");
        app.on_settings_key(key(KeyCode::Char(' ')));
        assert!(app.prefs.todos, "Space alone changes nothing yet");
        assert_eq!(app.pending_or("todos", true), (false, true));
        app.on_settings_key(key(KeyCode::Char(' ')));
        assert!(app.pending.is_empty(), "switched back: nothing pending");
        app.on_settings_key(key(KeyCode::Char(' ')));
        app.on_settings_key(key(KeyCode::Esc));
        assert!(
            app.settings_sel.is_none() && app.pending.is_empty() && app.prefs.todos,
            "Esc drops it"
        );
    }

    #[test]
    fn ctrl_end_jumps_to_the_latest_and_plain_end_stays_the_inputs() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            bp_core::Handle::detached(),
            tx,
            "m".into(),
            "high".into(),
            1000,
            "s".into(),
            "/tmp".into(),
            Default::default(),
        );
        let key = |c, m| KeyEvent::new(c, m);
        app.on_key(key(KeyCode::PageUp, KeyModifiers::NONE));
        app.on_key(key(KeyCode::PageUp, KeyModifiers::NONE));
        assert_eq!(app.scroll, 20);
        // Plain End is the input's: the transcript stays where it is.
        app.input.set("hello");
        app.input.home();
        app.on_key(key(KeyCode::End, KeyModifiers::NONE));
        assert_eq!(app.scroll, 20, "plain End scrolled the transcript");
        // Ctrl+End goes back to the latest message.
        app.on_key(key(KeyCode::End, KeyModifiers::CONTROL));
        assert_eq!(app.scroll, 0);
        assert_eq!(app.input.text(), "hello", "the jump touched the input");
    }

    #[test]
    fn auto_add_notes_a_running_auto_and_starts_one_otherwise() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            bp_core::Handle::detached(),
            tx,
            "m".into(),
            "high".into(),
            1000,
            "s".into(),
            "/tmp".into(),
            Default::default(),
        );
        *app.goal.lock().unwrap() = Some(crate::goal::Goal::auto("ship it"));
        app.command("/auto add commit at the end");
        app.command("/auto add   run the tests first ");
        assert_eq!(
            app.goal.lock().unwrap().as_ref().unwrap().notes,
            ["commit at the end", "run the tests first"]
        );
        app.command("/auto add");
        assert_eq!(
            app.goal.lock().unwrap().as_ref().unwrap().notes.len(),
            2,
            "alone it lists, adds nothing"
        );
        // Not running: a goal like any other.
        *app.goal.lock().unwrap() = None;
        app.command("/auto add a login page");
        assert_eq!(
            app.goal
                .lock()
                .unwrap()
                .as_ref()
                .map(|g| g.condition.clone())
                .as_deref(),
            Some("add a login page")
        );
        assert!(matches!(rx.try_recv(), Ok(Job::Prompt(_))));
    }

    #[test]
    fn a_loop_due_mid_turn_waits_and_runs_once_without_queueing() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(bp_core::Handle::detached(), tx, "m".into(), "high".into(), 1000, "s".into(), "/tmp".into(), Default::default());
        let prompts = |rx: &mut tokio::sync::mpsc::UnboundedReceiver<Job>| std::iter::from_fn(|| rx.try_recv().ok()).filter(|j| matches!(j, Job::Prompt(_))).count();
        app.command("/loop 1m check the CI");
        assert_eq!(prompts(&mut rx), 1);
        // Its own turn has not ended: ten overdue ticks start nothing more.
        for _ in 0..10 {
            app.loops[0].next_at = chrono::Utc::now() - chrono::Duration::seconds(1);
            app.loop_tick();
        }
        assert_eq!(prompts(&mut rx), 0, "nothing runs on top of a run");
        assert!(app.handle.inbox.next_turn_input().is_none(), "and nothing is queued");
        app.loop_turn_ended(TurnEndReason::Stop);
        app.loop_tick();
        app.loop_tick();
        assert_eq!(prompts(&mut rx), 1, "once idle, it runs once, not once per missed minute");
        assert!(app.loops[0].next_at > chrono::Utc::now() + chrono::Duration::seconds(50), "the next counts from this run");
        assert_eq!(app.loops[0].runs, 2);
    }

    #[test]
    fn loops_run_at_once_then_on_their_pace() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            bp_core::Handle::detached(),
            tx,
            "m".into(),
            "high".into(),
            1000,
            "s".into(),
            "/tmp".into(),
            Default::default(),
        );
        let sent = |rx: &mut tokio::sync::mpsc::UnboundedReceiver<Job>| match rx.try_recv() {
            Ok(Job::Prompt(p)) => Some(p.text),
            _ => None,
        };
        app.command("/loop 5m check the CI");
        assert_eq!(
            sent(&mut rx).as_deref(),
            Some("check the CI"),
            "the first run goes at once"
        );
        app.loop_tick();
        assert!(sent(&mut rx).is_none(), "the next one waits five minutes");
        assert!(app.loops[0].next_at > chrono::Utc::now() + chrono::Duration::seconds(290));

        app.loop_turn_ended(TurnEndReason::Stop);
        app.command("/loop watch the deploy");
        assert!(
            sent(&mut rx).is_some_and(|t| t.starts_with("watch the deploy\n\n[/loop, self-paced"))
        );
        assert!(app.loops[1].running);
        app.push(Item::Assistant {
            text: "Still rolling out.\n**NEXT: 15m** (waiting)".into(),
            thinking: String::new(),
            done: true,
        });
        app.loop_turn_ended(TurnEndReason::Stop);
        assert!(
            !app.loops[1].running
                && app.loops[1].next_at > chrono::Utc::now() + chrono::Duration::seconds(890)
        );
        app.loops[1].next_at = chrono::Utc::now();
        app.loop_tick();
        assert!(sent(&mut rx).is_some());
        assert!(app.loop_started.is_some());
        app.push(Item::Assistant {
            text: "Deployed.\nNEXT: stop".into(),
            thinking: String::new(),
            done: true,
        });
        app.loop_turn_ended(TurnEndReason::Stop);
        assert_eq!(app.loops.len(), 1, "the agent ended the self-paced loop");

        // Abort pauses the loop instead of hammering the model.
        app.loops[0].next_at = chrono::Utc::now();
        app.loop_tick();
        assert!(sent(&mut rx).is_some());
        app.loop_turn_ended(TurnEndReason::Aborted);
        assert!(app.loops[0].paused);
        app.command("/loop resume 1");
        assert!(!app.loops[0].paused);
        assert!(sent(&mut rx).is_none(), "resume respects upcoming schedule");
        app.command("/loop run 1");
        assert!(sent(&mut rx).is_some(), "/loop run triggers immediately");
        app.loop_turn_ended(TurnEndReason::Stop);

        // Missing NEXT: falls back immediately to PACE_DEFAULT instead of stalling 30m.
        app.command("/loop check health");
        assert!(sent(&mut rx).is_some());
        app.push(Item::Assistant {
            text: "Looks fine (forgot next line)".into(),
            thinking: String::new(),
            done: true,
        });
        app.loop_turn_ended(TurnEndReason::Stop);
        assert!(!app.loops[1].running);
        assert!(app.loops[1].next_at > chrono::Utc::now() + chrono::Duration::seconds(580));

        // --max 1 ends automatically after 1 run.
        app.command("/loop --max 1 5m one shot");
        assert!(sent(&mut rx).is_some());
        app.loop_turn_ended(TurnEndReason::Stop);
        assert_eq!(app.loops.len(), 2, "max_runs=1 auto-removed after completion");

        // Quiet loop stays silent on NO_CHANGE and alerts on failure.
        app.command("/loop --quiet 5m check build");
        let qid = app.loops.last().unwrap().id;
        app.loops.last_mut().unwrap().running = true;
        let items_before = app.items.len();
        app.finish_quiet_loop(qid, Ok("NO_CHANGE".into()));
        assert_eq!(app.items.len(), items_before, "NO_CHANGE adds zero items to transcript");
        assert!(app.toast.as_ref().is_some_and(|(t, _)| t.contains("no change")));
        app.loops.last_mut().unwrap().running = true;
        app.finish_quiet_loop(qid, Ok("Build failed in auth.rs".into()));
        assert!(app.items.len() > items_before, "real alert surfaces to transcript");

        app.command("/loop 5m /compact");
        assert_eq!(
            app.loops.len(),
            3,
            "a command sending no message cannot loop"
        );
        app.command("/loop stop");
        assert!(app.loops.is_empty());
    }

    #[test]
    fn lists_move_with_vim_keys_where_nothing_is_typed_into_them() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            bp_core::Handle::detached(),
            tx,
            "m".into(),
            "high".into(),
            1000,
            "s".into(),
            "/tmp".into(),
            Default::default(),
        );
        let key = |c| KeyEvent::new(c, crossterm::event::KeyModifiers::NONE);
        let ctrl = |c| KeyEvent::new(KeyCode::Char(c), crossterm::event::KeyModifiers::CONTROL);
        // A list nothing is typed into: j / k, g / G.
        app.command("/tui");
        app.on_key(key(KeyCode::Char('j')));
        app.on_key(key(KeyCode::Char('j')));
        assert_eq!(app.settings_sel, Some(2));
        app.on_key(key(KeyCode::Char('k')));
        assert_eq!(app.settings_sel, Some(1));
        app.on_key(key(KeyCode::Char('G')));
        assert_eq!(
            app.settings_sel,
            Some(super::super::settings::ROWS.len() - 1)
        );
        app.on_key(key(KeyCode::Esc));
        // The input's menu: Ctrl+n moves, j is a letter.
        app.input.set("/");
        app.on_key(ctrl('n'));
        assert_eq!(app.menu_sel, 1);
        app.on_key(key(KeyCode::Char('j')));
        assert_eq!(app.input.text(), "/j");
        app.input.clear();
        // The agent's question: j moves over the options, a letter starts an
        // answer of one's own, and j on that line is a letter too.
        app.ask = Some(Ask::from(
            "q1".into(),
            &serde_json::json!([{"question": "Which?", "options": [{"label": "a"}, {"label": "b"}]}]),
        ));
        app.on_key(key(KeyCode::Char('j')));
        assert_eq!(app.ask.as_ref().unwrap().cursor, 1);
        app.on_key(key(KeyCode::Char('j')));
        assert_eq!(
            app.ask.as_ref().unwrap().cursor,
            2,
            "onto the line for one's own answer"
        );
        app.on_key(key(KeyCode::Char('j')));
        app.on_key(key(KeyCode::Char('x')));
        assert_eq!(app.ask.as_ref().unwrap().custom, "jx");
    }

    #[test]
    fn a_paused_auto_lets_commands_through() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            bp_core::Handle::detached(),
            tx,
            "m".into(),
            "high".into(),
            1000,
            "s".into(),
            "/tmp".into(),
            Default::default(),
        );
        *app.goal.lock().unwrap() = Some(crate::goal::Goal::auto("ship it"));
        app.command("/compact");
        assert!(rx.try_recv().is_err(), "auto driving: /compact waits");
        app.goal.lock().unwrap().as_mut().unwrap().paused = true;
        app.command("/compact");
        assert!(
            matches!(rx.try_recv(), Ok(Job::Compact)),
            "auto paused: nothing runs, so /compact goes"
        );
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn the_ocr_script_parses() {
        // osascript checks the syntax before it runs: a missing file still
        // gets a clean (empty) answer, a broken script an error.
        let out = std::process::Command::new("osascript")
            .args(["-l", "JavaScript", "-e", bp_llm::OCR_SCRIPT, "/nonexistent.png"])
            .output()
            .unwrap();
        assert!(
            !String::from_utf8_lossy(&out.stderr).contains("SyntaxError"),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn cache_misses_are_pointed_out_with_their_reason() {
        let u = |input: u64, cache_read: u64| bp_types::Usage {
            input,
            cache_read,
            ..Default::default()
        };
        let mut c = CacheWatch::default();
        c.resumed(
            std::time::SystemTime::now() - std::time::Duration::from_secs(10 * 3600),
            "opencode-go/deepseek-v4.1-flash".into(),
            447_000,
            Some(7),
        );
        let n = c
            .note(
                &u(447_371, 1_536),
                "opencode-go/deepseek-v4.1-flash",
                Some(7),
                None,
            )
            .unwrap();
        let t = n.strip_prefix("⚠ ").unwrap().as_bytes();
        assert!(
            t[2] == b':' && t[5] == b':' && t[8] == b' ',
            "HH:MM:SS first: {n}"
        );
        assert!(
            n.contains("447k tokens")
                && n.contains("0% came")
                && n.contains("10h 0m ago")
                && n.contains("445k tokens billed"),
            "{n}"
        );
        assert_eq!(
            c.note(
                &u(300, 447_000),
                "opencode-go/deepseek-v4.1-flash",
                Some(7),
                None
            ),
            None,
            "a hit says nothing"
        );
        // Two files read in: new content, not a miss.
        assert_eq!(
            c.note(
                &u(28_000, 447_300),
                "opencode-go/deepseek-v4.1-flash",
                Some(7),
                None
            ),
            None
        );
        let n = c
            .note(
                &u(480_000, 0),
                "opencode-go/deepseek-v4.1-flash",
                Some(8),
                None,
            )
            .unwrap();
        assert!(n.contains("tool list changed"), "{n}");
        let sol = bp_llm::Registry::builtin().resolve("gpt-5.6-sol").0.price;
        let n = c
            .note(&u(480_000, 0), "relay/gpt-5.6-sol", Some(8), sol.as_ref())
            .unwrap();
        assert!(n.contains("model changed"), "{n}");
        // 480k uncached past the 272k tier: (8 − 0.8) per million more.
        assert!(
            n.contains("(~$3.46 more than from the cache, at list price)"),
            "{n}"
        );
        assert!(c.report().contains("3 request(s)"), "{}", c.report());
        let mut spend = Spend::default();
        assert_eq!(spend.report(), "cost: no requests yet");
        spend.add(None, &u(1000, 0));
        assert!(
            spend.report().starts_with("cost: unknown"),
            "{}",
            spend.report()
        );
        spend.add(sol.as_ref(), &u(100_000, 0));
        assert!(
            spend.report().starts_with(
                "cost: ~$0.40 at list prices, 1 request(s); 1 request(s) of models without"
            ),
            "{}",
            spend.report()
        );
        let mut fresh = CacheWatch::default();
        assert_eq!(
            fresh.note(&u(40_000, 0), "a/b", None, None),
            None,
            "a session's first request has nothing cached"
        );
        fresh.note(&u(100, 40_000), "a/b", None, None);
        fresh.rebuilt();
        assert_eq!(
            fresh.note(&u(9_000, 0), "a/b", None, None),
            None,
            "nothing to find right after a compaction"
        );
    }

    #[test]
    fn compaction_drops_transcript_before_the_kept_tail() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            bp_core::Handle::detached(),
            tx,
            "m".into(),
            "high".into(),
            1000,
            "s".into(),
            "/tmp".into(),
            Default::default(),
        );
        app.push(Item::User {
            text: "old".into(),
            images: vec![],
        });
        app.push(Item::Tool {
            id: "t".into(),
            name: "read".into(),
            summary: "old".into(),
            command: String::new(),
            path: String::new(),
            status: ToolStatus::Ok,
            output: "x".repeat(10_000),
            diff: Value::Null,
        });
        app.push(Item::User {
            text: "kept".into(),
            images: vec![],
        });
        app.push(Item::Assistant {
            text: "answer".into(),
            thinking: String::new(),
            done: true,
        });
        app.on_event(AgentEvent::CompactionEnd {
            tokens_before: 100,
            tokens_after: 20,
            kept_visible_items: 2,
            usage: None,
            summary: Some("summary".into()),
        });
        assert!(matches!(app.items[0].item, Item::Compacted { .. }));
        assert_eq!(app.items.len(), 3);
        assert!(matches!(&app.items[1].item, Item::User { text, .. } if text == "kept"));
    }

    #[test]
    fn restoring_pending_input_keeps_and_renumbers_images() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            bp_core::Handle::detached(),
            tx,
            "m".into(),
            "high".into(),
            1000,
            "s".into(),
            "/tmp".into(),
            Default::default(),
        );
        app.input.set("draft [Image #1]");
        app.images.push(("draft.png".into(), "image/png".into()));
        let mut pending = PendingInput::new("queued [Image #1]");
        pending
            .images
            .push(("queued.png".into(), "image/png".into()));
        app.restore_pending(vec![pending]);
        assert_eq!(app.input.text(), "queued [Image #1]\n\ndraft [Image #2]");
        assert_eq!(
            app.images.iter().map(|i| i.0.as_str()).collect::<Vec<_>>(),
            ["queued.png", "draft.png"]
        );
    }

    #[test]
    fn pasted_image_paths_are_recognized() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("shot one.png");
        std::fs::write(&p, b"x").unwrap();
        let finder = p.display().to_string().replace(' ', "\\ ");
        assert_eq!(image_path(&finder).unwrap().1, "image/png");
        assert!(image_path(&format!("'{}'", p.display())).is_some());
        assert!(image_path("just some text.png").is_none(), "not a file");
        assert!(image_path(&d.path().join("a.txt").display().to_string()).is_none());
    }

    #[test]
    fn speed_averages_first_token_and_output_rate() {
        let mut s = Speed::default();
        assert!(s.short().is_none());
        for (ttft, gen, tokens) in [(0.05, 0.4, 40u64), (0.15, 0.4, 20)] {
            s.sent = Some(Instant::now() - std::time::Duration::from_secs_f64(ttft + gen));
            s.first = None;
            // As if the first token came `ttft` after sending.
            s.first = Some(Instant::now() - std::time::Duration::from_secs_f64(gen));
            s.ttft.push(ttft);
            s.end(Some(tokens));
        }
        assert_eq!(s.ttft.len(), 2);
        assert_eq!(s.tps.len(), 2);
        let short = s.short().unwrap();
        assert!(
            short.starts_with("⏱ 0.1s · ") && short.ends_with(" t/s"),
            "{short}"
        );
        assert!(s.report().contains("2 requests"));
        // A one-token answer is not a speed sample.
        s.first = Some(Instant::now());
        s.end(Some(1));
        assert_eq!(s.tps.len(), 2);
    }

    #[test]
    fn todo_results_parse_and_summarize() {
        let out = r#"[{"content":"a","status":"completed","priority":"high"},{"content":"b","status":"in_progress","priority":"low"}]"#;
        assert_eq!(
            parse_todos(out).unwrap(),
            [
                ("a".to_string(), "completed".to_string()),
                ("b".to_string(), "in_progress".to_string())
            ]
        );
        let args =
            serde_json::json!({"todos": serde_json::from_str::<serde_json::Value>(out).unwrap()});
        assert_eq!(summarize("todowrite", &args), "1/2 · now: b");
        assert!(parse_todos("not json").is_none());
    }

    #[test]
    fn tool_summaries() {
        assert_eq!(
            summarize("read", &serde_json::json!({"filePath": "/a/b.rs"})),
            "/a/b.rs"
        );
        assert_eq!(
            summarize("bash", &serde_json::json!({"command": "cargo test\n--x"})),
            "cargo test"
        );
        assert_eq!(
            summarize(
                "grep",
                &serde_json::json!({"pattern": "TODO", "path": "src"})
            ),
            "TODO in src"
        );
    }

    #[test]
    fn a_model_query_matches_words_as_subsequences() {
        let id = "go1/deepseek-v4.1-flash";
        for q in [
            "go14.1",
            "go1 v4.1",
            "GO1 dsv4.1",
            "go1/deepseek-v4.1-flash",
        ] {
            assert!(model_matches(id, q), "{q}");
        }
        for q in ["", "  ", "go2", "v4.1 go1x", "4.1go1"] {
            assert!(!model_matches(id, q), "{q}");
        }
        let row = |id: &str| PickRow {
            id: id.into(),
            title: id.into(),
            meta: String::new(),
        };
        let p = Picker {
            kind: PickKind::Models,
            rows: vec![
                row("go1/deepseek-v4.1-flash"),
                row("go1/deepseek-v4-pro"),
                row("opencode-go/deepseek-v4.1-flash"),
            ],
            sel: 0,
            filter: "go1 v4".into(),
        };
        assert_eq!(
            p.visible().len(),
            3,
            "the list filter keeps every fuzzy match"
        );
        let ids = [
            "go1/deepseek-v4.1-flash",
            "go1/deepseek-v4-pro",
            "go1/glm-5.3",
            "go1/glm-5.3-flash",
            "opencode-go/deepseek-v4.1-flash",
            "gateway/deepseek-v4.1-flash",
        ];
        let hits = |q| model_hits(ids.iter().copied(), q);
        assert_eq!(hits("go14.1"), ["go1/deepseek-v4.1-flash"]);
        assert_eq!(
            hits("go1 v4.1"),
            ["go1/deepseek-v4.1-flash"],
            "anchored at the start beats opencode-go/…"
        );
        assert_eq!(hits("go1/glm-5.3"), ["go1/glm-5.3"], "an exact id wins");
        assert_eq!(hits("go1 glm"), ["go1/glm-5.3", "go1/glm-5.3-flash"]);
        assert_eq!(
            hits("v4.1"),
            [
                "go1/deepseek-v4.1-flash",
                "opencode-go/deepseek-v4.1-flash",
                "gateway/deepseek-v4.1-flash"
            ],
            "nothing starts with v: every match"
        );
        assert!(hits("xyz").is_empty());
        assert_eq!(bare_model_query(" model go1 v4.1 "), Some("go1 v4.1"));
        assert_eq!(bare_model_query("model 这个字段\n怎么改"), None);
        assert_eq!(bare_model_query("model"), None);
        assert_eq!(bare_model_query("models go1"), None);
    }

    #[test]
    fn prefix_snapshot_diff_pinpoints_system_tools_and_message_mutations() {
        let base = PrefixSnapshot {
            model: "anthropic/claude-sonnet-4-6".into(),
            thinking: Some(bp_llm::ThinkingLevel::Medium),
            fingerprint: 1,
            system_bytes: 20,
            system_hash: fnv1a(b"line1\nline2"),
            system_lines: vec!["line1".into(), "line2".into()],
            tool_names: vec!["read".into(), "bash".into()],
            tools_hash: 100,
            msg_hashes: vec![
                (bp_types::Role::User, 11, 10),
                (bp_types::Role::Assistant, 22, 20),
            ],
        };
        // Appending a new message keeps the prefix byte-identical.
        let mut appended = base.clone();
        appended.msg_hashes.push((bp_types::Role::User, 33, 15));
        assert_eq!(appended.diff_from(&base), None);

        // Thinking level change.
        let mut think = base.clone();
        think.thinking = Some(bp_llm::ThinkingLevel::High);
        let d = think.diff_from(&base).unwrap();
        assert!(d.contains("thinking level changed (medium → high)"), "{d}");

        // System line mutation.
        let mut sys = base.clone();
        sys.system_lines[1] = "line2-changed".into();
        sys.system_hash = fnv1a(b"line1\nline2-changed");
        let d = sys.diff_from(&base).unwrap();
        assert!(d.contains("system prompt diverged at line 2"), "{d}");

        // Tool list change (MCP server toggled).
        let mut tools = base.clone();
        tools.tool_names.push("mcp_github".into());
        tools.tools_hash = 200;
        let d = tools.diff_from(&base).unwrap();
        assert!(d.contains("added [mcp_github]"), "{d}");

        // In-place message mutation.
        let mut mutated = base.clone();
        mutated.msg_hashes[1] = (bp_types::Role::Assistant, 99, 42);
        let d = mutated.diff_from(&base).unwrap();
        assert!(d.contains("message #2 (Assistant) mutated in-place"), "{d}");

        // X-Ray report works with snapshot + usage.
        let mut cw = CacheWatch {
            last_snap: Some(base.clone()),
            prev_snap: Some(base),
            ..Default::default()
        };
        let _ = cw.note(
            &bp_types::Usage { input: 500, cache_read: 9500, cache_write: 0, output: 100, reasoning: 0 },
            "anthropic/claude-sonnet-4-6",
            Some(1),
            None,
        );
        let xray = cw.xray();
        assert!(xray.contains("95% hit") && xray.contains("byte-identical prefix"), "{xray}");
    }
}

//! Session JSONL: a header line, then append-only entries forming a tree by
//! `parent_id`. The file is the source of truth; the SQLite index is
//! rebuilt from it.

use anyhow::{bail, Context, Result};
use bp_types::{Message, TurnEndReason, Usage};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

pub const VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Header {
    #[serde(rename = "type")]
    pub kind: String,
    pub version: u32,
    pub id: String,
    pub timestamp: String,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forked_from: Option<String>,
    /// `cron:<job>` / `wakeup:<job>` for scheduled runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EntryBody {
    Message { message: Message },
    TurnEnd {
        reason: TurnEndReason,
        steps: u32,
        usage: Usage,
        duration_ms: u64,
        model: String,
    },
    ModelChange { provider: String, model: String },
    ThinkingChange { level: String },
    ModeChange { mode: String },
    Compaction { summary: String, first_kept_id: Option<String>, tokens_before: u64, tokens_after: u64 },
    /// Replace or (with `None`) hide an earlier entry from the context.
    ContextEdit { target_id: String, replacement: Option<Message> },
    Title { title: String, source: String },
    Snapshot { before_tree: String, after_tree: String, files: Vec<String> },
    DiscardedOutput { text_preview: String, output_chars: usize },
    PendingAdd {
        client_id: String,
        kind: String,
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<(String, String)>,
    },
    PendingDone { client_id: String, result: String },
    Custom { kind: String, data: serde_json::Value },
    Label { target_id: String, label: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub id: String,
    pub parent_id: Option<String>,
    pub timestamp: String,
    #[serde(flatten)]
    pub body: EntryBody,
}

impl Entry {
    /// Entries that never reach the model.
    pub fn is_out_of_context(&self) -> bool {
        !matches!(self.body, EntryBody::Message { .. } | EntryBody::Compaction { .. })
    }
}

pub fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

pub fn new_session_id() -> String {
    // uuidv7-ish: 48-bit millisecond time, then randomness; sorts by time.
    let ms = chrono::Utc::now().timestamp_millis() as u64;
    let r: u128 = rand::random();
    let hi = (ms << 16) | 0x7000 | ((r >> 116) as u64 & 0x0fff);
    let lo = (r as u64 & 0x3fff_ffff_ffff_ffff) | 0x8000_0000_0000_0000;
    format!(
        "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
        hi >> 32,
        (hi >> 16) & 0xffff,
        hi & 0xffff,
        lo >> 48,
        lo & 0xffff_ffff_ffff
    )
}

pub(crate) fn legacy_encode_cwd(cwd: &Path) -> String {
    let s = cwd.to_string_lossy();
    let s = s.trim_start_matches('/');
    format!("--{}--", s.replace(['/', '\\', ':'], "-"))
}

/// A readable path plus a hash: the readable part alone is ambiguous when a
/// path component contains `-`.
pub fn encode_cwd(cwd: &Path) -> String {
    let raw = cwd.to_string_lossy();
    let mut hash = 0xcbf29ce484222325u64;
    for byte in raw.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{}-{hash:016x}", legacy_encode_cwd(cwd))
}

pub fn legacy_cwd_dir(cwd: &Path) -> PathBuf {
    sessions_root().join(legacy_encode_cwd(cwd))
}

pub fn sessions_root() -> PathBuf {
    crate::config::state_dir().join("sessions")
}

pub struct SessionFile {
    pub path: PathBuf,
    pub header: Header,
    file: File,
    ids: HashSet<String>,
    pub leaf: Option<String>,
}

impl SessionFile {
    pub fn create(cwd: &Path, origin: Option<String>) -> Result<Self> {
        let header = Header {
            kind: "session".into(),
            version: VERSION,
            id: new_session_id(),
            timestamp: now(),
            cwd: cwd.to_string_lossy().into_owned(),
            git_root: crate::config::git_root(cwd).map(|p| p.to_string_lossy().into_owned()),
            git_branch: git_branch(cwd),
            parent_session: None,
            forked_from: None,
            origin,
        };
        Self::create_with(header)
    }

    pub fn create_with(header: Header) -> Result<Self> {
        let dir = sessions_root().join(encode_cwd(Path::new(&header.cwd)));
        std::fs::create_dir_all(&dir)?;
        let stamp = header.timestamp.replace([':', '.'], "-");
        let path = dir.join(format!("{stamp}_{}.jsonl", header.id));
        let mut file = OpenOptions::new().create_new(true).append(true).open(&path)?;
        lock(&file, &path)?;
        writeln!(file, "{}", serde_json::to_string(&header)?)?;
        file.flush()?;
        Ok(SessionFile { path, header, file, ids: HashSet::new(), leaf: None })
    }

    /// Open an existing session for appending; returns it and its entries.
    pub fn open(path: &Path) -> Result<(Self, Vec<Entry>)> {
        let file = OpenOptions::new().append(true).open(path)?;
        lock(&file, path)?;
        let (header, entries) = read(path)?;
        let ids = entries.iter().map(|e| e.id.clone()).collect();
        let leaf = entries.last().map(|e| e.id.clone());
        Ok((SessionFile { path: path.to_path_buf(), header, file, ids, leaf }, entries))
    }

    fn new_id(&mut self) -> String {
        loop {
            let id = format!("{:08x}", rand::random::<u32>());
            if self.ids.insert(id.clone()) {
                return id;
            }
        }
    }

    pub fn append(&mut self, body: EntryBody) -> Result<Entry> {
        let durable = matches!(body, EntryBody::TurnEnd { .. } | EntryBody::Compaction { .. })
            || matches!(&body, EntryBody::Custom { kind, .. } if matches!(kind.as_str(), "run_result" | "verification" | "task_worktree" | "restore_files"));
        let e = Entry { id: self.new_id(), parent_id: self.leaf.clone(), timestamp: now(), body };
        // One write for the line and its newline: a failure cannot leave a
        // line that the next entry would run into.
        let mut line = serde_json::to_vec(&e)?;
        line.push(b'\n');
        self.file.write_all(&line)?;
        self.file.flush()?;
        if durable {
            self.file.sync_data()?;
        }
        self.leaf = Some(e.id.clone());
        Ok(e)
    }

    /// Move the leaf back, so the next append starts a new branch.
    pub fn set_leaf(&mut self, id: Option<String>) {
        self.leaf = id;
    }
}

fn lock(file: &File, path: &Path) -> Result<()> {
    for attempt in 0..4 {
        match file.try_lock() {
            Ok(()) => return Ok(()),
            Err(std::fs::TryLockError::WouldBlock) if attempt < 3 => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                bail!("session {} is in use by another bp process", path.display())
            }
            Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
        }
    }
    unreachable!()
}

/// Header and entries. A torn last line is skipped.
pub fn read(path: &Path) -> Result<(Header, Vec<Entry>)> {
    let f = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut lines = BufReader::new(f).lines();
    let first = lines.next().context("empty session file")??;
    let header: Header = serde_json::from_str(&first).context("bad session header")?;
    let mut entries = Vec::new();
    for line in lines {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Entry>(&line) {
            Ok(e) => entries.push(e),
            Err(e) => tracing::warn!("skipping unreadable entry in {}: {e}", path.display()),
        }
    }
    Ok((header, entries))
}

pub fn read_header(path: &Path) -> Result<Header> {
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let first = BufReader::new(file).lines().next().context("empty session file")??;
    serde_json::from_str(&first).context("bad session header")
}

/// The branch ending at `leaf` (last entry when `None`), root first.
/// `provider/model` the session last used along `path`: its last switch
/// or its last answer, whichever came later.
pub fn last_model(path: &[&Entry]) -> Option<String> {
    path.iter().rev().find_map(|e| match &e.body {
        EntryBody::ModelChange { provider, model } => Some(format!("{provider}/{model}")),
        EntryBody::Message { message } if message.role == bp_types::Role::Assistant => Some(format!("{}/{}", message.meta.provider.as_deref()?, message.meta.model.as_deref()?)),
        _ => None,
    })
}

/// The system prompt a session started with (or last switched to with a
/// model change), and the day it started: a resume uses it as it was, so
/// the cached prefix holds.
pub fn stored_system(path: &[&Entry]) -> Option<(String, String)> {
    let system = |e: &&&Entry| match &e.body {
        EntryBody::Custom { kind, data } if kind == "system" => Some(data.clone()),
        _ => None,
    };
    let text = path.iter().rev().find_map(|e| system(&e)?["text"].as_str().map(str::to_string))?;
    let date = path.iter().rev().find_map(|e| system(&e)?["date"].as_str().map(str::to_string)).unwrap_or_default();
    Some((text, date))
}

/// The fingerprint of the last request's system prompt and tools.
pub fn last_prefix(path: &[&Entry]) -> Option<u64> {
    path.iter().rev().find_map(|e| match &e.body {
        EntryBody::Custom { kind, data } if kind == "prefix" => data["fp"].as_u64(),
        _ => None,
    })
}

/// The thinking level last set along `path` (`/thinking`).
pub fn last_thinking(path: &[&Entry]) -> Option<String> {
    path.iter().rev().find_map(|e| match &e.body {
        EntryBody::Custom { kind, data } if kind == "thinking" => data["level"].as_str().map(str::to_string),
        _ => None,
    })
}

pub fn branch<'a>(entries: &'a [Entry], leaf: Option<&str>) -> Vec<&'a Entry> {
    let by_id: HashMap<&str, &Entry> = entries.iter().map(|e| (e.id.as_str(), e)).collect();
    let mut cur = match leaf {
        Some(id) => by_id.get(id).copied(),
        None => entries.last(),
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    while let Some(e) = cur {
        if !seen.insert(e.id.as_str()) {
            break;
        }
        out.push(e);
        cur = e.parent_id.as_deref().and_then(|p| by_id.get(p).copied());
    }
    out.reverse();
    out
}

/// What the model sees: the latest compaction's summary, the entries it
/// kept, everything after, with context edits applied.
pub fn build_context(path: &[&Entry]) -> Vec<Message> {
    build_context_with_ids(path).0
}

/// [`build_context`], with the entry id each message came from (`None` for
/// the synthetic summary).
pub fn build_context_with_ids(path: &[&Entry]) -> (Vec<Message>, Vec<Option<String>>) {
    let last_compaction = path.iter().rposition(|e| matches!(e.body, EntryBody::Compaction { .. }));
    let mut edits: HashMap<&str, Option<&Message>> = HashMap::new();
    for e in path {
        if let EntryBody::ContextEdit { target_id, replacement } = &e.body {
            edits.insert(target_id.as_str(), replacement.as_ref());
        }
    }
    let mut out = Vec::new();
    let mut ids: Vec<Option<String>> = Vec::new();
    let push = |e: &Entry, out: &mut Vec<Message>, ids: &mut Vec<Option<String>>| {
        if let EntryBody::Message { message } = &e.body {
            match edits.get(e.id.as_str()) {
                Some(Some(rep)) => {
                    out.push((*rep).clone());
                    ids.push(Some(e.id.clone()));
                }
                Some(None) => {}
                None => {
                    out.push(message.clone());
                    ids.push(Some(e.id.clone()));
                }
            }
        }
    };
    match last_compaction {
        None => path.iter().for_each(|e| push(e, &mut out, &mut ids)),
        Some(ci) => {
            let EntryBody::Compaction { summary, first_kept_id, .. } = &path[ci].body else { unreachable!() };
            out.push(compaction_message(summary));
            ids.push(None);
            if let Some(first) = first_kept_id {
                if let Some(start) = path[..ci].iter().position(|e| &e.id == first) {
                    for e in &path[start..ci] {
                        if !matches!(&e.body, EntryBody::Message { message } if message.role == bp_types::Role::System) {
                            push(e, &mut out, &mut ids);
                        }
                    }
                }
            }
            path[ci + 1..].iter().for_each(|e| push(e, &mut out, &mut ids));
        }
    }
    (out, ids)
}

/// Results for tool calls the history leaves unanswered (bp exited mid
/// tool), so the context stays valid for the model. In order.
pub fn missing_tool_results(msgs: &[Message]) -> Vec<Message> {
    use std::collections::HashSet;
    let answered: HashSet<&str> = msgs.iter().filter_map(|m| m.tool_call_id.as_deref()).collect();
    let mut out = Vec::new();
    // Only the trailing assistant message can be mid-flight; earlier ones
    // were answered before the next request was made.
    if let Some(last) = msgs.iter().rposition(|m| m.role == bp_types::Role::Assistant) {
        for (id, name, _) in msgs[last].tool_calls() {
            if !answered.contains(id) {
                out.push(Message::tool_result(id, name, "Interrupted: bp exited before this tool finished.".into(), true));
            }
        }
    }
    out
}

/// A turn's file change on the branch: trees, files, the session leaf
/// before the turn, and the turn's first entry.
pub struct UndoPoint {
    pub before: String,
    pub after: String,
    pub files: Vec<String>,
    pub leaf_before: Option<String>,
    pub first_entry: String,
}

/// Undo points on `path` since its last compaction, oldest first.
pub fn undo_points(path: &[&Entry]) -> Vec<UndoPoint> {
    let from = path.iter().rposition(|e| matches!(e.body, EntryBody::Compaction { .. })).map(|i| i + 1).unwrap_or(0);
    let mut out = Vec::new();
    let mut leaf_before: Option<String> = path.get(from.wrapping_sub(1)).map(|e| e.id.clone());
    let mut first: Option<String> = None;
    for e in &path[from..] {
        match &e.body {
            EntryBody::Message { .. } if first.is_none() => first = Some(e.id.clone()),
            EntryBody::Snapshot { before_tree, after_tree, files } => {
                if let Some(f) = &first {
                    out.push(UndoPoint { before: before_tree.clone(), after: after_tree.clone(), files: files.clone(), leaf_before: leaf_before.clone(), first_entry: f.clone() });
                }
            }
            EntryBody::Custom { kind, data } if kind == "restore_files" => {
                if let (Some(last), Some(files)) = (out.last_mut(), data["files"].as_array()) {
                    last.files.retain(|p| !files.iter().any(|f| f.as_str() == Some(p)));
                    if last.files.is_empty() { out.pop(); }
                }
            }
            EntryBody::TurnEnd { .. } => {
                leaf_before = Some(e.id.clone());
                first = None;
            }
            _ => {}
        }
    }
    out
}

/// Pending input recorded but never delivered (bp exited with messages
/// still queued), oldest first.
pub fn undelivered_pending(entries: &[Entry]) -> Vec<crate::PendingInput> {
    let done: std::collections::HashSet<&str> = entries
        .iter()
        .filter_map(|e| match &e.body {
            EntryBody::PendingDone { client_id, .. } => Some(client_id.as_str()),
            _ => None,
        })
        .collect();
    entries
        .iter()
        .filter_map(|e| match &e.body {
            EntryBody::PendingAdd { client_id, text, images, .. } if !done.contains(client_id.as_str()) => Some(crate::PendingInput {
                client_id: client_id.clone(), text: text.clone(), images: images.clone(), merged_ids: Vec::new()
            }),
            _ => None,
        })
        .collect()
}

/// The last user message, if nothing answered it.
pub fn unanswered_prompt(msgs: &[Message]) -> Option<&Message> {
    let last = msgs.last()?;
    (last.role == bp_types::Role::User && !last.synthetic).then_some(last)
}

pub fn compaction_message(summary: &str) -> Message {
    Message::user(format!(
        "The conversation history before this point was compacted into the following summary:\n\n<summary>\n{summary}\n</summary>"
    ))
    .synthetic()
}

fn git_branch(cwd: &Path) -> Option<String> {
    let root = crate::config::git_root(cwd)?;
    let dot_git = root.join(".git");
    let git_dir = if dot_git.is_file() {
        let ptr = std::fs::read_to_string(&dot_git).ok()?;
        let rel = ptr.trim().strip_prefix("gitdir:")?.trim();
        let p = Path::new(rel);
        if p.is_absolute() { p.to_path_buf() } else { root.join(p) }
    } else {
        dot_git
    };
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    head.trim().strip_prefix("ref: refs/heads/").map(str::to_string)
}

/// Sessions under `~/.bp/sessions/<cwd>/`, newest first.
pub fn list_for_cwd(cwd: &Path) -> Vec<PathBuf> {
    let wanted = cwd.to_string_lossy();
    let dirs = [sessions_root().join(encode_cwd(cwd)), legacy_cwd_dir(cwd)];
    let mut v: Vec<PathBuf> = dirs
        .into_iter()
        .flat_map(|dir| std::fs::read_dir(dir).into_iter().flatten().flatten())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .filter(|p| read_header(p).is_ok_and(|h| h.cwd == wanted))
        .collect();
    v.sort();
    v.dedup();
    v.reverse();
    v
}

/// Find a session by id, or by an id prefix that only one session has
/// (an ambiguous prefix finds nothing rather than whichever comes first).
pub fn find_by_id(id: &str) -> Option<PathBuf> {
    if id.is_empty() {
        return None;
    }
    let root = sessions_root();
    let mut found = Vec::new();
    for d in std::fs::read_dir(root).ok()?.flatten() {
        for f in std::fs::read_dir(d.path()).into_iter().flatten().flatten() {
            let name = f.file_name().to_string_lossy().into_owned();
            if let Some((_, rest)) = name.split_once('_') {
                let sid = rest.trim_end_matches(".jsonl");
                if sid == id {
                    return Some(f.path());
                }
                if sid.starts_with(id) {
                    found.push(f.path());
                }
            }
        }
    }
    (found.len() == 1).then(|| found.remove(0))
}

/// Tests that point `BP_HOME` somewhere: one at a time, process-wide.
/// Compiled always so other crates' tests can use it.
#[doc(hidden)]
pub mod tests_env {
    pub static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    pub struct Guard(#[allow(dead_code)] std::sync::MutexGuard<'static, ()>);

    impl Drop for Guard {
        fn drop(&mut self) {
            unsafe { std::env::remove_var("BP_HOME") };
        }
    }

    pub fn home(p: &std::path::Path) -> Guard {
        let g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        unsafe { std::env::set_var("BP_HOME", p) };
        Guard(g)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_model_is_the_later_of_a_switch_and_an_answer() {
        let e = |body: EntryBody| Entry { id: "x".into(), parent_id: None, timestamp: "t".into(), body };
        let mut answer = Message::assistant(vec![bp_types::Part::Text { text: "hi".into() }]);
        answer.meta.provider = Some("gateway".into());
        answer.meta.model = Some("deepseek-v4.1-flash".into());
        let a = e(EntryBody::Message { message: answer });
        let switch = e(EntryBody::ModelChange { provider: "work".into(), model: "claude-opus-5-5".into() });
        let user = e(EntryBody::Message { message: Message::user("q") });
        assert_eq!(last_model(&[&a, &switch]).as_deref(), Some("work/claude-opus-5-5"), "switched, no answer yet");
        assert_eq!(last_model(&[&switch, &user, &a]).as_deref(), Some("gateway/deepseek-v4.1-flash"));
        assert_eq!(last_model(&[&user]), None);
    }

    #[test]
    fn a_resume_takes_the_prompt_of_the_last_switch_and_the_day_the_session_started() {
        let e = |data: serde_json::Value| Entry { id: "x".into(), parent_id: None, timestamp: "t".into(), body: EntryBody::Custom { kind: "system".into(), data } };
        let start = e(serde_json::json!({"text": "deepseek's", "date": "Wed Dec 09 2026"}));
        let switch = e(serde_json::json!({"text": "claude's"}));
        assert_eq!(stored_system(&[&start, &switch]), Some(("claude's".into(), "Wed Dec 09 2026".into())));
        assert_eq!(stored_system(&[&start]), Some(("deepseek's".into(), "Wed Dec 09 2026".into())));
        assert_eq!(stored_system(&[]), None);
    }
    use bp_types::Message;

    fn with_home<T>(f: impl FnOnce() -> T) -> T {
        let dir = tempfile::tempdir().unwrap();
        let _g = tests_env::home(dir.path());
        f()
    }

    #[test]
    fn ids_and_prefixes_find_one_session_or_none() {
        with_home(|| {
            let root = sessions_root().join("--p--");
            std::fs::create_dir_all(&root).unwrap();
            for id in ["01a12750-279a-7b56", "01a12750-3012-7c75"] {
                std::fs::write(root.join(format!("t_{id}.jsonl")), "").unwrap();
            }
            assert!(find_by_id("01a12750").is_none(), "ambiguous prefix");
            assert!(find_by_id("01a12750-279").unwrap().ends_with("t_01a12750-279a-7b56.jsonl"));
            assert!(find_by_id("01a12750-3012-7c75").is_some());
            assert!(find_by_id("").is_none());
        });
    }

    #[test]
    fn append_read_and_branch() {
        with_home(|| {
            let cwd = tempfile::tempdir().unwrap();
            let mut s = SessionFile::create(cwd.path(), None).unwrap();
            let a = s.append(EntryBody::Message { message: Message::user("a") }).unwrap();
            let b = s.append(EntryBody::Message { message: Message::user("b") }).unwrap();
            s.set_leaf(Some(a.id.clone()));
            let c = s.append(EntryBody::Message { message: Message::user("c") }).unwrap();
            drop(s);
            let (h, entries) = read(&list_for_cwd(cwd.path())[0]).unwrap();
            assert_eq!(h.version, VERSION);
            assert_eq!(entries.len(), 3);
            let main: Vec<_> = branch(&entries, Some(&b.id)).iter().map(|e| e.id.clone()).collect();
            assert_eq!(main, [a.id.clone(), b.id.clone()]);
            let fork: Vec<_> = branch(&entries, Some(&c.id)).iter().map(|e| e.id.clone()).collect();
            assert_eq!(fork, [a.id, c.id]);
        })
    }

    #[test]
    fn second_writer_is_refused() {
        with_home(|| {
            let cwd = tempfile::tempdir().unwrap();
            let s = SessionFile::create(cwd.path(), None).unwrap();
            let e = SessionFile::open(&s.path).err().unwrap().to_string();
            assert!(e.contains("in use"), "{e}");
        })
    }

    #[test]
    fn compaction_keeps_tail_and_applies_edits() {
        let mk = |id: &str, parent: Option<&str>, body: EntryBody| Entry {
            id: id.into(),
            parent_id: parent.map(Into::into),
            timestamp: String::new(),
            body,
        };
        let msg = |t: &str| EntryBody::Message { message: Message::user(t) };
        let entries = vec![
            mk("1", None, msg("old")),
            mk("2", Some("1"), msg("kept")),
            mk("3", Some("2"), EntryBody::Compaction { summary: "S".into(), first_kept_id: Some("2".into()), tokens_before: 10, tokens_after: 2 }),
            mk("4", Some("3"), msg("new")),
            mk("5", Some("4"), EntryBody::ContextEdit { target_id: "4".into(), replacement: Some(Message::user("NEW")) }),
        ];
        let ctx = build_context(&branch(&entries, None));
        let texts: Vec<_> = ctx.iter().map(Message::text).collect();
        assert!(texts[0].contains("<summary>\nS\n</summary>"));
        assert_eq!(&texts[1..], ["kept", "NEW"]);
    }

    #[test]
    fn recovery_answers_orphan_calls_and_finds_lost_pending() {
        let msgs = vec![
            Message::user("go"),
            Message::assistant(vec![
                bp_types::Part::ToolCall { id: "a".into(), name: "bash".into(), args: serde_json::json!({}) },
                bp_types::Part::ToolCall { id: "b".into(), name: "read".into(), args: serde_json::json!({}) },
            ]),
            Message::tool_result("a", "bash", "ok".into(), false),
        ];
        let fix = missing_tool_results(&msgs);
        assert_eq!(fix.len(), 1);
        assert_eq!(fix[0].tool_call_id.as_deref(), Some("b"));
        assert!(fix[0].is_error);
        let e = |body| Entry { id: "x".into(), parent_id: None, timestamp: String::new(), body };
        let entries = vec![
            e(EntryBody::PendingAdd { client_id: "1".into(), kind: "queued".into(), text: "one".into(), images: vec![] }),
            e(EntryBody::PendingAdd { client_id: "2".into(), kind: "steer".into(), text: "two".into(), images: vec![("x.png".into(), "image/png".into())] }),
            e(EntryBody::PendingDone { client_id: "1".into(), result: "sent".into() }),
        ];
        let pending = undelivered_pending(&entries);
        assert_eq!(pending[0].client_id, "2");
        assert_eq!(pending[0].text, "two");
        assert_eq!(pending[0].images[0].0, "x.png");
    }

    #[test]
    fn ids_look_like_uuids_and_cwd_encoding_does_not_collide() {
        let id = new_session_id();
        assert_eq!(id.len(), 36);
        assert_eq!(&id[14..15], "7");
        assert!(encode_cwd(Path::new("/a/b_c.d")).starts_with("--a-b_c.d---"));
        assert_ne!(encode_cwd(Path::new("/a/b-c")), encode_cwd(Path::new("/a-b/c")));
    }

    #[test]
    fn legacy_collision_is_filtered_by_header_cwd() {
        with_home(|| {
            let root = tempfile::tempdir().unwrap();
            let a = root.path().join("a/b-c");
            let b = root.path().join("a-b/c");
            std::fs::create_dir_all(&a).unwrap();
            std::fs::create_dir_all(&b).unwrap();
            assert_eq!(legacy_cwd_dir(&a), legacy_cwd_dir(&b));
            let sa = SessionFile::create(&a, None).unwrap();
            let sb = SessionFile::create(&b, None).unwrap();
            let (pa, pb) = (sa.path.clone(), sb.path.clone());
            drop((sa, sb));
            let legacy = legacy_cwd_dir(&a);
            std::fs::create_dir_all(&legacy).unwrap();
            let da = legacy.join(pa.file_name().unwrap());
            let db = legacy.join(pb.file_name().unwrap());
            std::fs::rename(pa, &da).unwrap();
            std::fs::rename(pb, &db).unwrap();
            assert_eq!(list_for_cwd(&a), [da]);
            assert_eq!(list_for_cwd(&b), [db]);
        });
    }
}

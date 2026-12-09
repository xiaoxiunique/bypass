//! read, write and edit, with OpenCode's output formats.

use crate::format::Formatter;
use crate::replace;
use async_trait::async_trait;
use bp_core::tool::{arg_bool, arg_opt_str, arg_str, arg_u64};
use bp_core::{Tool, ToolCtx, ToolOutput};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const DEFAULT_READ_LIMIT: usize = 2000;
pub const MAX_LINE_LENGTH: usize = 2000;
pub const MAX_BYTES: usize = 50 * 1024;
pub const MAX_INPUT_BYTES: u64 = 20 * 1024 * 1024;

pub fn resolve(cwd: &Path, p: &str) -> PathBuf {
    let p = p.trim();
    let expanded = if p == "~" {
        dirs_home()
    } else if let Some(rest) = p.strip_prefix("~/") {
        dirs_home().join(rest)
    } else {
        PathBuf::from(p)
    };
    let joined = if expanded.is_absolute() { expanded } else { cwd.join(expanded) };
    normalize(&joined)
}

/// A path as the model sees it: relative to the working directory when it
/// is inside it, the form the file tools take, and shorter to write back.
pub fn shown(cwd: &Path, p: &Path) -> String {
    match p.strip_prefix(cwd) {
        Ok(r) if r.as_os_str().is_empty() => ".".into(),
        Ok(r) => r.display().to_string(),
        Err(_) => p.display().to_string(),
    }
}

fn dirs_home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

/// Lexical `.`/`..` removal; the file may not exist yet.
pub fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

const BINARY_EXT: &[&str] = &[
    "zip", "tar", "gz", "exe", "dll", "so", "class", "jar", "war", "7z", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "odt",
    "ods", "odp", "bin", "dat", "obj", "o", "a", "lib", "wasm", "pyc", "pyo",
];

pub fn is_binary(path: &Path, sample: &[u8]) -> bool {
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        if BINARY_EXT.contains(&ext.to_ascii_lowercase().as_str()) {
            return true;
        }
    }
    if sample.is_empty() {
        return false;
    }
    let mut non_printable = 0;
    for &b in sample {
        if b == 0 {
            return true;
        }
        if b < 9 || (b > 13 && b < 32) {
            non_printable += 1;
        }
    }
    non_printable as f64 / sample.len() as f64 > 0.3
}

pub fn sniff_image(sample: &[u8]) -> Option<&'static str> {
    if sample.starts_with(&[0x89, b'P', b'N', b'G']) {
        Some("image/png")
    } else if sample.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if sample.starts_with(b"GIF8") {
        Some("image/gif")
    } else if sample.len() >= 12 && &sample[..4] == b"RIFF" && &sample[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// Instruction files already shown to the model, shared by the session.
#[derive(Default)]
pub struct Seen {
    pub files: Mutex<HashSet<PathBuf>>,
}

pub struct ReadTool {
    pub seen: Arc<Seen>,
}

fn lines_of(text: &str) -> Vec<&str> {
    // Like a line splitter: a final newline does not start an empty line,
    // and \r\n is one break.
    let mut v: Vec<&str> = text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect();
    if text.ends_with('\n') {
        v.pop();
    }
    v
}

/// The nested AGENTS.md / CLAUDE.md between `file`'s directory and the
/// project root, not shown yet.
fn nested_instructions(file: &Path, cwd: &Path, seen: &Seen) -> Vec<(PathBuf, String)> {
    let root = bp_core::config::git_root(cwd).unwrap_or_else(|| cwd.to_path_buf());
    let mut out = Vec::new();
    let mut d = file.parent();
    while let Some(dir) = d {
        if dir == root || !dir.starts_with(&root) {
            break;
        }
        for name in ["AGENTS.md", "CLAUDE.md", "CONTEXT.md"] {
            let p = dir.join(name);
            if p.is_file() {
                let mut s = seen.files.lock().unwrap();
                if s.insert(p.clone()) {
                    if let Ok(t) = std::fs::read_to_string(&p) {
                        out.push((p, t));
                    }
                }
                break;
            }
        }
        d = dir.parent();
    }
    out
}

#[async_trait]
impl Tool for ReadTool {
    fn name(&self) -> &str {
        "read"
    }
    fn description(&self) -> String {
        include_str!("../desc/read.txt").to_string()
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "filePath": {"type": "string", "description": "Path to the file or directory to read, relative to the working directory or absolute"},
                "offset": {"type": "integer", "description": "The line number to start reading from (1-indexed)"},
                "limit": {"type": "integer", "description": "The maximum number of lines to read (defaults to 2000)"}
            },
            "required": ["filePath"]
        })
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    async fn execute(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let path = match arg_str(&args, "filePath") {
            Ok(p) => resolve(&ctx.cwd, p),
            Err(e) => return ToolOutput::err(e),
        };
        let limit = arg_u64(&args, "limit").map(|v| v as usize).filter(|v| *v > 0).unwrap_or(DEFAULT_READ_LIMIT);
        let offset = arg_u64(&args, "offset").map(|v| v as usize).filter(|v| *v > 0).unwrap_or(1);
        let meta = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(_) => return ToolOutput::err(miss(&ctx.cwd, &path)),
        };
        let shown = shown(&ctx.cwd, &path);
        if meta.is_dir() {
            let mut items: Vec<String> = match std::fs::read_dir(&path) {
                Ok(rd) => rd
                    .flatten()
                    .map(|e| {
                        let name = e.file_name().to_string_lossy().into_owned();
                        let is_dir = e.path().is_dir();
                        if is_dir { name + "/" } else { name }
                    })
                    .collect(),
                Err(e) => return ToolOutput::err(format!("Cannot read directory {shown}: {e}")),
            };
            items.sort_by_key(|a| a.to_lowercase());
            let start = offset - 1;
            let sliced: Vec<&String> = items.iter().skip(start).take(limit).collect();
            let truncated = start + sliced.len() < items.len();
            let tail = if truncated {
                format!(
                    "\n(Showing {} of {} entries. Use 'offset' parameter to read beyond entry {})",
                    sliced.len(),
                    items.len(),
                    offset + sliced.len()
                )
            } else {
                format!("\n({} entries)", items.len())
            };
            let body = sliced.iter().map(|s| s.as_str()).collect::<Vec<_>>().join("\n");
            let mut out = ToolOutput::ok(format!("<path>{shown}</path>\n<type>directory</type>\n<entries>\n{body}\n{tail}\n</entries>"));
            out.truncated = true;
            return out;
        }
        if !meta.is_file() {
            return ToolOutput::err(format!("Cannot read {shown}: not a regular file"));
        }
        if meta.len() > MAX_INPUT_BYTES {
            return ToolOutput::err(format!(
                "Cannot read {shown}: file is {} MB; the read tool limit is {} MB. Use bash with a bounded command such as tail, sed, or dd.",
                meta.len().div_ceil(1024 * 1024),
                MAX_INPUT_BYTES / 1024 / 1024
            ));
        }
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) => return ToolOutput::err(format!("Cannot read {shown}: {e}")),
        };
        let sample = &bytes[..bytes.len().min(4096)];
        if let Some(mime) = sniff_image(sample) {
            let mut out = ToolOutput::ok("Image read successfully");
            out.images.push((shown, mime.to_string()));
            out.truncated = true;
            return out;
        }
        if sample.starts_with(b"%PDF-") {
            return ToolOutput::err(format!("Cannot read PDF file: {shown} (PDF attachments are not supported by this model)"));
        }
        if is_binary(&path, sample) {
            return ToolOutput::err(format!("Cannot read binary file: {shown}"));
        }
        let text = String::from_utf8_lossy(&bytes);
        let all = lines_of(&text);
        let count = all.len();
        if count < offset && !(count == 0 && offset == 1) {
            return ToolOutput::err(format!("Offset {offset} is out of range for this file ({count} lines)"));
        }
        let mut raw: Vec<String> = Vec::new();
        let mut used = 0usize;
        let mut cut = false;
        let mut more = false;
        for l in all.iter().skip(offset - 1) {
            if raw.len() >= limit {
                more = true;
                break;
            }
            let line = if l.chars().count() > MAX_LINE_LENGTH {
                format!("{}... (line truncated to {MAX_LINE_LENGTH} chars)", l.chars().take(MAX_LINE_LENGTH).collect::<String>())
            } else {
                l.to_string()
            };
            let size = line.len() + usize::from(!raw.is_empty());
            if used + size > MAX_BYTES {
                cut = true;
                more = true;
                break;
            }
            used += size;
            raw.push(line);
        }
        let mut out = format!("<path>{shown}</path>\n<type>file</type>\n<content>\n");
        out.push_str(&raw.iter().enumerate().map(|(i, l)| format!("{}: {l}", i + offset)).collect::<Vec<_>>().join("\n"));
        let last = (offset + raw.len()).saturating_sub(1);
        let next = last + 1;
        if cut {
            out.push_str(&format!("\n\n(Output capped at 50 KB. Showing lines {offset}-{last}. Use offset={next} to continue.)"));
        } else if more {
            out.push_str(&format!("\n\n(Showing lines {offset}-{last} of {count}. Use offset={next} to continue.)"));
        } else {
            out.push_str(&format!("\n\n(End of file - total {count} lines)"));
        }
        out.push_str("\n</content>");
        let loaded = nested_instructions(&path, &ctx.cwd, &self.seen);
        if !loaded.is_empty() {
            let body = loaded
                .iter()
                .map(|(p, t)| format!("Instructions from: {}\n{}", p.display(), t))
                .collect::<Vec<_>>()
                .join("\n\n");
            out.push_str(&format!("\n\n<system-reminder>\n{body}\n</system-reminder>"));
        }
        let mut o = ToolOutput::ok(out);
        o.truncated = true;
        o.metadata = json!({"path": shown, "lines": raw.len(), "truncated": more || cut});
        o
    }
}

fn miss(cwd: &Path, path: &Path) -> String {
    let at = shown(cwd, path);
    let dir = path.parent().unwrap_or(Path::new("/"));
    let base = path.file_name().map(|b| b.to_string_lossy().to_lowercase()).unwrap_or_default();
    let mut items: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| {
            let l = n.to_lowercase();
            !base.is_empty() && (l.contains(&base) || base.contains(&l))
        })
        .collect();
    items.sort();
    if items.is_empty() {
        // Fall back to fuzzy matching on names in the directory.
        items = crate::fuzzy::best_names(dir, &base, 3);
    }
    if items.is_empty() {
        format!("File not found: {at}")
    } else {
        let list: Vec<String> = items.iter().take(3).map(|n| shown(cwd, &dir.join(n))).collect();
        format!("File not found: {at}\n\nDid you mean one of these?\n{}", list.join("\n"))
    }
}

/// One lock per file, shared by write and edit.
#[derive(Default)]
pub struct FileLocks {
    locks: Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>,
}

impl FileLocks {
    pub fn get(&self, p: &Path) -> Arc<tokio::sync::Mutex<()>> {
        self.locks.lock().unwrap().entry(p.to_path_buf()).or_default().clone()
    }
}

/// Hook for post-write diagnostics (the LSP layer).
#[async_trait]
pub trait Diagnostics: Send + Sync {
    /// ERROR diagnostics for `file`, formatted, if any.
    async fn after_write(&self, file: &Path) -> Option<String>;
    /// ERROR diagnostics in other files after a write, formatted.
    async fn others(&self, _file: &Path) -> Option<String> {
        None
    }
}

pub struct WriteTool {
    pub locks: Arc<FileLocks>,
    pub diagnostics: Option<Arc<dyn Diagnostics>>,
    pub formatter: Option<Arc<Formatter>>,
}

#[async_trait]
impl Tool for WriteTool {
    fn name(&self) -> &str {
        "write"
    }
    fn description(&self) -> String {
        include_str!("../desc/write.txt").to_string()
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "content": {"type": "string", "description": "The content to write to the file"},
                "filePath": {"type": "string", "description": "Path to the file to write, relative to the working directory or absolute"}
            },
            "required": ["content", "filePath"]
        })
    }
    async fn execute(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let path = match arg_str(&args, "filePath") {
            Ok(p) => resolve(&ctx.cwd, p),
            Err(e) => return ToolOutput::err(e),
        };
        let content = match arg_str(&args, "content") {
            Ok(c) => c.to_string(),
            Err(e) => return ToolOutput::err(e),
        };
        if path.is_dir() {
            return ToolOutput::err(format!("Path is a directory, not a file: {}", path.display()));
        }
        let lock = self.locks.get(&path);
        let _g = lock.lock().await;
        let existed = path.exists();
        let old = if existed { std::fs::read_to_string(&path).unwrap_or_default() } else { String::new() };
        if let Some(parent) = path.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                return ToolOutput::err(format!("Cannot create {}: {e}", parent.display()));
            }
        }
        if let Err(e) = std::fs::write(&path, content.as_bytes()) {
            return ToolOutput::err(format!("Cannot write {}: {e}", path.display()));
        }
        let formatted = match &self.formatter {
            Some(f) => f.file(&path, existed.then_some(old.as_str())).await,
            None => None,
        };
        let mut out = "Wrote file successfully.".to_string();
        if let Some(d) = &self.diagnostics {
            if let Some(block) = d.after_write(&path).await {
                out.push_str(&format!("\n\nLSP errors detected in this file, please fix:\n{block}"));
            }
            if let Some(block) = d.others(&path).await {
                out.push_str(&format!("\n\nLSP errors detected in other files:\n{block}"));
            }
        }
        let mut o = ToolOutput::ok(out);
        let new = if formatted.is_some() { std::fs::read_to_string(&path).unwrap_or(content) } else { content };
        o.metadata = json!({"path": path, "created": !existed, "formatted": formatted, "diff": crate::diff::diff(&old, &new, 3)});
        o
    }
}

pub struct EditTool {
    pub locks: Arc<FileLocks>,
    pub diagnostics: Option<Arc<dyn Diagnostics>>,
    pub formatter: Option<Arc<Formatter>>,
}

fn split_bom(s: &str) -> (bool, &str) {
    match s.strip_prefix('\u{feff}') {
        Some(rest) => (true, rest),
        None => (false, s),
    }
}

#[async_trait]
impl Tool for EditTool {
    fn name(&self) -> &str {
        "edit"
    }
    fn description(&self) -> String {
        include_str!("../desc/edit.txt").to_string()
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "filePath": {"type": "string", "description": "Path to the file to modify, relative to the working directory or absolute"},
                "oldString": {"type": "string", "description": "The text to replace"},
                "newString": {"type": "string", "description": "The text to replace it with (must be different from oldString)"},
                "replaceAll": {"type": "boolean", "description": "Replace all occurrences of oldString (default false)"}
            },
            "required": ["filePath", "oldString", "newString"]
        })
    }
    async fn execute(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let path = match arg_str(&args, "filePath") {
            Ok(p) => resolve(&ctx.cwd, p),
            Err(e) => return ToolOutput::err(e),
        };
        let old = arg_opt_str(&args, "oldString").unwrap_or("");
        let new = arg_opt_str(&args, "newString").unwrap_or("");
        let all = arg_bool(&args, "replaceAll").unwrap_or(false);
        if old == new {
            return ToolOutput::err(replace::ERR_IDENTICAL);
        }
        let lock = self.locks.get(&path);
        let _g = lock.lock().await;
        let (before, after) = if old.is_empty() {
            if path.exists() {
                return ToolOutput::err(replace::ERR_EMPTY_OLD);
            }
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Err(e) = std::fs::write(&path, new) {
                return ToolOutput::err(format!("Cannot write {}: {e}", path.display()));
            }
            (String::new(), new.to_string())
        } else {
            let meta = match std::fs::metadata(&path) {
                Ok(m) => m,
                Err(_) => return ToolOutput::err(format!("File {} not found", path.display())),
            };
            if meta.is_dir() {
                return ToolOutput::err(format!("Path is a directory, not a file: {}", path.display()));
            }
            if meta.len() > MAX_INPUT_BYTES {
                return ToolOutput::err(format!(
                    "File {} is too large to edit ({} bytes > {} byte limit)",
                    path.display(),
                    meta.len(),
                    MAX_INPUT_BYTES
                ));
            }
            let raw = match std::fs::read_to_string(&path) {
                Ok(t) => t,
                Err(e) => return ToolOutput::err(format!("Cannot read {}: {e}", path.display())),
            };
            let (bom, text) = split_bom(&raw);
            let crlf = text.contains("\r\n");
            let conv = |s: &str, use_crlf: bool| {
                let n = s.replace("\r\n", "\n");
                if use_crlf { n.replace('\n', "\r\n") } else { n }
            };
            let replaced = match replace::replace(text, &conv(old, crlf), &conv(new, crlf), all) {
                Ok(r) => r,
                Err(e) if crlf => match replace::replace(text, &conv(old, false), &conv(new, false), all) {
                    Ok(r) => r,
                    Err(_) => return ToolOutput::err(e),
                },
                Err(e) => return ToolOutput::err(e),
            };
            let (new_bom, body) = split_bom(&replaced);
            let mut final_text = String::with_capacity(body.len() + 3);
            if bom || new_bom {
                final_text.push('\u{feff}');
            }
            final_text.push_str(body);
            if let Err(e) = std::fs::write(&path, final_text.as_bytes()) {
                return ToolOutput::err(format!("Cannot write {}: {e}", path.display()));
            }
            (text.to_string(), body.to_string())
        };
        let mut after = after;
        let formatted = match &self.formatter {
            Some(f) => f.file(&path, Some(&before)).await,
            None => None,
        };
        if formatted.is_some() {
            if let Ok(t) = std::fs::read_to_string(&path) {
                after = split_bom(&t).1.to_string();
            }
        }
        let mut out = "Edit applied successfully.".to_string();
        if let Some(d) = &self.diagnostics {
            if let Some(block) = d.after_write(&path).await {
                out.push_str(&format!("\n\nLSP errors detected in this file, please fix:\n{block}"));
            }
        }
        let (add, del) = line_delta(&before, &after);
        let mut o = ToolOutput::ok(out);
        o.metadata = json!({"path": path, "additions": add, "deletions": del, "formatted": formatted, "diff": crate::diff::diff(&before, &after, 3)});
        o
    }
}

/// Rough added/removed line counts for UIs.
fn line_delta(a: &str, b: &str) -> (usize, usize) {
    let al: Vec<&str> = a.lines().collect();
    let bl: Vec<&str> = b.lines().collect();
    let prefix = al.iter().zip(&bl).take_while(|(x, y)| x == y).count();
    let suffix = al[prefix..].iter().rev().zip(bl[prefix..].iter().rev()).take_while(|(x, y)| x == y).count();
    (bl.len() - prefix - suffix, al.len() - prefix - suffix)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bp_core::tool::RunEnv;
    use tokio_util::sync::CancellationToken;

    fn ctx(dir: &Path) -> ToolCtx {
        ToolCtx {
            cwd: dir.to_path_buf(),
            session_id: "s".into(),
            call_id: "c".into(),
            cancel: CancellationToken::new(),
            steered: Default::default(),
            env: Arc::new(RunEnv::default()),
        }
    }

    #[tokio::test]
    async fn read_formats_like_opencode() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("a.txt"), "one\ntwo\nthree\n").unwrap();
        let t = ReadTool { seen: Default::default() };
        let o = t.execute(json!({"filePath": "a.txt"}), &ctx(d.path())).await;
        assert_eq!(o.text, "<path>a.txt</path>\n<type>file</type>\n<content>\n1: one\n2: two\n3: three\n\n(End of file - total 3 lines)\n</content>");
        let o = t.execute(json!({"filePath": "a.txt", "offset": 2, "limit": 1}), &ctx(d.path())).await;
        assert!(o.text.contains("\n2: two\n\n(Showing lines 2-2 of 3. Use offset=3 to continue.)"), "{}", o.text);
        let o = t.execute(json!({"filePath": "a.txt", "offset": 9}), &ctx(d.path())).await;
        assert_eq!(o.text, "Offset 9 is out of range for this file (3 lines)");
    }

    #[tokio::test]
    async fn read_suggests_similar_names_and_lists_dirs() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("session_manager.rs"), "").unwrap();
        std::fs::create_dir(d.path().join("sub")).unwrap();
        let t = ReadTool { seen: Default::default() };
        let o = t.execute(json!({"filePath": "session.rs"}), &ctx(d.path())).await;
        assert!(o.is_error);
        assert!(o.text.contains("Did you mean one of these?"), "{}", o.text);
        let o = t.execute(json!({"filePath": "."}), &ctx(d.path())).await;
        assert!(o.text.contains("<entries>\nsession_manager.rs\nsub/\n\n(2 entries)\n</entries>"), "{}", o.text);
    }

    #[tokio::test]
    async fn read_rejects_binary_and_returns_images() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("b.dat"), [0u8, 1, 2]).unwrap();
        std::fs::write(d.path().join("i.png"), [0x89, b'P', b'N', b'G', 0, 0]).unwrap();
        let t = ReadTool { seen: Default::default() };
        assert!(t.execute(json!({"filePath": "b.dat"}), &ctx(d.path())).await.text.starts_with("Cannot read binary file"));
        let o = t.execute(json!({"filePath": "i.png"}), &ctx(d.path())).await;
        assert_eq!(o.text, "Image read successfully");
        assert_eq!(o.images[0].1, "image/png");
    }

    #[tokio::test]
    async fn read_rejects_an_oversized_file_without_loading_it() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("huge.log");
        let f = std::fs::File::create(&p).unwrap();
        f.set_len(MAX_INPUT_BYTES + 1).unwrap();
        let t = ReadTool { seen: Default::default() };
        let o = t.execute(json!({"filePath": p}), &ctx(d.path())).await;
        assert!(o.is_error && o.text.contains("read tool limit"), "{}", o.text);
    }

    #[tokio::test]
    async fn edit_preserves_crlf_and_bom() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("w.txt");
        std::fs::write(&p, "\u{feff}a\r\nb\r\nc\r\n").unwrap();
        let t = EditTool { locks: Default::default(), diagnostics: None, formatter: None };
        let o = t.execute(json!({"filePath": "w.txt", "oldString": "a\nb", "newString": "x\ny"}), &ctx(d.path())).await;
        assert_eq!(o.text, "Edit applied successfully.");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "\u{feff}x\r\ny\r\nc\r\n");
    }

    #[tokio::test]
    async fn edit_creates_with_empty_old_and_refuses_on_existing() {
        let d = tempfile::tempdir().unwrap();
        let t = EditTool { locks: Default::default(), diagnostics: None, formatter: None };
        let o = t.execute(json!({"filePath": "n/new.txt", "oldString": "", "newString": "hi"}), &ctx(d.path())).await;
        assert!(!o.is_error);
        let o = t.execute(json!({"filePath": "n/new.txt", "oldString": "", "newString": "x"}), &ctx(d.path())).await;
        assert_eq!(o.text, replace::ERR_EMPTY_OLD);
        let o = t.execute(json!({"filePath": "missing.txt", "oldString": "a", "newString": "b"}), &ctx(d.path())).await;
        assert!(o.text.starts_with("File ") && o.text.ends_with(" not found"));
    }

    #[tokio::test]
    async fn concurrent_edits_to_one_file_both_land() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("c.txt"), "alpha\nbeta\n").unwrap();
        let t = Arc::new(EditTool { locks: Default::default(), diagnostics: None, formatter: None });
        let c = ctx(d.path());
        let (a, b) = tokio::join!(
            t.execute(json!({"filePath": "c.txt", "oldString": "alpha", "newString": "ALPHA"}), &c),
            t.execute(json!({"filePath": "c.txt", "oldString": "beta", "newString": "BETA"}), &c)
        );
        assert!(!a.is_error && !b.is_error);
        assert_eq!(std::fs::read_to_string(d.path().join("c.txt")).unwrap(), "ALPHA\nBETA\n");
    }

    #[tokio::test]
    async fn edit_formats_the_file_and_reports_it() {
        if crate::lsp::which("gofmt").is_none() {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("a.go");
        std::fs::write(&f, "package a\n\nfunc F() {}\n").unwrap();
        let t = EditTool { locks: Default::default(), diagnostics: None, formatter: Some(Arc::new(Formatter)) };
        let args = json!({"filePath": f, "oldString": "func F() {}", "newString": "func F( ) int {  return 1 }"});
        let out = t.execute(args, &ctx(d.path())).await;
        assert!(!out.is_error, "{}", out.text);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "package a\n\nfunc F() int { return 1 }\n");
        assert_eq!(out.metadata["formatted"], "gofmt");
    }
}

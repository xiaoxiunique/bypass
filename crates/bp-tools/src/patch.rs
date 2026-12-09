//! `apply_patch`, as in Codex: GPT models (trained on it) edit files with
//! one patch envelope instead of `edit`/`write`:
//!
//! ```text
//! *** Begin Patch
//! *** Add File: path        (+ lines: the contents)
//! *** Delete File: path
//! *** Update File: path
//! *** Move to: new/path     (optional)
//! @@ fn some_function       (optional context to seek first)
//!  context
//! -removed
//! +added
//! *** End of File           (optional: the hunk is at the end)
//! *** End Patch
//! ```
//!
//! Hunks are found as Codex finds them: in order, from where the previous
//! one ended, matching exactly, then ignoring trailing whitespace, then
//! surrounding whitespace, then with typographic punctuation made plain.
//! Every file's new contents are worked out before anything is written:
//! a hunk that does not apply leaves all files as they were.

use crate::fs_tools::{resolve, Diagnostics, FileLocks};
use async_trait::async_trait;
use bp_core::{Tool, ToolCtx, ToolOutput};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq)]
pub struct Chunk {
    /// The `@@` lines' text: lines to find, in order, before the hunk
    /// (`@@ class A` then `@@ def f():`).
    pub context: Vec<String>,
    pub old: Vec<String>,
    pub new: Vec<String>,
    /// `*** End of File`: the hunk ends the file.
    pub eof: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Hunk {
    Add { path: String, contents: String },
    Delete { path: String },
    Update { path: String, move_to: Option<String>, chunks: Vec<Chunk> },
}

/// The patch's file operations. A shell heredoc around the envelope
/// (`apply_patch <<'EOF'` … `EOF`) is tolerated.
/// The files a patch touches (added, updated, deleted, moved to), for the
/// hooks that let a patch through only inside some folder.
pub fn touched_paths(input: &str) -> Vec<&str> {
    let mut paths = Vec::new();
    for line in input.lines() {
        for prefix in ["*** Add File: ", "*** Update File: ", "*** Delete File: ", "*** Move to: "] {
            if let Some(path) = line.strip_prefix(prefix) {
                paths.push(path.trim());
            }
        }
    }
    paths
}

pub fn parse(input: &str) -> Result<Vec<Hunk>, String> {
    let lines: Vec<&str> = input.lines().collect();
    let begin = lines.iter().position(|l| l.trim() == "*** Begin Patch").ok_or("The patch must start with '*** Begin Patch'")?;
    let end = lines.iter().rposition(|l| l.trim() == "*** End Patch").ok_or("The patch must end with '*** End Patch'")?;
    if end <= begin {
        return Err("'*** End Patch' comes before '*** Begin Patch'".into());
    }
    let body = &lines[begin + 1..end];
    let mut hunks = Vec::new();
    let mut i = 0;
    while i < body.len() {
        let line = body[i].trim_end();
        if line.trim().is_empty() {
            i += 1;
            continue;
        }
        if let Some(path) = line.strip_prefix("*** Add File: ") {
            i += 1;
            let mut contents = String::new();
            while i < body.len() && !body[i].starts_with("*** ") {
                let l = body[i].strip_prefix('+').ok_or_else(|| format!("In '*** Add File: {path}', every line must start with '+': '{}'", body[i]))?;
                contents.push_str(l);
                contents.push('\n');
                i += 1;
            }
            hunks.push(Hunk::Add { path: path.trim().to_string(), contents });
        } else if let Some(path) = line.strip_prefix("*** Delete File: ") {
            hunks.push(Hunk::Delete { path: path.trim().to_string() });
            i += 1;
        } else if let Some(path) = line.strip_prefix("*** Update File: ") {
            i += 1;
            let mut move_to = None;
            if let Some(to) = body.get(i).and_then(|l| l.trim_end().strip_prefix("*** Move to: ")) {
                move_to = Some(to.trim().to_string());
                i += 1;
            }
            let mut chunks: Vec<Chunk> = Vec::new();
            while i < body.len() {
                let l = body[i];
                if l.starts_with("*** ") && l.trim_end() != "*** End of File" {
                    break;
                }
                if let Some(rest) = l.strip_prefix("@@") {
                    let ctx = rest.trim();
                    // `@@` lines in a row narrow one hunk's place.
                    let open = chunks.last_mut().filter(|c| c.old.is_empty() && c.new.is_empty());
                    let c = match open {
                        Some(c) => c,
                        None => {
                            chunks.push(Chunk { context: Vec::new(), old: Vec::new(), new: Vec::new(), eof: false });
                            chunks.last_mut().expect("just pushed")
                        }
                    };
                    if !ctx.is_empty() {
                        c.context.push(ctx.to_string());
                    }
                    i += 1;
                    continue;
                }
                // The first hunk may start without `@@`.
                if chunks.is_empty() {
                    chunks.push(Chunk { context: Vec::new(), old: Vec::new(), new: Vec::new(), eof: false });
                }
                let c = chunks.last_mut().expect("a chunk");
                if l.trim_end() == "*** End of File" {
                    c.eof = true;
                } else if let Some(t) = l.strip_prefix('+') {
                    c.new.push(t.to_string());
                } else if let Some(t) = l.strip_prefix('-') {
                    c.old.push(t.to_string());
                } else if let Some(t) = l.strip_prefix(' ') {
                    c.old.push(t.to_string());
                    c.new.push(t.to_string());
                } else if l.is_empty() {
                    c.old.push(String::new());
                    c.new.push(String::new());
                } else {
                    return Err(format!("In '*** Update File: {path}', a line must start with ' ', '+', '-' or '@@': '{l}'"));
                }
                i += 1;
            }
            chunks.retain(|c| !c.old.is_empty() || !c.new.is_empty());
            if chunks.is_empty() && move_to.is_none() {
                return Err(format!("'*** Update File: {path}' has no changes"));
            }
            hunks.push(Hunk::Update { path: path.trim().to_string(), move_to, chunks });
        } else {
            return Err(format!("Expected '*** Add File:', '*** Delete File:' or '*** Update File:', got: '{line}'"));
        }
    }
    if hunks.is_empty() {
        return Err("The patch changes no file".into());
    }
    Ok(hunks)
}

/// Typographic punctuation made plain, for the last matching pass.
fn plain(s: &str) -> String {
    s.trim()
        .chars()
        .map(|c| match c {
            '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
            '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
            '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => '"',
            '\u{00A0}' | '\u{2002}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
            c => c,
        })
        .collect()
}

/// One way two lines may count as the same.
type LineMatch = fn(&str, &str) -> bool;

/// Where `pattern` occurs in `lines`, from `start` (or, for an end-of-file
/// hunk, at the end first), each pass looser than the last.
fn seek(lines: &[String], pattern: &[String], start: usize, eof: bool) -> Option<usize> {
    if pattern.is_empty() {
        return Some(start);
    }
    if pattern.len() > lines.len() {
        return None;
    }
    let last = lines.len() - pattern.len();
    if start > last {
        return None;
    }
    let from = if eof { last } else { start };
    let passes: [LineMatch; 4] = [|a, b| a == b, |a, b| a.trim_end() == b.trim_end(), |a, b| a.trim() == b.trim(), |a, b| plain(a) == plain(b)];
    for eq in passes {
        for i in from..=last {
            if lines[i..i + pattern.len()].iter().zip(pattern).all(|(a, b)| eq(a, b)) {
                return Some(i);
            }
        }
        // An end-of-file hunk not at the end: anywhere at or after `start`.
        if eof && start < last {
            for i in start..last {
                if lines[i..i + pattern.len()].iter().zip(pattern).all(|(a, b)| eq(a, b)) {
                    return Some(i);
                }
            }
        }
    }
    None
}

/// `original` with `chunks` applied; the result ends with a newline.
pub fn apply_chunks(original: &str, chunks: &[Chunk], path: &str) -> Result<String, String> {
    let mut lines: Vec<String> = original.split('\n').map(str::to_string).collect();
    if lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    let mut at = 0;
    let mut edits: Vec<(usize, usize, Vec<String>)> = Vec::new();
    for c in chunks {
        for ctx in &c.context {
            match seek(&lines, std::slice::from_ref(ctx), at, false) {
                Some(i) => at = i + 1,
                None => return Err(format!("Failed to find context '{ctx}' in {path}")),
            }
        }
        if c.old.is_empty() {
            edits.push((lines.len(), 0, c.new.clone()));
            continue;
        }
        let (mut old, mut new) = (c.old.as_slice(), c.new.as_slice());
        let mut found = seek(&lines, old, at, c.eof);
        // A trailing empty line stands for the file's final newline.
        if found.is_none() && old.len() > 1 && old.last().is_some_and(|l| l.is_empty()) {
            old = &old[..old.len() - 1];
            if new.last().is_some_and(|l| l.is_empty()) {
                new = &new[..new.len() - 1];
            }
            found = seek(&lines, old, at, c.eof);
        }
        let i = found.ok_or_else(|| format!("Failed to find expected lines in {path}:\n{}", c.old.join("\n")))?;
        edits.push((i, old.len(), new.to_vec()));
        at = i + old.len();
    }
    edits.sort_by_key(|a| a.0);
    for w in edits.windows(2) {
        if w[0].0 + w[0].1 > w[1].0 {
            return Err(format!("Overlapping patch chunks in {path}"));
        }
    }
    for (i, n, new) in edits.into_iter().rev() {
        lines.splice(i..i + n, new);
    }
    let mut out = lines.join("\n");
    out.push('\n');
    Ok(out)
}

pub struct ApplyPatchTool {
    pub locks: Arc<FileLocks>,
    pub diagnostics: Option<Arc<dyn Diagnostics>>,
    pub formatter: Option<Arc<crate::format::Formatter>>,
}

/// One file's change, worked out before anything is written.
struct Change {
    kind: &'static str,
    path: PathBuf,
    /// Where it ends up (a move), else `path`.
    dest: PathBuf,
    before: String,
    /// `None`: deleted.
    after: Option<String>,
}

#[async_trait]
impl Tool for ApplyPatchTool {
    fn name(&self) -> &str {
        "apply_patch"
    }
    fn description(&self) -> String {
        include_str!("../desc/apply_patch.txt").to_string()
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {"input": {"type": "string", "description": "The entire contents of the apply_patch command"}},
            "required": ["input"]
        })
    }
    async fn execute(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let Some(input) = args.get("input").or_else(|| args.get("patch")).and_then(Value::as_str) else {
            return ToolOutput::err("`input` must hold the patch, from '*** Begin Patch' to '*** End Patch'");
        };
        let hunks = match parse(input) {
            Ok(h) => h,
            Err(e) => return ToolOutput::err(format!("Invalid patch: {e}")),
        };
        let mut paths: Vec<PathBuf> = hunks
            .iter()
            .flat_map(|h| match h {
                Hunk::Add { path, .. } | Hunk::Delete { path } => vec![resolve(&ctx.cwd, path)],
                Hunk::Update { path, move_to, .. } => std::iter::once(resolve(&ctx.cwd, path)).chain(move_to.iter().map(|m| resolve(&ctx.cwd, m))).collect(),
            })
            .collect();
        paths.sort();
        paths.dedup();
        // Locks in path order: no two patches wait on each other.
        let locks: Vec<_> = paths.iter().map(|p| self.locks.get(p)).collect();
        let mut guards = Vec::new();
        for l in &locks {
            guards.push(l.lock().await);
        }
        let read = |p: &PathBuf| std::fs::read_to_string(p).map_err(|e| format!("Cannot read {}: {e}", p.display()));
        let mut changes = Vec::new();
        for h in &hunks {
            let c = match h {
                Hunk::Add { path, contents } => {
                    let p = resolve(&ctx.cwd, path);
                    if p.exists() {
                        return ToolOutput::err(format!("Cannot add {path}: it exists already; update it instead"));
                    }
                    Change { kind: "add", dest: p.clone(), path: p, before: String::new(), after: Some(contents.clone()) }
                }
                Hunk::Delete { path } => {
                    let p = resolve(&ctx.cwd, path);
                    match read(&p) {
                        Ok(before) => Change { kind: "delete", dest: p.clone(), path: p, before, after: None },
                        Err(e) => return ToolOutput::err(e),
                    }
                }
                Hunk::Update { path, move_to, chunks } => {
                    let p = resolve(&ctx.cwd, path);
                    let raw = match read(&p) {
                        Ok(t) => t,
                        Err(e) => return ToolOutput::err(e),
                    };
                    let crlf = raw.contains("\r\n");
                    let bom = raw.starts_with('\u{feff}');
                    let text = raw.trim_start_matches('\u{feff}').replace("\r\n", "\n");
                    let mut after = match apply_chunks(&text, chunks, path) {
                        Ok(t) => t,
                        Err(e) => return ToolOutput::err(format!("{e}\n\nNo file was changed. Read the file again and make the patch's context match it exactly.")),
                    };
                    if crlf {
                        after = after.replace('\n', "\r\n");
                    }
                    if bom {
                        after.insert(0, '\u{feff}');
                    }
                    let dest = move_to.as_ref().map(|m| resolve(&ctx.cwd, m)).unwrap_or_else(|| p.clone());
                    Change { kind: if dest != p { "move" } else { "update" }, path: p, dest, before: text, after: Some(after) }
                }
            };
            changes.push(c);
        }
        // Everything worked out: now write.
        for c in &changes {
            let r = match &c.after {
                None => std::fs::remove_file(&c.path),
                Some(t) => {
                    if let Some(dir) = c.dest.parent() {
                        let _ = std::fs::create_dir_all(dir);
                    }
                    std::fs::write(&c.dest, t).and_then(|_| if c.dest != c.path { std::fs::remove_file(&c.path) } else { Ok(()) })
                }
            };
            if let Err(e) = r {
                return ToolOutput::err(format!("Cannot write {}: {e} (files before it in the patch were changed)", c.dest.display()));
            }
        }
        drop(guards);
        let mut summary = vec!["Success. Updated the following files:".to_string()];
        let mut files = Vec::new();
        let mut problems = String::new();
        for c in &changes {
            let rel = c.dest.strip_prefix(&ctx.cwd).unwrap_or(&c.dest).display().to_string();
            let mark = match c.kind {
                "add" => "A",
                "delete" => "D",
                _ => "M",
            };
            summary.push(format!("{mark} {rel}"));
            let mut after = c.after.clone().unwrap_or_default();
            if c.after.is_some() {
                if let Some(f) = &self.formatter {
                    if f.file(&c.dest, Some(&c.before)).await.is_some() {
                        after = std::fs::read_to_string(&c.dest).unwrap_or(after);
                    }
                }
                if let Some(d) = &self.diagnostics {
                    if let Some(block) = d.after_write(&c.dest).await {
                        problems.push_str(&format!("\n\nLSP errors detected in {rel}, please fix:\n{block}"));
                    }
                }
            }
            let after_text = after.trim_start_matches('\u{feff}').replace("\r\n", "\n");
            files.push(json!({"path": c.dest, "kind": c.kind, "diff": crate::diff::diff(&c.before, &after_text, 3)}));
        }
        let mut o = ToolOutput::ok(format!("{}{problems}", summary.join("\n")));
        o.metadata = json!({"files": files});
        o
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_every_operation() {
        let p = "*** Begin Patch\n*** Add File: new.txt\n+hello\n+world\n*** Delete File: old.txt\n*** Update File: src/a.rs\n*** Move to: src/b.rs\n@@ fn main\n-    old();\n+    new();\n*** End of File\n*** End Patch\n";
        let h = parse(p).unwrap();
        assert_eq!(h[0], Hunk::Add { path: "new.txt".into(), contents: "hello\nworld\n".into() });
        assert_eq!(h[1], Hunk::Delete { path: "old.txt".into() });
        assert_eq!(
            h[2],
            Hunk::Update { path: "src/a.rs".into(), move_to: Some("src/b.rs".into()), chunks: vec![Chunk { context: vec!["fn main".into()], old: vec!["    old();".into()], new: vec!["    new();".into()], eof: true }] }
        );
        assert!(parse("apply_patch <<'EOF'\n*** Begin Patch\n*** Delete File: x\n*** End Patch\nEOF").is_ok(), "a heredoc around it is fine");
        assert!(parse("*** Begin Patch\n*** Frobnicate: x\n*** End Patch").is_err());
        // `@@` lines in a row narrow one hunk.
        let nested = parse("*** Begin Patch\n*** Update File: a.py\n@@ class B\n@@ def f():\n-    x = 1\n+    x = 2\n*** End Patch").unwrap();
        match &nested[0] {
            Hunk::Update { chunks, .. } => assert_eq!(chunks[0].context, ["class B", "def f():"]),
            other => panic!("{other:?}"),
        }
        let src = "class A:\n    def f():\n        x = 1\nclass B:\n    def f():\n        x = 1\n";
        let Hunk::Update { chunks, .. } = &parse("*** Begin Patch\n*** Update File: a.py\n@@ class B:\n@@ def f():\n-        x = 1\n+        x = 2\n*** End Patch").unwrap()[0] else { panic!() };
        assert_eq!(apply_chunks(src, chunks, "a.py").unwrap(), "class A:\n    def f():\n        x = 1\nclass B:\n    def f():\n        x = 2\n");
        assert!(parse("*** Begin Patch\n*** Update File: x\n*** End Patch").is_err());
    }

    #[test]
    fn hunks_apply_in_order_with_loosening_matches() {
        let src = "fn a() {\n    one();\n}\n\nfn b() {\n    one();\n}\n";
        // `@@ fn b` picks the second `one();`.
        let c = vec![Chunk { context: vec!["fn b() {".into()], old: vec!["    one();".into()], new: vec!["    two();".into()], eof: false }];
        assert_eq!(apply_chunks(src, &c, "x").unwrap(), "fn a() {\n    one();\n}\n\nfn b() {\n    two();\n}\n");
        // Trailing whitespace and typographic quotes in the file still match.
        let src2 = "let s = “hi”;   \nend\n";
        let c2 = vec![Chunk { context: vec![], old: vec!["let s = \"hi\";".into()], new: vec!["let s = \"bye\";".into()], eof: false }];
        assert_eq!(apply_chunks(src2, &c2, "x").unwrap(), "let s = \"bye\";\nend\n");
        // A pure addition goes at the end.
        let c3 = vec![Chunk { context: vec![], old: vec![], new: vec!["tail".into()], eof: false }];
        assert_eq!(apply_chunks("a\n", &c3, "x").unwrap(), "a\ntail\n");
        let missing = vec![Chunk { context: vec![], old: vec!["nope".into()], new: vec!["x".into()], eof: false }];
        assert!(apply_chunks(src, &missing, "f.rs").unwrap_err().contains("f.rs"));
    }

    #[tokio::test]
    async fn the_tool_changes_nothing_when_one_hunk_fails() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("a.txt"), "one\ntwo\n").unwrap();
        std::fs::write(d.path().join("b.txt"), "x\n").unwrap();
        let ctx = ToolCtx { cwd: d.path().to_path_buf(), session_id: "s".into(), call_id: "c".into(), cancel: Default::default(), steered: Default::default(), env: Default::default() };
        let t = ApplyPatchTool { locks: Default::default(), diagnostics: None, formatter: None };
        let bad = "*** Begin Patch\n*** Update File: a.txt\n-one\n+ONE\n*** Update File: b.txt\n-missing\n+y\n*** End Patch";
        let o = t.execute(json!({"input": bad}), &ctx).await;
        assert!(o.is_error && o.text.contains("No file was changed"), "{}", o.text);
        assert_eq!(std::fs::read_to_string(d.path().join("a.txt")).unwrap(), "one\ntwo\n");
        let good = "*** Begin Patch\n*** Update File: a.txt\n@@\n one\n-two\n+TWO\n*** Add File: c/new.txt\n+fresh\n*** Delete File: b.txt\n*** End Patch";
        let o = t.execute(json!({"input": good}), &ctx).await;
        assert!(!o.is_error, "{}", o.text);
        assert_eq!(std::fs::read_to_string(d.path().join("a.txt")).unwrap(), "one\nTWO\n");
        assert_eq!(std::fs::read_to_string(d.path().join("c/new.txt")).unwrap(), "fresh\n");
        assert!(!d.path().join("b.txt").exists());
        assert!(o.text.contains("M a.txt") && o.text.contains("A c/new.txt") && o.text.contains("D b.txt"), "{}", o.text);
        assert_eq!(o.metadata["files"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn eof_chunk_never_rewinds_into_an_earlier_chunk() {
        let src = "a\nb\nc\n";
        let chunks = vec![
            Chunk { context: vec![], old: vec!["a".into(), "b".into(), "c".into()], new: vec!["A".into()], eof: false },
            Chunk { context: vec![], old: vec!["b".into(), "c".into()], new: vec!["X".into()], eof: true },
        ];
        assert!(apply_chunks(src, &chunks, "f.txt").is_err());
        let blank = vec![Chunk { context: vec![], old: vec!["".into()], new: vec!["x".into()], eof: false }];
        assert!(apply_chunks("only\n", &blank, "f.txt").is_err());
    }
}

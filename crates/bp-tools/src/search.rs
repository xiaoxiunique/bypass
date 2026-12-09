//! grep, glob and find_file on ripgrep's own crates, so results follow rg's
//! rules (.gitignore, hidden files, binary skipping) without spawning it.

use crate::fs_tools::shown;
use async_trait::async_trait;
use bp_core::tool::{arg_opt_str, arg_str, arg_u64};
use bp_core::{Tool, ToolCtx, ToolOutput};
use grep_regex::RegexMatcherBuilder;
use grep_searcher::sinks::UTF8;
use grep_searcher::{BinaryDetection, SearcherBuilder};
use ignore::overrides::OverrideBuilder;
use ignore::WalkBuilder;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

const LIMIT: usize = 100;
const MAX_LINE: usize = 2000;

fn walker(root: &Path, hidden: bool) -> Result<ignore::Walk, String> {
    let mut wb = WalkBuilder::new(root);
    wb.hidden(!hidden).git_ignore(true).git_global(true).git_exclude(true).ignore(true).parents(true);
    wb.require_git(false);
    if hidden {
        let mut ob = OverrideBuilder::new(root);
        ob.add("!.git/").map_err(|e| e.to_string())?;
        wb.overrides(ob.build().map_err(|e| e.to_string())?);
    }
    wb.sort_by_file_path(|a, b| a.cmp(b));
    Ok(wb.build())
}

fn compile_glob(root: &Path, pattern: &str) -> Result<ignore::overrides::Override, String> {
    let mut ob = OverrideBuilder::new(root);
    ob.add(pattern).map_err(|e| format!("invalid glob {pattern:?}: {e}"))?;
    ob.build().map_err(|e| format!("invalid glob {pattern:?}: {e}"))
}

fn check_root_exists(root: &Path) -> Result<std::fs::Metadata, String> {
    std::fs::metadata(root).map_err(|e| format!("Cannot access {}: {e}", root.display()))
}

fn search_root(ctx: &ToolCtx, args: &Value) -> PathBuf {
    match arg_opt_str(args, "path").filter(|p| !p.is_empty() && *p != "undefined" && *p != "null") {
        Some(p) => crate::fs_tools::resolve(&ctx.cwd, p),
        None => ctx.cwd.clone(),
    }
}

pub struct GrepTool;

#[async_trait]
impl Tool for GrepTool {
    fn name(&self) -> &str {
        "grep"
    }
    fn description(&self) -> String {
        include_str!("../desc/grep.txt").to_string()
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string", "description": "The regex pattern to search for in file contents"},
                "path": {"type": "string", "description": "The directory to search in. Defaults to the current working directory."},
                "include": {"type": "string", "description": "File pattern to include in the search (e.g. \"*.js\", \"*.{ts,tsx}\")"}
            },
            "required": ["pattern"]
        })
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    async fn execute(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let pattern = match arg_str(&args, "pattern") {
            Ok(p) if !p.is_empty() => p.to_string(),
            _ => return ToolOutput::err("pattern is required"),
        };
        let root = search_root(ctx, &args);
        let include = arg_opt_str(&args, "include").map(str::to_string);
        let (cwd, cancel) = (ctx.cwd.clone(), ctx.cancel.clone());
        let r = tokio::task::spawn_blocking(move || grep(&root, &cwd, &pattern, include.as_deref(), &cancel)).await;
        match r {
            Ok(Ok(s)) => {
                let mut o = ToolOutput::ok(s);
                o.truncated = true;
                o
            }
            Ok(Err(e)) => ToolOutput::err(e),
            Err(e) => ToolOutput::err(e.to_string()),
        }
    }
}

fn grep(root: &Path, cwd: &Path, pattern: &str, include: Option<&str>, cancel: &tokio_util::sync::CancellationToken) -> Result<String, String> {
    let meta = check_root_exists(root)?;
    let matcher = RegexMatcherBuilder::new().build(pattern).map_err(|e| format!("invalid regex: {e}"))?;
    let (dir, single) = if meta.is_file() { (root.parent().unwrap_or(root).to_path_buf(), Some(root.to_path_buf())) } else { (root.to_path_buf(), None) };
    let include_ov = include.map(|g| compile_glob(&dir, g)).transpose()?;
    let mut searcher = SearcherBuilder::new().binary_detection(BinaryDetection::quit(0)).line_number(true).build();
    let mut rows: Vec<(PathBuf, u64, String)> = Vec::new();
    let files: Box<dyn Iterator<Item = PathBuf>> = match single {
        Some(f) => Box::new(std::iter::once(f)),
        None => Box::new(
            walker(&dir, true)?
                .flatten()
                .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
                .map(|e| e.into_path())
                .filter(move |p| {
                    let Some(ref ov) = include_ov else { return true };
                    let rel = p.strip_prefix(&dir).unwrap_or(p);
                    ov.matched(rel, false).is_whitelist()
                }),
        ),
    };
    'files: for path in files {
        if cancel.is_cancelled() {
            return Err("Operation aborted".into());
        }
        let mut hits = Vec::new();
        let _ = searcher.search_path(
            &matcher,
            &path,
            UTF8(|ln, line| {
                hits.push((ln, line.trim_end_matches(['\n', '\r']).to_string()));
                Ok(hits.len() + rows.len() < LIMIT)
            }),
        );
        for (ln, text) in hits {
            let text = if text.chars().count() > MAX_LINE { text.chars().take(MAX_LINE).collect::<String>() + "..." } else { text };
            rows.push((path.clone(), ln, text));
            if rows.len() >= LIMIT {
                break 'files;
            }
        }
    }
    if rows.is_empty() {
        return Ok("No matches found".into());
    }
    let truncated = rows.len() >= LIMIT;
    let noun = if rows.len() == 1 { "match" } else { "matches" };
    let mut out = vec![format!("Found {} {noun}{}", rows.len(), if truncated { " (more matches available)" } else { "" })];
    let mut current: Option<&Path> = None;
    for (p, ln, text) in &rows {
        if current != Some(p.as_path()) {
            if current.is_some() {
                out.push(String::new());
            }
            current = Some(p.as_path());
            out.push(format!("{}:", shown(cwd, p)));
        }
        out.push(format!("  Line {ln}: {text}"));
    }
    if truncated {
        out.push(String::new());
        out.push("(Results truncated. Consider using a more specific path or pattern.)".into());
    }
    Ok(out.join("\n"))
}

pub struct GlobTool;

#[async_trait]
impl Tool for GlobTool {
    fn name(&self) -> &str {
        "glob"
    }
    fn description(&self) -> String {
        include_str!("../desc/glob.txt").to_string()
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string", "description": "The glob pattern to match files against"},
                "path": {"type": "string", "description": "The directory to search in. If not specified, the current working directory will be used. IMPORTANT: Omit this field to use the default directory. DO NOT enter \"undefined\" or \"null\" - simply omit it for the default behavior. Must be a valid directory path if provided."}
            },
            "required": ["pattern"]
        })
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    async fn execute(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let pattern = match arg_str(&args, "pattern") {
            Ok(p) => p.to_string(),
            Err(e) => return ToolOutput::err(e),
        };
        let root = search_root(ctx, &args);
        let (cwd, cancel) = (ctx.cwd.clone(), ctx.cancel.clone());
        let r = tokio::task::spawn_blocking(move || -> Result<String, String> {
            let meta = check_root_exists(&root)?;
            if meta.is_file() {
                return Err(format!("glob path must be a directory: {}", root.display()));
            }
            let ov = compile_glob(&root, &pattern)?;
            let want_hidden = pattern.split('/').any(|seg| seg.starts_with('.') && seg != "." && seg != "..");
            let mut files = Vec::new();
            for e in walker(&root, want_hidden)?.flatten() {
                if cancel.is_cancelled() {
                    return Err("Operation aborted".into());
                }
                if e.file_type().is_some_and(|t| t.is_file()) {
                    let p = e.path();
                    let rel = p.strip_prefix(&root).unwrap_or(p);
                    if ov.matched(rel, false).is_whitelist() {
                        files.push(e.into_path());
                        if files.len() >= LIMIT {
                            break;
                        }
                    }
                }
            }
            if files.is_empty() {
                return Ok("No files found".into());
            }
            let mut out: Vec<String> = files.iter().map(|p| shown(&cwd, p)).collect();
            if files.len() >= LIMIT {
                out.push(String::new());
                out.push(format!("(Results are truncated: showing first {LIMIT} results. Consider using a more specific path or pattern.)"));
            }
            Ok(out.join("\n"))
        })
        .await;
        match r {
            Ok(Ok(s)) => {
                let mut o = ToolOutput::ok(s);
                o.truncated = true;
                o
            }
            Ok(Err(e)) => ToolOutput::err(e),
            Err(e) => ToolOutput::err(e.to_string()),
        }
    }
}

/// fzf over the project's file list, for when the model only half
/// remembers a name.
pub struct FindFileTool;

#[async_trait]
impl Tool for FindFileTool {
    fn name(&self) -> &str {
        "find_file"
    }
    fn description(&self) -> String {
        "Fuzzy-find files by approximate name (fzf-style matching over the project's file list, respecting .gitignore). Use this when you only roughly remember a file's name or path, e.g. \"session manager\" or \"agnt loop\". Returns the best matches, best first. For exact patterns use glob; for file contents use grep.".into()
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "Approximate file name or path fragment"},
                "path": {"type": "string", "description": "Directory to search in. Defaults to the current working directory."},
                "limit": {"type": "integer", "description": "Maximum results (default 20)"}
            },
            "required": ["query"]
        })
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    async fn execute(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let query = match arg_str(&args, "query") {
            Ok(q) => q.to_string(),
            Err(e) => return ToolOutput::err(e),
        };
        let limit = arg_u64(&args, "limit").unwrap_or(20).clamp(1, 100) as usize;
        let root = search_root(ctx, &args);
        let (cwd, cancel) = (ctx.cwd.clone(), ctx.cancel.clone());
        let r = tokio::task::spawn_blocking(move || -> Result<String, String> {
            let meta = check_root_exists(&root)?;
            if meta.is_file() {
                return Err(format!("find_file path must be a directory: {}", root.display()));
            }
            let mut rel = Vec::new();
            for e in walker(&root, false)?.flatten().take(200_000) {
                if cancel.is_cancelled() {
                    return Err("Operation aborted".into());
                }
                if e.file_type().is_some_and(|t| t.is_file()) {
                    if let Ok(p) = e.path().strip_prefix(&root) {
                        rel.push(p.to_string_lossy().into_owned());
                    }
                }
            }
            let ranked = crate::fuzzy::rank(&query, rel.iter().map(String::as_str), limit);
            if ranked.is_empty() {
                return Ok("No files found".into());
            }
            Ok(ranked.iter().map(|(p, _)| shown(&cwd, &root.join(p))).collect::<Vec<_>>().join("\n"))
        })
        .await;
        match r {
            Ok(Ok(s)) => ToolOutput::ok(s),
            Ok(Err(e)) => ToolOutput::err(e),
            Err(e) => ToolOutput::err(e.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bp_core::tool::RunEnv;
    use std::sync::Arc;
    use tokio_util::sync::CancellationToken;

    fn ctx(dir: &Path) -> ToolCtx {
        ToolCtx { cwd: dir.into(), session_id: "s".into(), call_id: "c".into(), cancel: CancellationToken::new(), steered: Default::default(), env: Arc::new(RunEnv::default()) }
    }

    fn tree() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("src/deep")).unwrap();
        std::fs::write(d.path().join("src/a.rs"), "fn main() {}\n// TODO one\n").unwrap();
        std::fs::write(d.path().join("src/deep/b.rs"), "// TODO two\n").unwrap();
        std::fs::write(d.path().join(".hidden.rs"), "// TODO hidden\n").unwrap();
        std::fs::write(d.path().join("ignored.rs"), "// TODO ignored\n").unwrap();
        std::fs::write(d.path().join(".gitignore"), "ignored.rs\n").unwrap();
        d
    }

    #[tokio::test]
    async fn grep_groups_by_file_and_respects_gitignore() {
        let d = tree();
        let o = GrepTool.execute(json!({"pattern": "TODO"}), &ctx(d.path())).await;
        assert!(o.text.starts_with("Found 3 matches\n"), "{}", o.text);
        assert!(o.text.contains("\nsrc/a.rs:\n  Line 2: // TODO one"), "paths in the project are relative: {}", o.text);
        assert!(o.text.contains("hidden"), "grep includes hidden files");
        assert!(!o.text.contains("ignored"));
        let o = GrepTool.execute(json!({"pattern": "TODO", "include": "b.rs"}), &ctx(d.path())).await;
        assert!(o.text.starts_with("Found 1 match\n"), "{}", o.text);
        let o = GrepTool.execute(json!({"pattern": "TODO", "include": "*.rs"}), &ctx(d.path())).await;
        assert!(!o.text.contains("ignored"), "grep with include must still respect .gitignore: {}", o.text);
        let o = GrepTool.execute(json!({"pattern": "nothing-here"}), &ctx(d.path())).await;
        assert_eq!(o.text, "No matches found");
        let o = GrepTool.execute(json!({"pattern": "TODO", "path": "no-such-dir"}), &ctx(d.path())).await;
        assert!(o.is_error, "missing path should return error: {}", o.text);
    }

    #[tokio::test]
    async fn glob_respects_gitignore_and_matches_patterns() {
        let d = tree();
        let o = GlobTool.execute(json!({"pattern": "*.rs"}), &ctx(d.path())).await;
        let lines: Vec<&str> = o.text.lines().collect();
        assert_eq!(lines.len(), 2, "{}", o.text);
        assert!(!o.text.contains("ignored.rs"), "{}", o.text);
        assert!(!o.text.contains(".hidden.rs"), "{}", o.text);
        let o = GlobTool.execute(json!({"pattern": ".*.rs"}), &ctx(d.path())).await;
        assert!(o.text.contains(".hidden.rs"), "explicit dot pattern should match hidden files: {}", o.text);
        let o = GlobTool.execute(json!({"pattern": "src/**/*.rs"}), &ctx(d.path())).await;
        assert_eq!(o.text.lines().count(), 2);
        let o = GlobTool.execute(json!({"pattern": "*.rs", "path": "no-such-dir"}), &ctx(d.path())).await;
        assert!(o.is_error, "missing path should return error: {}", o.text);
    }

    #[tokio::test]
    async fn find_file_is_fuzzy() {
        let d = tree();
        let o = FindFileTool.execute(json!({"query": "deepb"}), &ctx(d.path())).await;
        assert!(o.text.lines().next().unwrap().ends_with("src/deep/b.rs"), "{}", o.text);
    }
}

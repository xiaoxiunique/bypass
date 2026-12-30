//! CLI handlers for `bp sessions`, `bp export`, `bp stats`, and `bp index`.

use anyhow::{Context, Result};
use bp_core::index::{self, SessionRow};
use bp_core::session;
use bp_types::{Part, Role};
use std::path::{Path, PathBuf};

// ── helpers ──────────────────────────────────────────────────────────────────

/// A session id's first two groups: in a UUIDv7 that is the creation
/// time to the millisecond, so it tells apart sessions made a minute apart
/// (the first group alone does not) and still works with `--resume`.
pub(crate) fn short_id(id: &str) -> &str {
    &id[..id.len().min(13)]
}

/// Human-friendly relative time: "3h ago", "2d ago", etc.
pub(crate) fn rel_time(updated_at: &str) -> String {
    use chrono::{DateTime, Utc};
    let Ok(t) = updated_at.parse::<DateTime<Utc>>() else {
        return updated_at.to_string();
    };
    let secs = (Utc::now() - t).num_seconds().max(0) as u64;
    if secs < 60 {
        "just now".into()
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86400 {
        format!("{}h ago", secs / 3600)
    } else {
        format!("{}d ago", secs / 86400)
    }
}

fn print_row(r: &SessionRow) {
    let id = short_id(&r.id);
    let time = rel_time(&r.updated_at);
    let title = r.title.as_deref().unwrap_or("(untitled)");
    println!("{id}  {time:<12}  {:>3}t  {title}", r.turns);
}

// ── bp sessions (list) ───────────────────────────────────────────────────────

/// List sessions. `cwd=None` means all projects.
pub fn cmd_sessions_list(all: bool, n: usize) -> Result<()> {
    index::sync()?;
    let cwd = if all { None } else { Some(std::env::current_dir()?) };
    let rows = index::list(cwd.as_deref(), all, n)?;
    if rows.is_empty() {
        eprintln!("No sessions found.");
        return Ok(());
    }
    for r in &rows {
        print_row(r);
    }
    Ok(())
}

// ── bp sessions search ───────────────────────────────────────────────────────

pub fn cmd_sessions_search(query: &str, all: bool, n: usize) -> Result<()> {
    index::sync()?;
    let rows = index::search(query, all, n)?;
    if rows.is_empty() {
        eprintln!("No results for {query:?}.");
        return Ok(());
    }
    for r in &rows {
        let id = short_id(&r.id);
        let title = r.title.as_deref().unwrap_or("(untitled)");
        let snippet = r.snippet.as_deref().unwrap_or("");
        println!("{id}  {title}");
        let cwd_display = shorten_path(&r.cwd);
        println!("       {cwd_display}");
        if !snippet.is_empty() {
            println!("       {snippet}");
        }
        println!();
    }
    Ok(())
}

fn shorten_path(p: &str) -> String {
    if let Some(home) = dirs::home_dir() {
        let h = home.to_string_lossy();
        let h = h.trim_end_matches('/');
        if !h.is_empty() && (p == h || p.starts_with(&format!("{h}/"))) {
            return format!("~{}", &p[h.len()..]);
        }
    }
    p.to_string()
}

// ── bp sessions show ─────────────────────────────────────────────────────────

pub fn cmd_sessions_show(id: &str) -> Result<()> {
    let path = resolve_session(id)?;
    let (_, entries) = session::read(&path)?;
    let branch = session::branch(&entries, None);
    let msgs = session::build_context(&branch);

    for msg in &msgs {
        if msg.synthetic {
            continue;
        }
        let label = match msg.role {
            Role::User => "User",
            Role::Assistant => "Assistant",
            _ => continue,
        };
        let text = msg.text();
        if text.trim().is_empty() {
            continue;
        }
        println!("[{label}]");
        println!("{}", text.trim());
        println!();
    }
    Ok(())
}

// ── bp export ────────────────────────────────────────────────────────────────

pub fn cmd_export(id: &str, md: bool) -> Result<()> {
    if md {
        print!("{}", markdown(&resolve_session(id)?)?);
    } else {
        cmd_sessions_show(id)?;
    }
    Ok(())
}

/// A session's conversation as Markdown: its text, without thinking, tool
/// calls or images (`bp export --md`, `/export`).
pub(crate) fn markdown(path: &Path) -> Result<String> {
    use std::fmt::Write;
    let (header, entries) = session::read(path)?;
    let branch = session::branch(&entries, None);
    let msgs = session::build_context(&branch);
    let mut s = String::new();
    // Find title from the index (if available) or from entries.
    let title = find_title_in_entries(&entries).unwrap_or_else(|| format!("Session {}", short_id(&header.id)));
    writeln!(s, "# {title}\n")?;
    writeln!(s, "**cwd**: `{}`  ", header.cwd)?;
    if let Some(ref gr) = header.git_root {
        writeln!(s, "**git**: `{gr}`  ")?;
    }
    writeln!(s, "\n---\n")?;
    for msg in &msgs {
        if msg.synthetic {
            continue;
        }
        let label = match msg.role {
            Role::User => "**User**",
            Role::Assistant => "**Assistant**",
            _ => continue,
        };
        let texts: Vec<&str> = msg
            .parts
            .iter()
            .filter_map(|part| match part {
                Part::Text { text } if !text.trim().is_empty() => Some(text.trim()),
                _ => None,
            })
            .collect();
        if texts.is_empty() {
            continue;
        }
        writeln!(s, "{label}\n")?;
        for t in texts {
            writeln!(s, "{t}\n")?;
        }
        writeln!(s, "---\n")?;
    }
    Ok(s)
}

fn find_title_in_entries(entries: &[bp_core::session::Entry]) -> Option<String> {
    entries.iter().rev().find_map(|e| {
        if let bp_core::session::EntryBody::Title { title, .. } = &e.body {
            Some(title.clone())
        } else {
            None
        }
    })
}

// ── bp export --context ──────────────────────────────────────────────────────

/// Where `bp export --context <name>` writes: `<name>.md` in the session's
/// project. A file already there is someone's, so it is not overwritten.
fn context_target(cwd: &Path, name: &str) -> Result<PathBuf> {
    let name = name.trim();
    if name.is_empty() {
        anyhow::bail!("give the export a name");
    }
    if name.contains('/') || name.contains('\\') || name == "." || name == ".." || name.contains("..") {
        anyhow::bail!("export name {name:?} must be a simple file name without path separators or `..`");
    }
    if !cwd.is_dir() {
        anyhow::bail!("session directory {} does not exist", cwd.display());
    }
    let file = if name.ends_with(".md") { name.to_string() } else { format!("{name}.md") };
    let target = cwd.join(file);
    if target.exists() {
        anyhow::bail!("{} already exists; choose another name", target.display());
    }
    Ok(target)
}

/// The session at `path` summarized for another agent to carry on from, the
/// way compaction summarizes it, and written to `<name>.md` in its project.
async fn write_context(path: &Path, name: &str, model: &bp_llm::Model, client: &reqwest::Client) -> Result<PathBuf> {
    use bp_core::compact;
    let (header, entries) = session::read(path)?;
    let target = context_target(Path::new(&header.cwd), name)?;
    let msgs = session::build_context(&session::branch(&entries, None));
    // A compacted session opens with its summary: carried forward, as the
    // next compaction would, with only what came after it to read.
    let (prev, from) = match msgs.first().and_then(compact::summary_of) {
        Some(s) => (Some(s), 1),
        None => (None, 0),
    };
    if msgs.len() <= from {
        anyhow::bail!("session {} has nothing to export yet", short_id(&header.id));
    }
    eprintln!("summarizing {} with {} …", short_id(&header.id), model.label());
    let cancel = tokio_util::sync::CancellationToken::new();
    let (summary, _) = compact::summarize_text(&bp_core::budget::Budget::default(), client, model, prev.as_deref(), &msgs[from..], &header.id, &cancel).await.map_err(|e| anyhow::anyhow!("summarizing the session: {e}"))?;
    if summary.is_empty() {
        anyhow::bail!("the summary came back empty");
    }
    let title = find_title_in_entries(&entries).map(|t| format!(" ({t})")).unwrap_or_default();
    let md = format!(
        "# {}\n\n> Context handed off from bp session `{}`{title} in `{}`, {}.\n\n{summary}\n",
        name.trim().trim_end_matches(".md"),
        short_id(&header.id),
        header.cwd,
        chrono::Local::now().format("%Y-%m-%d %H:%M"),
    );
    // Created, not truncated: a file that appeared meanwhile is left alone.
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&target).with_context(|| format!("writing {}", target.display()))?;
    f.write_all(md.as_bytes())?;
    Ok(target)
}

/// `bp export <id> --context <name>`: the summary is written by the model the
/// session last used, or the default one when that is gone from the config.
pub async fn cmd_export_context(id: &str, name: &str) -> Result<()> {
    let path = resolve_session(id)?;
    let header = session::read_header(&path)?;
    let cfg = bp_core::Config::load(Path::new(&header.cwd))?;
    let registry = bp_core::config::registry()?;
    let (_, entries) = session::read(&path)?;
    let model = session::last_model(&session::branch(&entries, None))
        .and_then(|spec| cfg.resolve_model(&spec, &registry).ok())
        .map(Ok)
        .unwrap_or_else(|| cfg.resolve_model(cfg.default_model()?, &registry))?;
    let client = reqwest::Client::builder().user_agent(concat!("bp/", env!("CARGO_PKG_VERSION"))).build()?;
    let out = write_context(&path, name, &model, &client).await?;
    println!("{}", out.display());
    Ok(())
}

// ── bp sessions archive / delete / prune ─────────────────────────────────────

pub fn cmd_sessions_archive(id: &str) -> Result<()> {
    index::sync()?;
    let full_id = resolve_full_id(id)?;
    index::archive(&full_id)?;
    println!("Archived {}", &full_id[..8.min(full_id.len())]);
    Ok(())
}

pub fn cmd_sessions_delete(id: &str) -> Result<()> {
    index::sync()?;
    let full_id = resolve_full_id(id)?;
    let path = index::delete(&full_id)?;
    println!("Deleted {} ({})", &full_id[..8.min(full_id.len())], path.display());
    Ok(())
}

pub fn cmd_sessions_prune(older_than: &str) -> Result<()> {
    let secs = index::parse_duration(older_than)?;
    index::sync()?;
    let n = index::prune(secs)?;
    println!("Pruned {n} session(s) older than {older_than}.");
    Ok(())
}

// ── bp stats ─────────────────────────────────────────────────────────────────

pub fn cmd_stats(since: Option<&str>) -> Result<()> {
    index::sync()?;
    let since_secs = since.map(index::parse_duration).transpose()?;
    let s = index::stats(since_secs)?;
    println!("Sessions : {}", s.sessions);
    println!("Turns    : {}", s.turns);
    println!("Tokens in: {} (cache_read/write included)", s.tokens_in);
    println!("Tokens out: {}", s.tokens_out);
    if !s.by_model.is_empty() {
        println!();
        println!("{:<40}  {:>6}  {:>10}  {:>10}", "Model", "Turns", "Tok-in", "Tok-out");
        for (model, t, i, o) in &s.by_model {
            println!("{model:<40}  {t:>6}  {i:>10}  {o:>10}");
        }
    }
    Ok(())
}

// ── bp index rebuild ─────────────────────────────────────────────────────────

pub fn cmd_index_rebuild() -> Result<()> {
    println!("Rebuilding index...");
    index::rebuild()?;
    println!("Done.");
    Ok(())
}

// ── internal helpers ─────────────────────────────────────────────────────────

/// Find the JSONL path for an id prefix or path.
fn resolve_session(id: &str) -> Result<PathBuf> {
    if Path::new(id).is_file() {
        return Ok(PathBuf::from(id));
    }
    session::find_by_id(id).with_context(|| format!("no session matching {id:?}"))
}

/// Return the full session id from an id prefix (looks up in index).
fn resolve_full_id(id: &str) -> Result<String> {
    // Try direct find_by_id first.
    if let Some(path) = session::find_by_id(id) {
        let (header, _) = session::read(&path)?;
        return Ok(header.id);
    }
    // Fall back to keyword search.
    index::sync()?;
    let hits = index::find_by_keyword(id)?;
    match hits.len() {
        0 => anyhow::bail!("no session matching {id:?}"),
        1 => Ok(hits.into_iter().next().unwrap().0),
        _ => {
            eprintln!("Ambiguous — multiple sessions match {id:?}:");
            for (sid, title, cwd) in &hits {
                eprintln!("  {}  {}  ({})", short_id(sid), title, shorten_path(cwd));
            }
            anyhow::bail!("please be more specific");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bp_core::session::{EntryBody, SessionFile};
    use bp_core::testkit::{self, text, Mock};
    use bp_types::Message;

    #[test]
    fn the_context_goes_beside_the_project_as_markdown_and_never_over_a_file() {
        let t = tempfile::tempdir().unwrap();
        assert_eq!(context_target(t.path(), "猿人学").unwrap(), t.path().join("猿人学.md"));
        assert_eq!(context_target(t.path(), "handoff.md").unwrap(), t.path().join("handoff.md"));
        std::fs::write(t.path().join("taken.md"), "mine").unwrap();
        assert!(context_target(t.path(), "taken").is_err());
        assert!(context_target(t.path(), " ").is_err());
    }

    #[tokio::test]
    async fn a_session_is_exported_as_the_summary_its_compaction_would_write() {
        let t = tempfile::tempdir().unwrap();
        let _home = bp_core::session::tests_env::home(&t.path().join("home"));
        let project = t.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let path = {
            let mut f = SessionFile::create(&project, None).unwrap();
            f.append(EntryBody::Message { message: Message::user("crack challenge 27") }).unwrap();
            f.append(EntryBody::Message { message: Message::assistant(vec![Part::Text { text: "the cipher is reproduced".into() }]) }).unwrap();
            f.path.clone()
        };
        let m = Mock::default();
        m.push(text("## Objective\n- challenge 27"));
        let url = m.serve().await;
        let out = write_context(&path, "猿人学", &testkit::model(&url), &reqwest::Client::new()).await.unwrap();
        assert_eq!(out, project.join("猿人学.md"));
        let md = std::fs::read_to_string(&out).unwrap();
        assert!(md.starts_with("# 猿人学\n"), "{md}");
        assert!(md.contains("## Objective\n- challenge 27"), "{md}");
        let reqs = m.requests();
        assert_eq!(reqs.len(), 1);
        assert!(testkit::is_summary_request(&reqs[0]));
        let asked = reqs[0]["messages"].to_string();
        assert!(asked.contains("crack challenge 27") && asked.contains("the cipher is reproduced"), "{asked}");
        // Asked again for the same name: the file is the user's now.
        assert!(write_context(&path, "猿人学", &testkit::model(&url), &reqwest::Client::new()).await.is_err());
    }
}

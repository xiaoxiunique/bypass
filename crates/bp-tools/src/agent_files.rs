//! User-defined subagents: `<name>.md` files in `.bp/agents/` (the
//! project's, from `cwd` up to its git root) and `~/.config/bp/agents/`.
//! Front matter: `description` (required: what the `task` tool offers it
//! for), `model` (`provider/model`; the session's when left out) and
//! `tools` (`read-only`, or a comma list of tool names; a general agent's
//! when left out). The body is its prompt, in place of the model's. A name
//! found twice keeps its first home: the project's before the user's.

use crate::skills::{field, split_front_matter};
use std::path::{Path, PathBuf};

/// The agents bp itself defines; files cannot take their names.
pub const BUILT_IN: &[&str] = &["explore", "general", "fork", "oracle"];

#[derive(Debug, Clone, PartialEq)]
pub struct AgentDef {
    pub name: String,
    pub description: String,
    pub model: Option<String>,
    pub tools: AgentTools,
    pub isolation: Option<crate::agents::Isolation>,
    /// Its prompt (empty: the model's own).
    pub prompt: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AgentTools {
    /// What a general agent has.
    General,
    /// What explore has: reading, searching, bash, the web.
    ReadOnly,
    /// These tools only, of what a general agent has.
    Only(Vec<String>),
}

fn roots(cwd: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let stop = bp_core::config::git_root(cwd);
    for d in cwd.ancestors() {
        out.push(d.join(".bp/agents"));
        if stop.as_deref() == Some(d) || stop.is_none() {
            break;
        }
    }
    out.push(bp_core::config::config_dir().join("agents"));
    out
}

/// Every agent file visible from `cwd`, sorted by name; ones that cannot be
/// used are logged and left out.
pub fn discover(cwd: &Path) -> Vec<AgentDef> {
    let mut found: Vec<AgentDef> = Vec::new();
    for root in roots(cwd) {
        let Ok(dir) = std::fs::read_dir(&root) else { continue };
        let mut files: Vec<PathBuf> = dir.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "md")).collect();
        files.sort();
        for path in files {
            match parse(&path) {
                Ok(a) if !found.iter().any(|f| f.name == a.name) => found.push(a),
                Ok(_) => {}
                Err(e) => tracing::warn!("agent file {}: {e}", path.display()),
            }
        }
    }
    found.sort_by(|a, b| a.name.cmp(&b.name));
    found
}

fn parse(path: &Path) -> Result<AgentDef, String> {
    let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let (fm, body) = split_front_matter(&text);
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let name = field(fm, "name").filter(|n| !n.is_empty()).unwrap_or(stem);
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err(format!("name {name:?}: use letters, digits, - and _"));
    }
    if BUILT_IN.contains(&name.as_str()) {
        return Err(format!("{name} is a built-in agent; give the file another name"));
    }
    let description = field(fm, "description").filter(|d| !d.is_empty()).ok_or("no description in its front matter")?;
    let model = field(fm, "model").filter(|m| !m.is_empty());
    let tools = match field(fm, "tools").as_deref().map(str::trim) {
        None | Some("") | Some("all") => AgentTools::General,
        Some("read-only") | Some("readonly") => AgentTools::ReadOnly,
        Some(list) => AgentTools::Only(list.trim_matches(['[', ']']).split(',').map(|t| t.trim().trim_matches(['"', '\'']).to_string()).filter(|t| !t.is_empty()).collect()),
    };
    let isolation = match field(fm, "isolation").as_deref().map(str::trim) {
        None => None,
        Some("shared") => Some(crate::agents::Isolation::Shared),
        Some("worktree") => Some(crate::agents::Isolation::Worktree),
        Some(_) => return Err("isolation must be shared or worktree".into()),
    };
    Ok(AgentDef { name, description, model, tools, isolation, prompt: body.trim().to_string(), path: path.to_path_buf() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_files_parse_and_the_project_wins_over_the_user() {
        let root = tempfile::tempdir().unwrap();
        let user = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join(".git")).unwrap();
        let project = root.path().join(".bp/agents");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(user.path().join("agents")).unwrap();
        std::fs::write(project.join("reviewer.md"), "---\ndescription: Reviews a diff\nmodel: p/strong\ntools: read, grep, bash\n---\nYou review diffs.\n").unwrap();
        std::fs::write(project.join("scout.md"), "---\ndescription: >\n  Looks around\n  quickly\ntools: read-only\n---\n").unwrap();
        std::fs::write(project.join("explore.md"), "---\ndescription: shadows a built-in\n---\n").unwrap();
        std::fs::write(project.join("bare.md"), "No front matter, so no description.").unwrap();
        std::fs::write(user.path().join("agents/reviewer.md"), "---\ndescription: the user's\n---\n").unwrap();
        std::fs::write(user.path().join("agents/writer.md"), "---\ndescription: Writes docs\n---\nWrite docs.").unwrap();
        let _g = bp_core::session::tests_env::LOCK.lock().unwrap_or_else(|e| e.into_inner());
        unsafe { std::env::set_var("BP_CONFIG_DIR", user.path()) };
        let found = discover(root.path());
        unsafe { std::env::remove_var("BP_CONFIG_DIR") };
        assert_eq!(found.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(), ["reviewer", "scout", "writer"]);
        assert_eq!(found[0].description, "Reviews a diff");
        assert_eq!(found[0].model.as_deref(), Some("p/strong"));
        assert_eq!(found[0].tools, AgentTools::Only(vec!["read".into(), "grep".into(), "bash".into()]));
        assert_eq!(found[0].prompt, "You review diffs.");
        assert_eq!((found[1].description.as_str(), &found[1].tools, found[1].prompt.as_str()), ("Looks around quickly", &AgentTools::ReadOnly, ""));
        assert_eq!(found[2].tools, AgentTools::General);
    }
}

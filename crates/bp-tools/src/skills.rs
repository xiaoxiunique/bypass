//! Skills: `SKILL.md` folders (name and description in YAML front matter,
//! instructions below), found where OpenCode and Claude Code look, plus
//! bp's own and Codex's. The system prompt lists them; the `skill` tool
//! loads one when a task matches; `/name args` runs one directly. A name
//! found twice keeps its first home: the project's before the user's.

use async_trait::async_trait;
use bp_core::tool::arg_str;
use bp_core::{Tool, ToolCtx, ToolOutput};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    /// The SKILL.md file.
    pub path: PathBuf,
}

impl Skill {
    pub fn dir(&self) -> &Path {
        self.path.parent().unwrap_or(&self.path)
    }

    /// The instructions: SKILL.md without its front matter.
    pub fn body(&self) -> String {
        let text = std::fs::read_to_string(&self.path).unwrap_or_default();
        split_front_matter(&text).1.trim().to_string()
    }
}

/// Where skills live, most specific first: the project (from `cwd` up to
/// its git root), then the user's.
fn roots(cwd: &Path, home: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let stop = bp_core::config::git_root(cwd);
    for d in cwd.ancestors() {
        for sub in [".bp/skills", ".claude/skills", ".agents/skills", ".opencode/skills", ".opencode/skill"] {
            out.push(d.join(sub));
        }
        if stop.as_deref() == Some(d) || stop.is_none() {
            break;
        }
    }
    out.push(bp_core::config::config_dir().join("skills"));
    for sub in [".claude/skills", ".agents/skills", ".config/opencode/skills", ".config/opencode/skill", ".codex/skills"] {
        out.push(home.join(sub));
    }
    out
}

fn dirs_home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

/// Every skill visible from `cwd`, sorted by name.
pub fn discover(cwd: &Path) -> Vec<Skill> {
    discover_in(cwd, &dirs_home())
}

fn discover_in(cwd: &Path, home: &Path) -> Vec<Skill> {
    let mut found: Vec<Skill> = Vec::new();
    for root in roots(cwd, home) {
        if !root.is_dir() {
            continue;
        }
        for path in skill_files(&root) {
            let Ok(text) = std::fs::read_to_string(&path) else { continue };
            let (fm, _) = split_front_matter(&text);
            let dir_name = path.parent().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let name = field(fm, "name").filter(|n| !n.is_empty()).unwrap_or(dir_name);
            let Some(description) = field(fm, "description").filter(|d| !d.is_empty()) else { continue };
            if !found.iter().any(|s| s.name == name) {
                found.push(Skill { name, description, path });
            }
        }
    }
    found.sort_by(|a, b| a.name.cmp(&b.name));
    found
}

/// SKILL.md files under `root`, a few levels deep (links followed: skill
/// folders are often symlinked in).
fn skill_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let walker = ignore::WalkBuilder::new(root).hidden(false).follow_links(true).git_ignore(false).max_depth(Some(4)).build();
    for entry in walker.flatten() {
        if entry.file_name() == "SKILL.md" {
            out.push(entry.into_path());
        }
    }
    out.sort();
    out
}

/// `(front matter, body)`; empty front matter when there is none.
pub(crate) fn split_front_matter(text: &str) -> (&str, &str) {
    let t = text.trim_start_matches('\u{feff}');
    let Some(rest) = t.strip_prefix("---") else { return ("", t) };
    let rest = rest.trim_start_matches(['\r', '\n']);
    match rest.find("\n---") {
        Some(i) => {
            let after = &rest[i + 4..];
            (&rest[..i], after.split_once('\n').map(|(_, b)| b).unwrap_or(""))
        }
        None => ("", t),
    }
}

/// A top-level scalar from YAML front matter: plain, quoted, or a block
/// (`>` / `|`) of the indented lines that follow.
pub(crate) fn field(fm: &str, key: &str) -> Option<String> {
    let lines: Vec<&str> = fm.lines().collect();
    let i = lines.iter().position(|l| l.strip_prefix(key).and_then(|r| r.trim_start().strip_prefix(':')).is_some() && !l.starts_with(' '))?;
    let v = lines[i].split_once(':')?.1.trim();
    if v.starts_with('>') || v.starts_with('|') || v.is_empty() {
        let block: Vec<&str> = lines[i + 1..].iter().take_while(|l| l.starts_with(' ') || l.starts_with('\t') || l.trim().is_empty()).map(|l| l.trim()).collect();
        let sep = if v.starts_with('|') { "\n" } else { " " };
        return Some(block.join(sep).trim().to_string());
    }
    let unq = v.strip_prefix('"').and_then(|s| s.strip_suffix('"')).or_else(|| v.strip_prefix('\'').and_then(|s| s.strip_suffix('\''))).unwrap_or(v);
    Some(unq.replace("\\\"", "\"").trim().to_string())
}

/// The system prompt's list (OpenCode's wording), descriptions cut short:
/// there can be a hundred skills.
pub fn prompt_section(skills: &[Skill]) -> Option<String> {
    if skills.is_empty() {
        return None;
    }
    let mut s = String::from("Skills provide specialized instructions and workflows for specific tasks.\nUse the skill tool to load a skill when a task matches its description.\n<available_skills>\n");
    for k in skills {
        let d: String = k.description.chars().take(160).collect();
        let cut = if k.description.chars().count() > 160 { "…" } else { "" };
        s.push_str(&format!("- {}: {}{cut}\n", k.name, d.replace('\n', " ")));
    }
    s.push_str("</available_skills>");
    Some(s)
}

/// A skill's instructions as the model gets them, with its folder and a
/// sample of the files beside it.
pub fn content(skill: &Skill) -> String {
    let dir = skill.dir();
    let mut files: Vec<String> = ignore::WalkBuilder::new(dir)
        .hidden(false)
        .max_depth(Some(3))
        .build()
        .flatten()
        .filter(|e| e.file_type().is_some_and(|t| t.is_file()) && e.file_name() != "SKILL.md")
        .map(|e| format!("<file>{}</file>", e.path().display()))
        .take(10)
        .collect();
    files.sort();
    format!(
        "<skill_content name=\"{0}\">\n# Skill: {0}\n\n{1}\n\nBase directory for this skill: {2}\nRelative paths in this skill (e.g., scripts/, reference/) are relative to this base directory.\nNote: file list is sampled.\n\n<skill_files>\n{3}\n</skill_files>\n</skill_content>",
        skill.name,
        skill.body(),
        dir.display(),
        files.join("\n")
    )
}

/// `/name args` as the message to send: the skill's instructions, then
/// what the user typed after the name. `None` when `name` is no skill.
pub fn invocation(skills: &[Skill], text: &str) -> Option<String> {
    let rest = text.trim().strip_prefix('/')?;
    let (name, args) = rest.split_once(char::is_whitespace).map(|(a, b)| (a, b.trim())).unwrap_or((rest, ""));
    let skill = skills.iter().find(|s| s.name == name)?;
    let args = if args.is_empty() { String::new() } else { format!("\n\nARGUMENTS: {args}") };
    Some(format!("<command-name>/{name}</command-name>\nThe user ran the \"{name}\" skill; follow it.\n\n{}{args}", content(skill)))
}

pub struct SkillTool {
    pub skills: Arc<Vec<Skill>>,
}

#[async_trait]
impl Tool for SkillTool {
    fn name(&self) -> &str {
        "skill"
    }
    fn description(&self) -> String {
        "Load a specialized skill when the task at hand matches one of the skills listed in the system prompt.\n\nUse this tool to inject the skill's instructions and resources into current conversation. The output may contain detailed workflow guidance as well as references to scripts, files, etc in the same directory as the skill.\n\nThe skill name must match one of the skills listed in your system prompt.".into()
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {"name": {"type": "string", "description": "The name of the skill from available_skills"}},
            "required": ["name"]
        })
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    async fn execute(&self, args: Value, _ctx: &ToolCtx) -> ToolOutput {
        let name = match arg_str(&args, "name") {
            Ok(n) => n,
            Err(e) => return ToolOutput::err(e),
        };
        match self.skills.iter().find(|s| s.name == name) {
            Some(s) => {
                let mut o = ToolOutput::ok(content(s));
                o.metadata = json!({"name": s.name, "dir": s.dir()});
                o
            }
            None => ToolOutput::err(format!("Unknown skill `{name}`. Available: {}", self.skills.iter().map(|s| s.name.as_str()).collect::<Vec<_>>().join(", "))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn front_matter_fields_plain_quoted_and_folded() {
        let fm = "name: humanizer-zh\ndescription: \"去除 AI 痕迹\"\nother: x";
        assert_eq!(field(fm, "name").as_deref(), Some("humanizer-zh"));
        assert_eq!(field(fm, "description").as_deref(), Some("去除 AI 痕迹"));
        let folded = "name: a\ndescription: >\n  first line\n  second line\nallowed-tools: x";
        assert_eq!(field(folded, "description").as_deref(), Some("first line second line"));
        let (fm, body) = split_front_matter("---\nname: a\n---\n# Body\ntext");
        assert_eq!(fm, "name: a");
        assert_eq!(body, "# Body\ntext");
    }

    #[test]
    fn discovery_prefers_the_project_and_invocation_carries_args() {
        let home = tempfile::tempdir().unwrap();
        let proj = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(proj.path().join(".git")).unwrap();
        let write = |root: &Path, name: &str, desc: &str| {
            let d = root.join(name);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("SKILL.md"), format!("---\nname: {name}\ndescription: {desc}\n---\nDo {name}.")).unwrap();
            std::fs::write(d.join("helper.py"), "").unwrap();
        };
        write(&home.path().join(".claude/skills"), "review", "global review");
        write(&home.path().join(".claude/skills"), "lint", "global lint");
        write(&proj.path().join(".claude/skills"), "review", "project review");
        let found = discover_in(proj.path(), home.path());
        let names: Vec<(&str, &str)> = found.iter().map(|s| (s.name.as_str(), s.description.as_str())).collect();
        assert_eq!(names, [("lint", "global lint"), ("review", "project review")]);
        let msg = invocation(&found, "/review src/lib.rs please").unwrap();
        assert!(msg.contains("Do review.") && msg.contains("ARGUMENTS: src/lib.rs please") && msg.contains("helper.py"), "{msg}");
        assert!(invocation(&found, "/nope").is_none());
    }
}

//! Memory across sessions, as Claude Code keeps it: a directory per project
//! under `~/.bp/memory/`, one Markdown file per fact, and `MEMORY.md` as
//! the index. The index is read into the system prompt when a session
//! starts (once, so the cached prefix stays the same); the model keeps the
//! files itself with its ordinary file tools, as the prompt section says.

use std::path::{Path, PathBuf};

/// Index lines given to the model; past this the index should be pruned.
const INDEX_MAX_LINES: usize = 200;

/// The project's memory directory: by its git root, else the folder.
pub fn dir_for(cwd: &Path) -> PathBuf {
    let root = crate::config::git_root(cwd).unwrap_or_else(|| cwd.to_path_buf());
    let base = crate::config::state_dir().join("memory");
    let dir = base.join(crate::session::encode_cwd(&root));
    if !dir.exists() {
        let legacy = base.join(crate::session::legacy_encode_cwd(&root));
        if legacy.is_dir() {
            let _ = std::fs::rename(legacy, &dir);
        }
    }
    dir
}

/// The index as it stands (empty when there is none).
pub fn index(cwd: &Path) -> String {
    std::fs::read_to_string(dir_for(cwd).join("MEMORY.md")).unwrap_or_default()
}

/// The system prompt's memory section; the directory is made if missing.
/// How to keep memories. The same in every session, so it goes in the
/// system prompt's fixed start; `prompt_section` names this project's
/// directory and its index.
pub const GUIDE: &str = r#"# Memory

You have a persistent memory for each project: its directory is named under "Your memory" further down (it exists; write to it directly). Each memory is one Markdown file holding one fact, with front matter:

```markdown
---
name: short-kebab-case-slug
description: one line, used later to decide whether it is relevant
type: user | feedback | project | reference
---

The fact. For feedback and project, follow it with a **Why:** line and a **How to apply:** line.
```

After writing a file, add a one-line pointer to `MEMORY.md` in that directory: `- [Title](file.md) — hook`. `MEMORY.md` is the index read at the start of every session: one line per memory, never the memory itself.

- user: who the user is — role, expertise, preferences.
- feedback: how the user wants you to work — corrections and approaches they confirmed, with why.
- project: goals, constraints and decisions that the code and git history do not show (write dates as absolute dates).
- reference: pointers to outside resources (URLs, dashboards, tickets).

Save when the user asks you to remember something, corrects you, or states a preference that will matter again — not as a routine. Do not save what the code, the git history or AGENTS.md already record, or what matters only to this conversation. Before saving, check whether a memory already covers it and update that one; delete a memory that turned out wrong. Memories are notes from earlier sessions, true when written: before relying on one that names a file, function or flag, check it still exists."#;

/// This project's memory directory and index, for the system prompt.
pub fn prompt_section(cwd: &Path) -> String {
    let dir = dir_for(cwd);
    let _ = std::fs::create_dir_all(&dir);
    let index = index(cwd);
    let lines: Vec<&str> = index.lines().collect();
    let shown = if lines.is_empty() {
        "(empty: nothing remembered yet)".to_string()
    } else if lines.len() > INDEX_MAX_LINES {
        format!("{}\n… ({} more lines: the index is too long, merge or prune entries)", lines[..INDEX_MAX_LINES].join("\n"), lines.len() - INDEX_MAX_LINES)
    } else {
        index.trim_end().to_string()
    };
    format!("# Your memory\n\nThis project's memory directory: `{dir}`\n\n<memory-index>\n{shown}\n</memory-index>", dir = dir.display())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_index_goes_into_the_section() {
        let home = tempfile::tempdir().unwrap();
        let _g = crate::session::tests_env::home(home.path());
        let proj = tempfile::tempdir().unwrap();
        let empty = prompt_section(proj.path());
        assert!(empty.contains("(empty: nothing remembered yet)") && dir_for(proj.path()).is_dir());
        std::fs::write(dir_for(proj.path()).join("MEMORY.md"), "- [Uses bun](uses-bun.md) — not npm\n").unwrap();
        let s = prompt_section(proj.path());
        assert!(s.contains("<memory-index>\n- [Uses bun](uses-bun.md) — not npm\n</memory-index>"), "{s}");
        assert!(s.contains(&dir_for(proj.path()).display().to_string()));
    }
}

//! System prompt assembly: the model's prompt, OpenCode's
//! environment block, bp's tool and platform notes, instruction files.
//! Built once per session so the prefix stays byte-stable for caching.

use std::path::{Path, PathBuf};

use bp_llm::anthropic::ENV_HEAD;

const PROMPTS: &[(&str, &str)] = &[
    ("default", include_str!("../../../prompts/default.md")),
    ("kimi", include_str!("../../../prompts/kimi.md")),
    ("anthropic", include_str!("../../../prompts/anthropic.md")),
    ("gpt", include_str!("../../../prompts/gpt.md")),
    ("gemini", include_str!("../../../prompts/gemini.md")),
    ("codex", include_str!("../../../prompts/codex.md")),
    ("beast", include_str!("../../../prompts/beast.md")),
];

/// The named prompt without its provenance comment.
pub fn base_prompt(name: &str) -> &'static str {
    let raw = PROMPTS.iter().find(|(n, _)| *n == name).or_else(|| PROMPTS.first()).map(|(_, t)| *t).unwrap_or("");
    match raw.strip_prefix("<!--") {
        Some(rest) => rest.split_once("-->\n").map(|(_, t)| t).unwrap_or(raw),
        None => raw,
    }
}

/// `~/.config/bp/prompts/<model id>.md`: the user's own prompt for one
/// model (`bp prompt`), used in place of the named one while it exists.
pub fn custom_path(model_id: &str) -> PathBuf {
    crate::config::config_dir().join("prompts").join(format!("{}.md", model_id.to_ascii_lowercase().replace('/', "_")))
}

/// The part of the system prompt that belongs to the model: its custom
/// file, else its named prompt. Everything after it is the same for any model.
pub fn model_prompt(prompt_name: &str, model_id: &str) -> String {
    std::fs::read_to_string(custom_path(model_id)).ok().filter(|t| !t.trim().is_empty()).unwrap_or_else(|| base_prompt(prompt_name).to_string())
}

pub struct PromptInput<'a> {
    pub prompt_name: &'a str,
    pub provider: &'a str,
    pub model_id: &'a str,
    pub cwd: &'a Path,
    /// Extra lines for the `<env>` block (project profile).
    pub env_lines: Vec<String>,
    /// Installed modern CLI tools, for the `<tools>` block.
    pub cli_tools: Vec<String>,
    pub mcp_instructions: Vec<(String, String)>,
    /// Replace the model's prompt (`--system-file`, agent prompts).
    pub override_prompt: Option<String>,
    /// Sections the same in every session (the memory guide), kept in the
    /// fixed start, before the environment.
    pub fixed: Vec<String>,
    pub today: String,
}

pub struct BuiltPrompt {
    pub text: String,
    /// Instruction files already in the system prompt.
    pub instruction_files: Vec<PathBuf>,
}

pub fn build(input: &PromptInput) -> BuiltPrompt {
    let mut parts: Vec<String> = Vec::new();
    parts.push(input.override_prompt.clone().unwrap_or_else(|| model_prompt(input.prompt_name, input.model_id)));
    // What is the same in every session first, the environment and the rest
    // after it, so a new session reuses the cached start (`ENV_HEAD`).
    let tools = tools_block(&input.cli_tools);
    if !tools.is_empty() {
        parts.push(tools);
    }
    parts.extend(input.fixed.iter().cloned());
    parts.push(environment(input));
    let files = instruction_files(input.cwd);
    for f in &files {
        if let Ok(t) = std::fs::read_to_string(f) {
            parts.push(format!("Instructions from: {}\n{}", f.display(), t));
        }
    }
    if !input.mcp_instructions.is_empty() {
        let mut s = String::from("<mcp_instructions>\n");
        for (name, text) in &input.mcp_instructions {
            s.push_str(&format!("## {name}\n{text}\n"));
        }
        s.push_str("</mcp_instructions>");
        parts.push(s);
    }
    BuiltPrompt { text: parts.join("\n"), instruction_files: files }
}

fn environment(input: &PromptInput) -> String {
    let root = crate::config::git_root(input.cwd);
    let mut s = format!(
        "{ENV_HEAD} {m}. The exact model ID is {p}/{m}\nHere is some useful information about the environment you are running in:\n<env>\n  Working directory: {cwd}\n  Workspace root folder: {root}\n  Is directory a git repo: {git}\n  Platform: {os}\n  Today's date: {today}\n",
        m = input.model_id,
        p = input.provider,
        cwd = input.cwd.display(),
        root = root.as_deref().unwrap_or(input.cwd).display(),
        git = if root.is_some() { "yes" } else { "no" },
        os = std::env::consts::OS,
        today = input.today,
    );
    for l in &input.env_lines {
        s.push_str("  ");
        s.push_str(l);
        s.push('\n');
    }
    s.push_str("</env>");
    s
}

fn tools_block(cli: &[String]) -> String {
    let mut lines = Vec::new();
    if !cli.is_empty() {
        lines.push(format!("Available CLI tools (prefer these over legacy equivalents): {}", cli.join(", ")));
    }
    let has = |t: &str| cli.iter().any(|c| c == t);
    if has("rg") {
        lines.push("Search with `rg` through bash rather than the Grep and Glob tools: one call can combine patterns (`-e`), file filters (`-g '*.rs'`), context (`-C 2`), counts (`-c`) or file lists (`-l`, `--files`). Keep it to a path or filter that bounds the output.".into());
    }
    if has("sd") {
        lines.push("The same replacement across many files: `sd 'old' 'new' <files>` (Rust regex syntax, the same on macOS and Linux) rather than `sed -i`. A single change stays with Edit.".into());
    }
    if has("ast-grep") {
        lines.push("Changing every call of one shape (a renamed function, a new signature): `ast-grep run -l ts -p 'format($A, $B)' -r 'format({ amount: $A, currency: $B })' -U src` rewrites them by syntax in one call; without `-U` it only shows the changes.".into());
    }
    if has("uv") {
        lines.push("Python: use `uv run` / `uv add` / `uv sync`; never `pip install`. One-off scripts: `uv run --with <pkg> python x.py`.".into());
    }
    if has("bun") {
        lines.push("JS/TS one-off scripts: use `bun`; in a project, use the package manager its lockfile implies.".into());
    }
    if has("jq") {
        lines.push("Use `jq` for JSON rather than ad-hoc scripts.".into());
    }
    lines.push("Use the bash tool's `timeout` parameter (milliseconds) instead of the `timeout` command.".into());
    if cfg!(target_os = "macos") {
        lines.push("This is macOS (BSD userland): `sed -i` needs `sed -i ''`; no `grep -P` (use rg); `date -d`, `stat -c`, `xargs -r` are GNU-only.".into());
    }
    format!("<tools>\n  {}\n</tools>", lines.join("\n  "))
}

/// Global instructions (first that exists), then project ones: the first
/// filename found walking up from `cwd` to the git root, at every level.
pub fn instruction_files(cwd: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let home = dirs::home_dir().unwrap_or_default();
    for g in [crate::config::config_dir().join("AGENTS.md"), home.join(".claude/CLAUDE.md")] {
        if g.is_file() {
            out.push(g);
            break;
        }
    }
    let stop = crate::config::git_root(cwd);
    for name in ["AGENTS.md", "CLAUDE.md"] {
        let mut found = Vec::new();
        let mut d = Some(cwd);
        while let Some(dir) = d {
            let p = dir.join(name);
            if p.is_file() {
                found.push(p);
            }
            if Some(dir) == stop.as_deref() {
                break;
            }
            d = dir.parent();
            if stop.is_none() {
                break;
            }
        }
        if !found.is_empty() {
            found.reverse();
            out.extend(found);
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_prompt_drops_the_provenance_comment() {
        let p = base_prompt("default");
        assert!(p.starts_with("You are bp, a coding agent"), "{}", &p[..80]);
        assert!(!p.to_lowercase().contains("opencode"));
    }

    #[test]
    fn env_block_matches_opencode_shape() {
        let dir = tempfile::tempdir().unwrap();
        let b = build(&PromptInput {
            prompt_name: "default",
            provider: "gateway",
            model_id: "deepseek-v4.1-flash",
            cwd: dir.path(),
            env_lines: vec!["Project: rust".into()],
            cli_tools: vec!["rg".into(), "uv".into(), "sd".into()],
            mcp_instructions: vec![],
            override_prompt: None,
            fixed: Vec::new(),
            today: "Sat Oct 10 2026".into(),
        });
        assert!(b.text.contains("The exact model ID is gateway/deepseek-v4.1-flash"));
        assert!(b.text.contains("  Is directory a git repo: no\n"));
        assert!(b.text.contains("  Project: rust\n</env>"));
        assert!(b.text.contains("prefer these over legacy equivalents): rg, uv, sd"));
        assert!(b.text.contains("rather than `sed -i`") && !b.text.contains("ast-grep"));
        assert!(b.text.contains("never `pip install`"));
        assert!(b.text.contains("Search with `rg` through bash"));
    }

    #[test]
    fn a_custom_prompt_file_replaces_the_models_named_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let _g = crate::session::tests_env::LOCK.lock().unwrap_or_else(|e| e.into_inner());
        unsafe { std::env::set_var("BP_CONFIG_DIR", dir.path()) };
        let input = |id| PromptInput { prompt_name: "default", provider: "go1", model_id: id, cwd: dir.path(), env_lines: vec![], cli_tools: vec![], mcp_instructions: vec![], override_prompt: None, fixed: Vec::new(), today: "t".into() };
        std::fs::create_dir(dir.path().join("prompts")).unwrap();
        std::fs::write(custom_path("Org/Model-X"), "MINE\n").unwrap();
        let mine = build(&input("Org/Model-X")).text;
        let other = build(&input("model-y")).text;
        std::fs::write(custom_path("Org/Model-X"), "  \n").unwrap();
        let blank = build(&input("Org/Model-X")).text;
        let path = custom_path("Org/Model-X");
        unsafe { std::env::remove_var("BP_CONFIG_DIR") };
        assert_eq!(path, dir.path().join("prompts/org_model-x.md"));
        assert!(mine.starts_with("MINE\n"), "{}", &mine[..40]);
        assert!(other.starts_with("You are bp"));
        assert!(blank.starts_with("You are bp"), "a blank file falls back to the named prompt");
    }

    #[test]
    fn project_instructions_take_the_first_name_found_at_every_level() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join(".git")).unwrap();
        let sub = root.path().join("a/b");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(root.path().join("AGENTS.md"), "root").unwrap();
        std::fs::write(sub.join("AGENTS.md"), "leaf").unwrap();
        std::fs::write(sub.join("CLAUDE.md"), "ignored").unwrap();
        let files: Vec<_> = instruction_files(&sub).into_iter().filter(|p| p.starts_with(root.path())).collect();
        assert_eq!(files, [root.path().join("AGENTS.md"), sub.join("AGENTS.md")]);
    }
}

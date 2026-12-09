//! `/tui`: what the TUI shows, switched in a panel and kept in the global
//! config.toml — `[tui]`, and `summary` at the top (which `/summary`
//! switches for the session only).

use anyhow::{Context, Result};

/// What is shown; all on unless config.toml says otherwise.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Prefs {
    pub todos: bool,
    pub thinking: bool,
    pub diffs: bool,
    pub stats: bool,
}

impl Default for Prefs {
    fn default() -> Self {
        Prefs { todos: true, thinking: true, diffs: true, stats: true }
    }
}

impl Prefs {
    pub fn from_config(t: &bp_core::config::TuiConfig) -> Self {
        Prefs { todos: t.todos != Some(false), thinking: t.thinking != Some(false), diffs: t.diffs != Some(false), stats: t.stats != Some(false) }
    }

    pub fn get(&self, key: &str) -> bool {
        match key {
            "todos" => self.todos,
            "thinking" => self.thinking,
            "diffs" => self.diffs,
            _ => self.stats,
        }
    }

    pub fn set(&mut self, key: &str, on: bool) {
        let f = match key {
            "todos" => &mut self.todos,
            "thinking" => &mut self.thinking,
            "diffs" => &mut self.diffs,
            _ => &mut self.stats,
        };
        *f = on;
    }
}

/// The panel's rows: (config key, name, what it shows).
pub const ROWS: &[(&str, &str, &str)] = &[
    ("todos", "Task list", "the model's task list above the input"),
    ("summary", "Summary", "two lines on what the agent is doing, above the input"),
    ("thinking", "Thinking", "the model's thinking in the transcript"),
    ("diffs", "Edit diffs", "the changed lines after an edit or write (off: one line per file)"),
    ("stats", "Speed and memory", "first-token time, tokens/s and memory in the status line"),
];

/// Writes the setting to the global config.toml, keeping the rest as it is.
pub fn save(key: &str, on: bool) -> Result<()> {
    save_to(&bp_core::config::config_dir().join("config.toml"), key, on)
}

fn save_to(path: &std::path::Path, key: &str, on: bool) -> Result<()> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let mut doc: toml_edit::DocumentMut = text.parse().with_context(|| format!("{} is not valid TOML", path.display()))?;
    if key == "summary" {
        doc["summary"] = toml_edit::value(on);
    } else {
        if let Some(inline) = doc.get("tui").and_then(|i| i.as_inline_table()).cloned() {
            doc["tui"] = toml_edit::Item::Table(inline.into_table());
        }
        if !doc.contains_table("tui") {
            doc["tui"] = toml_edit::Item::Table(toml_edit::Table::new());
        }
        doc["tui"][key] = toml_edit::value(on);
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, doc.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_setting_is_written_into_tui_and_the_rest_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "# mine\nmodel = \"a/b\"\n").unwrap();
        super::save_to(&path, "todos", false).unwrap();
        super::save_to(&path, "summary", false).unwrap();
        super::save_to(&path, "todos", true).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, "# mine\nmodel = \"a/b\"\nsummary = false\n\n[tui]\ntodos = true\n");
        let t = bp_core::config::TuiConfig { todos: Some(false), ..Default::default() };
        let p = super::Prefs::from_config(&t);
        assert!(!p.todos && p.diffs && p.thinking && p.stats);
    }
}

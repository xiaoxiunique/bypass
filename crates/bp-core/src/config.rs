//! `~/.config/bp/config.toml`, merged with `<project>/.bp/config.toml`.
//!
//! Providers and the default model are written by `amux provider`; bp only
//! reads them.

use anyhow::{anyhow, Context, Result};
use bp_llm::models::{detect_compat, CompatOverride, Registry, ThinkingLevel};
use bp_llm::{Model, Provider};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProviderConfig {
    #[serde(default)]
    pub api: Option<String>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub api_key_env: Option<String>,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub compat: Option<CompatOverride>,
    /// Send what the official Codex CLI sends (its originator, user agent
    /// and turn metadata), for a relay that takes only Codex. Off unless set;
    /// on for CC Switch's Codex entries.
    #[serde(default)]
    pub codex_client: Option<bool>,
    /// Per-model facts from models.dev (imported providers), for models
    /// bp's own table does not know.
    #[serde(skip)]
    pub catalog: BTreeMap<String, CatalogModel>,
    /// Where the provider came from when not from config.toml ("opencode").
    #[serde(skip)]
    pub source: Option<String>,
}

impl ProviderConfig {
    /// The window a session would use for `id`. A `models.toml` entry that
    /// names the model outright has been measured against the server and
    /// wins; otherwise the provider's own catalog says, and it beats a
    /// family glob (`glm-5.3` is 1M where `*glm-5*` says 200k).
    pub fn context_for(&self, id: &str, registry: &Registry) -> Option<u64> {
        if registry.names_outright(id) {
            return Some(registry.resolve(id).0.context);
        }
        self.catalog.get(id).and_then(|c| c.context)
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct CatalogModel {
    pub name: Option<String>,
    pub context: Option<u64>,
    pub max_output: Option<u64>,
    pub reasoning: Option<bool>,
    pub vision: Option<bool>,
}

/// What the TUI shows (`/tui` switches them); each left out is on.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TuiConfig {
    /// The model's task list above the input.
    pub todos: Option<bool>,
    /// The model's thinking in the transcript.
    pub thinking: Option<bool>,
    /// The changed lines after an edit or write.
    pub diffs: Option<bool>,
    /// Speed and memory in the status line.
    pub stats: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CompactionConfig {
    pub auto: Option<bool>,
    pub prune: Option<bool>,
    pub reserved: Option<u64>,
    /// Share of the context window at which to compact (0.1–1.0; 0.8).
    pub threshold: Option<f64>,
    /// Minutes without a turn after which a large context is compacted,
    /// while the prompt cache still holds it (30; 0 turns it off).
    pub idle_minutes: Option<u64>,
    /// Context, in tokens, below which an idle session is left alone (200000).
    pub idle_min_tokens: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LspConfig {
    pub enabled: Option<bool>,
    pub idle_shutdown_secs: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct McpServerConfig {
    #[serde(default)]
    pub command: Vec<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// On in new sessions (default true); `/mcp` switches it per session.
    pub enabled: Option<bool>,
    pub lazy: Option<bool>,
    /// Shown by `/mcp` and `bp mcp list`.
    pub description: Option<String>,
    /// How long one tool call may take (default 300 s).
    pub call_timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProfileOverride {
    pub check: Option<String>,
    pub test: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Config {
    pub model: Option<String>,
    /// The `provider/model`s `/model` and `bp models` list, in this order;
    /// every model on offer when unset. Others still work when named whole
    /// (`/model x/y`, `--model`).
    pub models: Option<Vec<String>>,
    pub small_model: Option<String>,
    pub thinking: Option<String>,
    pub max_steps: Option<u32>,
    /// `/auto`'s budget: instructions its supervisor sends before it stops (100).
    pub auto_max_turns: Option<u32>,
    pub instant_interrupt: Option<bool>,
    /// Require separate Git checkouts for general, fork and writable agents.
    pub isolate_agents: Option<bool>,
    pub doom_loop_threshold: Option<u32>,
    /// Offer the skills found in the usual folders (default on).
    pub skills: Option<bool>,
    /// Offer the providers logged in to OpenCode (default off; opt in).
    pub opencode_import: Option<bool>,
    /// Offer CC Switch's Codex providers (default off; opt in).
    pub ccswitch_import: Option<bool>,
    /// Offer the models of magpie, the local gateway (default off; opt in).
    pub magpie_import: Option<bool>,
    /// CC Switch's Claude Code entries to offer, by their name there (none
    /// by default).
    pub ccswitch_claude: Option<Vec<String>>,
    /// Format files after write and edit (default on).
    pub format: Option<bool>,
    /// The TUI's two-line summary of what the agent is doing (default on).
    pub summary: Option<bool>,
    /// The model `web_search` asks (its provider runs the search); picked
    /// from the providers when unset.
    pub search_model: Option<String>,
    /// Read the text in attached images with macOS's OCR and send it along
    /// (default on).
    pub image_ocr: Option<bool>,
    /// Memory across sessions, per project (default on).
    pub memory: Option<bool>,
    /// Every MCP server on in new sessions, whatever its own `enabled`.
    pub mcp_all_on: Option<bool>,
    /// The model the `oracle` subagent asks for a second opinion; picked
    /// from the strongest on offer when unset.
    pub oracle_model: Option<String>,
    #[serde(default)]
    pub provider: BTreeMap<String, ProviderConfig>,
    /// Lifecycle event → argv, run with the event JSON on stdin.
    #[serde(default)]
    pub hooks: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub compaction: CompactionConfig,
    #[serde(default)]
    pub tui: TuiConfig,
    #[serde(default)]
    pub lsp: LspConfig,
    #[serde(default)]
    pub mcp: BTreeMap<String, McpServerConfig>,
    #[serde(default)]
    pub profile: ProfileOverride,
}

pub fn config_dir() -> PathBuf {
    if let Ok(d) = std::env::var("BP_CONFIG_DIR") {
        return PathBuf::from(d);
    }
    dirs::home_dir().unwrap_or_default().join(".config/bp")
}

/// `~/.bp`, or `$BP_HOME`.
pub fn state_dir() -> PathBuf {
    if let Ok(d) = std::env::var("BP_HOME") {
        return PathBuf::from(d);
    }
    dirs::home_dir().unwrap_or_default().join(".bp")
}

impl Config {
    pub fn parse(text: &str) -> Result<Self> {
        Ok(toml::from_str(text)?)
    }

    fn read(path: &Path) -> Result<Option<Self>> {
        match std::fs::read_to_string(path) {
            Ok(t) => Ok(Some(
                Self::parse(&t).with_context(|| format!("parsing {}", path.display()))?,
            )),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    /// Global config, then the nearest `.bp/config.toml` from `cwd` up to
    /// the git root, field by field.
    pub fn load(cwd: &Path) -> Result<Self> {
        let mut cfg = Self::read(&config_dir().join("config.toml"))?.unwrap_or_default();
        if let Some(p) = project_config(cwd) {
            if let Some(local) = Self::read(&p)? {
                cfg.merge(local);
            }
        }
        // Standard environment-variable providers (zero-config onboarding);
        // explicit entries in config.toml always win.
        let mut env_default: Option<String> = None;
        for (name, p, default_model) in env_providers() {
            if env_default.is_none() {
                env_default = Some(format!("{name}/{default_model}"));
            }
            cfg.provider.entry(name).or_insert(p);
        }
        if cfg.model.is_none() {
            cfg.model = env_default;
        }
        // OpenCode's logins, opt-in; config.toml wins.
        if cfg.opencode_import == Some(true) {
            for (name, p) in crate::opencode::providers() {
                cfg.provider.entry(name).or_insert(p);
            }
        }
        // Accounts bp signed in to itself (`bp login opencode <name>`).
        for (name, p) in crate::opencode_accounts::providers() {
            cfg.provider.entry(name).or_insert(p);
        }
        // CC Switch's Codex entries, opt-in; a name taken already gets `-codex`.
        if cfg.ccswitch_import == Some(true) {
            for (name, p) in
                crate::ccswitch::providers(cfg.ccswitch_claude.as_deref().unwrap_or(&[]))
            {
                let name = if cfg.provider.contains_key(&name) {
                    format!("{name}-codex")
                } else {
                    name
                };
                cfg.provider.entry(name).or_insert(p);
            }
        }
        // magpie's models, opt-in; config.toml wins.
        if cfg.magpie_import == Some(true) {
            for (name, p) in crate::magpie::providers() {
                cfg.provider.entry(name).or_insert(p);
            }
        }
        let project = git_root(cwd)
            .and_then(|root| {
                std::process::Command::new("git")
                    .arg("-C")
                    .arg(root)
                    .args(["rev-list", "--max-parents=0", "HEAD"])
                    .output()
                    .ok()
            })
            .filter(|out| out.status.success())
            .map(|out| {
                String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_string()
            })
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| "global".into());
        for provider in cfg.provider.values_mut().filter(|provider| {
            provider
                .source
                .as_deref()
                .is_some_and(|source| source.starts_with("opencode"))
        }) {
            provider
                .headers
                .entry("x-opencode-project".into())
                .or_insert_with(|| project.clone());
        }
        Ok(cfg)
    }

    /// Every `provider/model` the config offers, sorted, with catalog facts
    /// where known.
    pub fn all_models(&self) -> Vec<(String, Option<&CatalogModel>)> {
        let mut out = Vec::new();
        for (p, pc) in &self.provider {
            for m in &pc.models {
                out.push((format!("{p}/{m}"), pc.catalog.get(m)));
            }
        }
        out
    }

    /// `ids` as the pickers show them: only the `models` list's, in its
    /// order, when there is one; all of them otherwise.
    pub fn listed<T>(&self, mut rows: Vec<T>, id: impl Fn(&T) -> &str) -> Vec<T> {
        let Some(list) = &self.models else {
            return rows;
        };
        rows.retain(|r| list.iter().any(|m| m == id(r)));
        rows.sort_by_key(|r| list.iter().position(|m| m == id(r)));
        rows
    }

    /// Names in the `models` list that no provider offers (typos, a
    /// provider gone).
    pub fn unlisted(&self) -> Vec<String> {
        let all: Vec<String> = self.all_models().into_iter().map(|(id, _)| id).collect();
        self.models
            .iter()
            .flatten()
            .filter(|m| !all.contains(m))
            .cloned()
            .collect()
    }

    pub fn merge(&mut self, o: Config) {
        macro_rules! take {
            ($($f:ident),*) => { $( if o.$f.is_some() { self.$f = o.$f; } )* };
        }
        take!(
            model,
            models,
            small_model,
            thinking,
            max_steps,
            auto_max_turns,
            instant_interrupt,
            isolate_agents,
            doom_loop_threshold,
            format,
            opencode_import,
            ccswitch_import,
            ccswitch_claude,
            magpie_import,
            skills,
            summary,
            search_model,
            image_ocr,
            memory,
            oracle_model,
            mcp_all_on
        );
        self.provider.extend(o.provider);
        self.hooks.extend(o.hooks);
        self.mcp.extend(o.mcp);
        macro_rules! take_tui {
            ($($f:ident),*) => { $( if o.tui.$f.is_some() { self.tui.$f = o.tui.$f; } )* };
        }
        take_tui!(todos, thinking, diffs, stats);
        if o.compaction.auto.is_some() {
            self.compaction.auto = o.compaction.auto;
        }
        if o.compaction.prune.is_some() {
            self.compaction.prune = o.compaction.prune;
        }
        if o.compaction.reserved.is_some() {
            self.compaction.reserved = o.compaction.reserved;
        }
        if o.compaction.threshold.is_some() {
            self.compaction.threshold = o.compaction.threshold;
        }
        if o.compaction.idle_minutes.is_some() {
            self.compaction.idle_minutes = o.compaction.idle_minutes;
        }
        if o.compaction.idle_min_tokens.is_some() {
            self.compaction.idle_min_tokens = o.compaction.idle_min_tokens;
        }
        if o.lsp.enabled.is_some() {
            self.lsp.enabled = o.lsp.enabled;
        }
        if o.lsp.idle_shutdown_secs.is_some() {
            self.lsp.idle_shutdown_secs = o.lsp.idle_shutdown_secs;
        }
        if o.profile.check.is_some() {
            self.profile.check = o.profile.check;
        }
        if o.profile.test.is_some() {
            self.profile.test = o.profile.test;
        }
    }

    pub fn thinking_level(&self) -> Option<ThinkingLevel> {
        self.thinking.as_deref().and_then(ThinkingLevel::parse)
    }

    /// `provider/model` → a ready model. Splits at the first `/`, since model
    /// ids may hold their own.
    pub fn resolve_model(&self, spec: &str, registry: &Registry) -> Result<Model> {
        let (pname, id) = spec
            .split_once('/')
            .ok_or_else(|| anyhow!("model must be <provider>/<model>, got {spec:?}"))?;
        let pc = self.provider.get(pname).ok_or_else(|| {
            anyhow!(
                "no provider {pname:?} in config; known: {}",
                self.provider.keys().cloned().collect::<Vec<_>>().join(", ")
            )
        })?;
        // A provider only serves the models it lists; a wrong `provider/model`
        // would otherwise reach the server and come back as a bare 400.
        if !pc.models.is_empty() && !pc.models.iter().any(|m| m == id) {
            let shown: Vec<&str> = pc.models.iter().take(30).map(String::as_str).collect();
            let more = pc.models.len().saturating_sub(shown.len());
            anyhow::bail!(
                "{pname} does not offer {id:?}; it offers: {}{}",
                shown.join(", "),
                if more > 0 {
                    format!(" (+{more} more)")
                } else {
                    String::new()
                }
            );
        }
        let api = match pc.api.as_deref() {
            None => bp_llm::Api::Chat,
            Some(a) => bp_llm::Api::parse(a).ok_or_else(|| anyhow!("provider {pname} uses api {a:?}; bp speaks openai-completions, openai-responses and anthropic"))?,
        };
        let base_url = pc
            .base_url
            .clone()
            .ok_or_else(|| anyhow!("provider {pname} has no base_url"))?;
        let api_key = pc
            .api_key_env
            .as_deref()
            .and_then(|v| std::env::var(v).ok())
            .filter(|k| !k.is_empty())
            .or_else(|| pc.api_key.clone());
        let (mut info, model_compat) = registry.resolve(id);
        info.context = pc.context_for(id, registry).unwrap_or(info.context);
        // The rest of the catalog's facts — output cap, vision, and thinking
        // for a model no `models.toml` entry knows — apply as given.
        if let Some(c) = pc.catalog.get(id) {
            info.max_output = c.max_output.unwrap_or(info.max_output);
            // An outright `models.toml` entry is the curated answer on what
            // the free tier will take. The account's catalog advertises
            // `attachment` for the free model, but the tier refuses screenshots
            // from it (they made a request 4 MiB); the entry's `vision = false`
            // stands. A family glob is only a guess, so the catalog still wins
            // there.
            if !registry.names_exactly(id) {
                info.vision = c.vision.unwrap_or(info.vision);
            }
            if !info.known {
                if let Some(r) = c.reasoning {
                    info.reasoning = r;
                    info.default_thinking = if r {
                        ThinkingLevel::High
                    } else {
                        ThinkingLevel::Off
                    };
                }
            }
        }
        let mut compat = detect_compat(pname, &base_url, id);
        if let Some(o) = &model_compat {
            compat.apply(o);
        }
        if let Some(o) = &pc.compat {
            compat.apply(o);
        }
        Ok(Model {
            provider: Provider {
                name: pname.to_string(),
                base_url,
                api_key,
                headers: pc.headers.clone(),
                api,
                codex_client: pc.codex_client == Some(true),
            },
            info,
            compat,
        })
    }

    pub fn default_model(&self) -> Result<&str> {
        self.model.as_deref().ok_or_else(|| {
            anyhow!(
                "no model configured; run `bp init` in a terminal (it finds OpenCode, CC Switch and magpie on this machine), `bp login opencode <name>`, export ANTHROPIC_API_KEY / OPENAI_API_KEY / OPENROUTER_API_KEY / DEEPSEEK_API_KEY, or set `model = \"<provider>/<model>\"` in ~/.config/bp/config.toml (`bp config`)"
            )
        })
    }
}

/// Built-in providers activated automatically when their standard API key
/// environment variable is set.
fn env_providers() -> Vec<(String, ProviderConfig, &'static str)> {
    const SPECS: &[(&str, &str, &str, &str, &[&str])] = &[
        (
            "anthropic",
            "ANTHROPIC_API_KEY",
            "anthropic",
            "https://api.anthropic.com/v1",
            &["claude-sonnet-4-6", "claude-opus-4-6", "claude-haiku-4-5"],
        ),
        (
            "openai",
            "OPENAI_API_KEY",
            "openai-responses",
            "https://api.openai.com/v1",
            &["gpt-5", "gpt-5-mini", "o4-mini"],
        ),
        (
            "openrouter",
            "OPENROUTER_API_KEY",
            "openai-completions",
            "https://openrouter.ai/api/v1",
            &[
                "anthropic/claude-sonnet-4-6",
                "openai/gpt-5",
                "deepseek/deepseek-v4.1-flash",
            ],
        ),
        (
            "deepseek",
            "DEEPSEEK_API_KEY",
            "openai-completions",
            "https://api.deepseek.com/v1",
            // The API's own list (`/models`, 2026-12-10).
            &["deepseek-flash", "deepseek-v4-pro"],
        ),
    ];
    let mut out = Vec::new();
    for &(name, env_key, api, base_url, models) in SPECS {
        if std::env::var(env_key)
            .ok()
            .is_some_and(|v| !v.trim().is_empty())
        {
            out.push((
                name.to_string(),
                ProviderConfig {
                    api: Some(api.to_string()),
                    base_url: Some(base_url.to_string()),
                    api_key: None,
                    api_key_env: Some(env_key.to_string()),
                    headers: BTreeMap::new(),
                    models: models.iter().map(|s| (*s).to_string()).collect(),
                    compat: None,
                    codex_client: None,
                    source: Some(format!("env {env_key}")),
                    catalog: BTreeMap::new(),
                },
                models[0],
            ));
        }
    }
    out
}

pub fn git_root(cwd: &Path) -> Option<PathBuf> {
    let mut d = Some(cwd);
    while let Some(dir) = d {
        if dir.join(".git").exists() {
            return Some(dir.to_path_buf());
        }
        d = dir.parent();
    }
    None
}

fn project_config(cwd: &Path) -> Option<PathBuf> {
    let stop = git_root(cwd);
    let mut d = Some(cwd);
    while let Some(dir) = d {
        let p = dir.join(".bp/config.toml");
        if p.exists() {
            return Some(p);
        }
        if Some(dir) == stop.as_deref() {
            break;
        }
        d = dir.parent();
    }
    None
}

/// Registry with `~/.config/bp/models.toml` layered over the bundled one.
pub fn registry() -> Result<Registry> {
    let r = Registry::builtin();
    let p = config_dir().join("models.toml");
    match std::fs::read_to_string(&p) {
        Ok(t) => r
            .with_overrides(&t)
            .with_context(|| format!("parsing {}", p.display())),
        Err(_) => Ok(r),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
model = "gateway/deepseek-v4.1-flash"
thinking = "high"

[provider.gateway]
api = "openai-completions"
base_url = "https://api.example.com/v1"
api_key = "sk-test"
models = ["deepseek-v4.1-flash"]

[hooks]
Stop = ["notify-hook", "Stop"]
"#;

    #[test]
    fn a_project_config_overrides_the_auto_budget() {
        let mut c = Config::parse("auto_max_turns = 100").unwrap();
        assert_eq!(c.auto_max_turns, Some(100));
        c.merge(Config::parse("auto_max_turns = 30").unwrap());
        assert_eq!(c.auto_max_turns, Some(30));
        c.merge(Config::parse("").unwrap());
        assert_eq!(c.auto_max_turns, Some(30), "unset leaves it");
    }

    #[test]
    fn a_models_list_keeps_those_in_its_order_and_names_the_ones_offered_nowhere() {
        let mut c = Config::parse(SAMPLE).unwrap();
        let rows = vec!["a/x".to_string(), "b/y".into(), "c/z".into()];
        assert_eq!(
            c.listed(rows.clone(), |r| r.as_str()),
            rows,
            "no list: all of them"
        );
        c.merge(Config::parse("models = [\"c/z\", \"a/x\", \"gone/m\"]").unwrap());
        assert_eq!(c.listed(rows, |r| r.as_str()), ["c/z", "a/x"]);
        assert_eq!(c.unlisted().iter().filter(|m| *m == "gone/m").count(), 1);
    }

    #[test]
    fn resolves_the_default_model() {
        let c = Config::parse(SAMPLE).unwrap();
        let m = c
            .resolve_model(c.default_model().unwrap(), &Registry::builtin())
            .unwrap();
        assert_eq!(m.label(), "gateway/deepseek-v4.1-flash");
        assert_eq!(m.provider.api_key.as_deref(), Some("sk-test"));
        assert!(m.compat.reasoning_on_assistant);
        assert_eq!(c.hooks["Stop"][0], "notify-hook");
    }

    #[test]
    fn a_model_the_provider_does_not_offer_is_rejected() {
        let c = Config::parse(SAMPLE).unwrap();
        let e = c
            .resolve_model("gateway/nope", &Registry::builtin())
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("does not offer") && e.contains("deepseek-v4.1-flash"),
            "{e}"
        );
    }

    #[test]
    fn missing_model_guides_to_env_or_config() {
        let e = Config::default().default_model().unwrap_err().to_string();
        assert!(e.contains("ANTHROPIC_API_KEY") && e.contains("bp config"), "{e}");
    }

    #[test]
    fn env_var_providers_activate_without_config_and_importers_default_off() {
        let dir = tempfile::tempdir().unwrap();
        let _g = crate::session::tests_env::home(dir.path());
        let prev_cfg = std::env::var_os("BP_CONFIG_DIR");
        let prev_key = std::env::var_os("DEEPSEEK_API_KEY");
        unsafe {
            std::env::set_var("BP_CONFIG_DIR", dir.path());
            std::env::set_var("DEEPSEEK_API_KEY", "sk-env-test");
        }
        let loaded = Config::load(dir.path()).unwrap();
        unsafe {
            match prev_cfg {
                Some(v) => std::env::set_var("BP_CONFIG_DIR", v),
                None => std::env::remove_var("BP_CONFIG_DIR"),
            }
            match prev_key {
                Some(v) => std::env::set_var("DEEPSEEK_API_KEY", v),
                None => std::env::remove_var("DEEPSEEK_API_KEY"),
            }
        }
        assert!(loaded.provider.contains_key("deepseek"));
        assert!(loaded.model.is_some());
        assert_ne!(loaded.opencode_import, Some(true));
        assert_ne!(loaded.ccswitch_import, Some(true));
    }

    #[test]
    fn model_ids_may_contain_slashes() {
        let c =
            Config::parse("[provider.or]\nbase_url = \"https://openrouter.ai/api/v1\"\n").unwrap();
        let m = c
            .resolve_model("or/deepseek/deepseek-v4.1-flash", &Registry::builtin())
            .unwrap();
        assert_eq!(m.info.id, "deepseek/deepseek-v4.1-flash");
        assert!(m.info.known);
    }

    #[test]
    fn the_provider_catalog_wins_over_a_family_glob() {
        let mut c = Config::parse(
            "[provider.oc]\nbase_url = \"https://opencode.ai/zen/v1\"\nmodels = [\"glm-5.3\"]\n",
        )
        .unwrap();
        c.provider.get_mut("oc").unwrap().catalog.insert(
            "glm-5.3".into(),
            CatalogModel {
                context: Some(1_000_000),
                max_output: Some(131_072),
                reasoning: Some(true),
                vision: Some(true),
                name: None,
            },
        );
        let m = c.resolve_model("oc/glm-5.3", &Registry::builtin()).unwrap();
        // `*glm-5*` would give the family's 200k; the provider knows better.
        assert!(m.info.known);
        assert_eq!((m.info.context, m.info.max_output), (1_000_000, 131_072));
        assert!(m.info.vision);
    }

    #[test]
    fn an_outright_entry_keeps_the_window_the_catalog_understates() {
        let mut c = Config::parse(
            "[provider.oc]\nbase_url = \"https://opencode.ai/zen/v1\"\nmodels = [\"deepseek-v4.1-flash-free\"]\n",
        )
        .unwrap();
        c.provider.get_mut("oc").unwrap().catalog.insert(
            "deepseek-v4.1-flash-free".into(),
            CatalogModel {
                context: Some(200_000),
                max_output: Some(32_000),
                reasoning: Some(true),
                vision: Some(true),
                name: None,
            },
        );
        let m = c
            .resolve_model("oc/deepseek-v4.1-flash-free", &Registry::builtin())
            .unwrap();
        // models.toml names this model outright, so its entry wins over the
        // catalog's understated 200k — and it is the window bp settled on, whose
        // 0.8 compaction point (160,000) keeps a turn inside what a free
        // request may still spend. The entry's `vision = false` wins too:
        // the free tier does not take screenshots from this model, whatever the
        // account's catalog advertises.
        assert_eq!(m.info.context, 200_000);
        assert_eq!(m.info.max_output, 32_000);
        assert!(!m.info.vision);
    }
}

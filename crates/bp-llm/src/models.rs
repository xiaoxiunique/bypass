//! Model families and the per-provider quirks of OpenAI-compatible endpoints.
//!
//! A model's capabilities come from the bundled `models.toml`, matched by
//! model id, so the same model gets the same treatment whichever gateway
//! serves it. Provider-specific wire quirks come from the provider id and
//! base URL. User config can override either.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThinkingLevel {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    Max,
}

impl ThinkingLevel {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.trim().to_ascii_lowercase().as_str() {
            "off" | "none" | "disabled" => Self::Off,
            "minimal" => Self::Minimal,
            "low" => Self::Low,
            "medium" => Self::Medium,
            "high" => Self::High,
            "max" | "xhigh" => Self::Max,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Max => "max",
        }
    }
}

/// The wire protocol a provider speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Api {
    /// OpenAI Chat Completions.
    #[default]
    Chat,
    /// OpenAI Responses (Codex's `wire_api = "responses"`).
    Responses,
    /// Anthropic Messages (`/v1/messages`).
    Anthropic,
}

impl Api {
    /// From a config's `api` value; `None` for one bp does not speak.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "openai-completions" | "openai" | "chat" | "chat-completions" => Some(Api::Chat),
            "openai-responses" | "responses" => Some(Api::Responses),
            "anthropic" | "anthropic-messages" => Some(Api::Anthropic),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingFormat {
    /// `reasoning_effort: <level>`
    #[default]
    OpenAi,
    /// `thinking: {type: enabled|disabled}` plus optional `reasoning_effort`.
    Deepseek,
    /// `thinking: {type, clear_thinking: false}`
    Zai,
    /// Top-level `enable_thinking: bool`.
    Qwen,
    /// `chat_template_kwargs: {enable_thinking, preserve_thinking}`
    QwenTemplate,
    /// `reasoning: {effort}`
    OpenRouter,
    /// Anthropic: `thinking: {type: adaptive}` and `output_config.effort`
    /// (Claude 4.6 and later; required by some 5.x).
    AnthropicAdaptive,
    /// Anthropic: `thinking: {type: enabled, budget_tokens}` (Haiku 4.5
    /// and older Claude), the level's wire value the budget.
    AnthropicBudget,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MaxTokensField {
    MaxTokens,
    #[default]
    MaxCompletionTokens,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ToolIdStyle {
    #[default]
    Default,
    /// Mistral: nine alphanumerics.
    Mistral9,
    Max40,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SchemaStyle {
    #[default]
    Default,
    /// Kimi rejects `$ref` nodes with siblings and tuple `items`.
    NoRefSiblings,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Compat {
    pub supports_store: bool,
    pub supports_developer_role: bool,
    pub supports_reasoning_effort: bool,
    pub max_tokens_field: MaxTokensField,
    pub thinking_format: ThinkingFormat,
    /// DeepSeek: every assistant message must carry `reasoning_content`,
    /// even if empty.
    pub reasoning_on_assistant: bool,
    pub requires_tool_result_name: bool,
    pub requires_assistant_after_tool: bool,
    pub supports_usage_in_streaming: bool,
    pub supports_finish_reason: bool,
    pub supports_strict: bool,
    pub anthropic_cache_control: bool,
    pub tool_id_style: ToolIdStyle,
    pub schema_style: SchemaStyle,
    pub zai_tool_stream: bool,
    pub session_affinity_header: Option<String>,
}

impl Default for Compat {
    fn default() -> Self {
        Compat {
            supports_store: true,
            supports_developer_role: true,
            supports_reasoning_effort: true,
            max_tokens_field: MaxTokensField::MaxCompletionTokens,
            thinking_format: ThinkingFormat::OpenAi,
            reasoning_on_assistant: false,
            requires_tool_result_name: false,
            requires_assistant_after_tool: false,
            supports_usage_in_streaming: true,
            supports_finish_reason: true,
            supports_strict: false,
            anthropic_cache_control: false,
            tool_id_style: ToolIdStyle::Default,
            schema_style: SchemaStyle::Default,
            zai_tool_stream: false,
            session_affinity_header: None,
        }
    }
}

/// Field-by-field overrides from `models.toml` or user config.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompatOverride {
    pub supports_store: Option<bool>,
    pub supports_developer_role: Option<bool>,
    pub supports_reasoning_effort: Option<bool>,
    pub max_tokens_field: Option<MaxTokensField>,
    pub thinking_format: Option<ThinkingFormat>,
    pub reasoning_on_assistant: Option<bool>,
    pub requires_tool_result_name: Option<bool>,
    pub requires_assistant_after_tool: Option<bool>,
    pub supports_usage_in_streaming: Option<bool>,
    pub supports_finish_reason: Option<bool>,
    pub supports_strict: Option<bool>,
    pub anthropic_cache_control: Option<bool>,
    pub tool_id_style: Option<ToolIdStyle>,
    pub schema_style: Option<SchemaStyle>,
    pub zai_tool_stream: Option<bool>,
    pub session_affinity_header: Option<String>,
}

impl Compat {
    pub fn apply(&mut self, o: &CompatOverride) {
        macro_rules! set {
            ($($f:ident),*) => { $( if let Some(v) = o.$f.clone() { self.$f = v; } )* };
        }
        set!(
            supports_store,
            supports_developer_role,
            supports_reasoning_effort,
            max_tokens_field,
            thinking_format,
            reasoning_on_assistant,
            requires_tool_result_name,
            requires_assistant_after_tool,
            supports_usage_in_streaming,
            supports_finish_reason,
            supports_strict,
            anthropic_cache_control,
            tool_id_style,
            schema_style,
            zai_tool_stream
        );
        if let Some(h) = &o.session_affinity_header {
            self.session_affinity_header = Some(h.clone());
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sampling {
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub top_k: Option<u32>,
}

/// List price, in USD per million tokens. A cache price left out is the
/// input price.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Price {
    pub input: f64,
    pub output: f64,
    pub cache_read: Option<f64>,
    pub cache_write: Option<f64>,
    /// A request whose prompt is longer than `above` tokens costs `long`.
    pub above: Option<u64>,
    pub long: Option<Box<Price>>,
}

impl Price {
    /// What one request cost, in USD.
    pub fn cost(&self, u: &bp_types::Usage) -> f64 {
        if let (Some(above), Some(long)) = (self.above, &self.long) {
            if u.input + u.cache_read + u.cache_write > above {
                return long.cost(u);
            }
        }
        let read = self.cache_read.unwrap_or(self.input);
        let write = self.cache_write.unwrap_or(self.input);
        (u.input as f64 * self.input + u.output as f64 * self.output + u.cache_read as f64 * read + u.cache_write as f64 * write) / 1e6
    }

    /// What `tokens` cost at the full input price beyond the cache price,
    /// in a request of `prompt` tokens.
    pub fn missed(&self, tokens: u64, prompt: u64) -> f64 {
        if let (Some(above), Some(long)) = (self.above, &self.long) {
            if prompt > above {
                return long.missed(tokens, prompt);
            }
        }
        tokens as f64 * (self.input - self.cache_read.unwrap_or(self.input)) / 1e6
    }

    /// Net USD saved (or spent, if negative) by prompt caching on this request:
    /// cache-read discount minus any cache-write surcharge over base input.
    pub fn cache_net_savings(&self, u: &bp_types::Usage) -> f64 {
        let prompt = u.input + u.cache_read + u.cache_write;
        if let (Some(above), Some(long)) = (self.above, &self.long) {
            if prompt > above {
                return long.cache_net_savings(u);
            }
        }
        let read_saved = u.cache_read as f64 * (self.input - self.cache_read.unwrap_or(self.input));
        let write_extra = u.cache_write as f64 * (self.cache_write.unwrap_or(self.input) - self.input).max(0.0);
        (read_saved - write_extra) / 1e6
    }
}

/// "$0.42", "$0.0031", "$12.30".
pub fn dollars(usd: f64) -> String {
    if usd < 0.01 { format!("${usd:.4}") } else { format!("${usd:.2}") }
}

/// One `[[model]]` entry of `models.toml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelEntry {
    /// Glob over the lowercased model id; the longest matching pattern wins.
    #[serde(rename = "match")]
    pub pattern: String,
    pub context: Option<u64>,
    pub max_output: Option<u64>,
    pub reasoning: Option<bool>,
    pub vision: Option<bool>,
    pub default_thinking: Option<String>,
    /// Level → wire value. A level missing from the map is unsupported.
    pub thinking_levels: Option<BTreeMap<String, String>>,
    pub prompt: Option<String>,
    pub edit_tool: Option<String>,
    pub sampling: Option<Sampling>,
    pub compat: Option<CompatOverride>,
    /// Minutes idle before the TUI compacts a large context, ahead of the
    /// provider's prompt cache expiring (0: never). Beats `[compaction]
    /// idle_minutes` for this model.
    pub idle_compact_minutes: Option<u64>,
}

/// One `[[price]]` entry: a list price for the model ids it matches, apart
/// from `[[model]]` so that one family's members can be priced apart.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PriceEntry {
    #[serde(rename = "match")]
    pub pattern: String,
    pub input: f64,
    pub output: f64,
    pub cache_read: Option<f64>,
    pub cache_write: Option<f64>,
    pub above: Option<u64>,
    pub long: Option<Price>,
}

#[derive(Debug, Deserialize)]
struct ModelsFile {
    #[serde(default)]
    model: Vec<ModelEntry>,
    #[serde(default)]
    price: Vec<PriceEntry>,
}

/// Everything bp knows about a model, resolved.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelInfo {
    pub id: String,
    pub context: u64,
    pub max_output: u64,
    pub reasoning: bool,
    pub vision: bool,
    pub default_thinking: ThinkingLevel,
    pub thinking_levels: BTreeMap<ThinkingLevel, String>,
    pub prompt: String,
    pub edit_tool: String,
    pub sampling: Sampling,
    /// List price, when known.
    pub price: Option<Price>,
    /// Whether some `models.toml` entry matched.
    pub known: bool,
    /// Its entry's `idle_compact_minutes`, when it has one.
    pub idle_compact_minutes: Option<u64>,
}

impl ModelInfo {
    /// The level actually sent: `want` when supported, else the model's
    /// default, else off.
    pub fn effective_thinking(&self, want: Option<ThinkingLevel>) -> ThinkingLevel {
        if !self.reasoning {
            return ThinkingLevel::Off;
        }
        let want = want.unwrap_or(self.default_thinking);
        if want == ThinkingLevel::Off || self.thinking_levels.is_empty() || self.thinking_levels.contains_key(&want) {
            return want;
        }
        // Nearest supported level at or above, else the highest below.
        let above = self.thinking_levels.keys().copied().filter(|l| *l >= want && *l != ThinkingLevel::Off).min();
        above
            .or_else(|| self.thinking_levels.keys().copied().filter(|l| *l != ThinkingLevel::Off).max())
            .unwrap_or(ThinkingLevel::Off)
    }
}

pub const BUILTIN_MODELS: &str = include_str!("../models.toml");

#[derive(Debug, Clone)]
pub struct Registry {
    entries: Vec<ModelEntry>,
    prices: Vec<PriceEntry>,
}

impl Registry {
    pub fn builtin() -> Self {
        let f: ModelsFile = toml::from_str(BUILTIN_MODELS).expect("bundled models.toml parses");
        Registry { entries: f.model, prices: f.price }
    }

    /// User entries are consulted before the bundled ones at equal
    /// specificity.
    pub fn with_overrides(mut self, text: &str) -> anyhow::Result<Self> {
        let f: ModelsFile = toml::from_str(text)?;
        let mut entries = f.model;
        entries.extend(self.entries);
        self.entries = entries;
        let mut prices = f.price;
        prices.extend(self.prices);
        self.prices = prices;
        Ok(self)
    }

    fn price(&self, id: &str) -> Option<Price> {
        let id = id.to_ascii_lowercase();
        let mut best: Option<&PriceEntry> = None;
        for e in &self.prices {
            if glob_match(&e.pattern.to_ascii_lowercase(), &id) && best.is_none_or(|b| specificity(&e.pattern) > specificity(&b.pattern)) {
                best = Some(e);
            }
        }
        best.map(|e| Price { input: e.input, output: e.output, cache_read: e.cache_read, cache_write: e.cache_write, above: e.above, long: e.long.clone().map(Box::new) })
    }

    fn best(&self, id: &str) -> Option<&ModelEntry> {
        let id = id.to_ascii_lowercase();
        let mut best: Option<&ModelEntry> = None;
        for e in &self.entries {
            if glob_match(&e.pattern.to_ascii_lowercase(), &id) {
                let better = match best {
                    None => true,
                    Some(b) => specificity(&e.pattern) > specificity(&b.pattern),
                };
                if better {
                    best = Some(e);
                }
            }
        }
        best
    }

    /// Whether a `models.toml` entry names this model outright, rather than
    /// matching it through a family glob. An outright entry is the curated
    /// answer; a glob is a guess the provider's own catalog may correct.
    pub fn names_exactly(&self, id: &str) -> bool {
        let id = id.to_ascii_lowercase();
        self.entries
            .iter()
            .any(|e| e.pattern.to_ascii_lowercase() == id)
    }

    pub fn resolve(&self, id: &str) -> (ModelInfo, Option<CompatOverride>) {
        let e = self.best(id);
        let reasoning = e.and_then(|e| e.reasoning).unwrap_or(false);
        let mut levels = BTreeMap::new();
        if let Some(map) = e.and_then(|e| e.thinking_levels.as_ref()) {
            for (k, v) in map {
                if let Some(l) = ThinkingLevel::parse(k) {
                    levels.insert(l, v.clone());
                }
            }
        }
        let default_thinking = e
            .and_then(|e| e.default_thinking.as_deref())
            .and_then(ThinkingLevel::parse)
            .unwrap_or(if reasoning { ThinkingLevel::High } else { ThinkingLevel::Off });
        let info = ModelInfo {
            id: id.to_string(),
            context: e.and_then(|e| e.context).unwrap_or(128_000),
            max_output: e.and_then(|e| e.max_output).unwrap_or(32_000),
            reasoning,
            vision: e.and_then(|e| e.vision).unwrap_or(false),
            default_thinking,
            thinking_levels: levels,
            prompt: e.and_then(|e| e.prompt.clone()).unwrap_or_else(|| prompt_for(id).to_string()),
            edit_tool: e.and_then(|e| e.edit_tool.clone()).unwrap_or_else(|| edit_tool_for(id).to_string()),
            sampling: e.and_then(|e| e.sampling.clone()).unwrap_or_default(),
            price: self.price(id),
            known: e.is_some(),
            idle_compact_minutes: e.and_then(|e| e.idle_compact_minutes),
        };
        (info, e.and_then(|e| e.compat.clone()))
    }

    /// Whether a `[[model]]` entry names this exact id, with no wildcard.
    /// Such an entry is a deliberate statement about one model, so it
    /// outranks a provider's own catalog for the window; a glob over a
    /// whole family stays a guess and yields to the catalog.
    pub fn names_outright(&self, id: &str) -> bool {
        let id = id.to_ascii_lowercase();
        self.entries.iter().any(|e| !e.pattern.contains(['*', '?']) && e.pattern.to_ascii_lowercase() == id)
    }
}

fn specificity(pattern: &str) -> usize {
    pattern.chars().filter(|c| *c != '*' && *c != '?').count()
}

/// `*` and `?` glob over plain strings.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let (mut star, mut mark) = (None, 0);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// OpenCode's `session/system.ts` `provider()` selection, by model id.
pub fn prompt_for(id: &str) -> &'static str {
    let l = id.to_ascii_lowercase();
    if l.contains("gpt-4") || l.contains("o1") || l.contains("o3") {
        "beast"
    } else if l.contains("gpt") && l.contains("codex") {
        "codex"
    } else if l.contains("gpt") {
        "gpt"
    } else if l.contains("gemini-") {
        "gemini"
    } else if l.contains("claude") {
        "anthropic"
    } else if l.contains("kimi") {
        "kimi"
    } else {
        "default"
    }
}

/// OpenCode's `tool/registry.ts` `usePatch`: GPT models (not oss, not gpt-4)
/// get `apply_patch`, everyone else `edit`/`write`.
pub fn edit_tool_for(id: &str) -> &'static str {
    let l = id.to_ascii_lowercase();
    if l.contains("gpt-") && !l.contains("oss") && !l.contains("gpt-4") {
        "apply_patch"
    } else {
        "edit"
    }
}

/// Compat from the provider id and base URL (layer 1) and the model id
/// (layer 2). Provider-bound fields only come from layer 1.
pub fn detect_compat(provider: &str, base_url: &str, model_id: &str) -> Compat {
    let p = provider.to_ascii_lowercase();
    let url = base_url.to_ascii_lowercase();
    let m = model_id.to_ascii_lowercase();
    let mut c = Compat::default();

    let is = |needle: &str| p.contains(needle) || url.contains(needle);
    let deepseek_host = is("deepseek");
    let moonshot_host = is("moonshot") || is("kimi");
    let zai_host = is("z.ai") || is("zai") || is("zhipu") || is("bigmodel");
    let dashscope_host = is("dashscope") || is("aliyuncs") || is("alibaba");
    let openrouter = is("openrouter");
    let openai_host = url.contains("api.openai.com");

    // Layer 1: the host.
    if !openai_host {
        // Third-party gateways rarely know `store` or the developer role.
        c.supports_store = false;
        c.supports_developer_role = openrouter && (m.starts_with("openai/") || m.starts_with("anthropic/"));
        c.max_tokens_field = MaxTokensField::MaxTokens;
    }
    // OpenCode Zen/Go route and cache by conversation, and refuse requests
    // without one (opencode.ai/docs/go, "Where can I use it?"). Its session id
    // — with the shape its servers demand — is set in `opencode_headers`; a
    // second `x-opencode-session` header here would get the call rejected.
    if openrouter {
        c.thinking_format = ThinkingFormat::OpenRouter;
        c.session_affinity_header = Some("x-session-id".into());
        c.anthropic_cache_control = m.starts_with("anthropic/");
    }
    if deepseek_host {
        c.thinking_format = ThinkingFormat::Deepseek;
    }
    if moonshot_host {
        c.thinking_format = ThinkingFormat::Deepseek;
        c.supports_reasoning_effort = false;
        c.supports_strict = false;
    }
    if zai_host {
        c.thinking_format = ThinkingFormat::Zai;
        c.zai_tool_stream = true;
    }
    if dashscope_host {
        c.thinking_format = ThinkingFormat::Qwen;
    }

    // Layer 2: the model family, whoever serves it.
    if m.contains("deepseek") {
        c.reasoning_on_assistant = true;
        if !openrouter {
            c.thinking_format = ThinkingFormat::Deepseek;
        }
    }
    if m.contains("kimi") || m.contains("moonshot") {
        c.schema_style = SchemaStyle::NoRefSiblings;
        c.supports_reasoning_effort = false;
        if !openrouter {
            c.thinking_format = ThinkingFormat::Deepseek;
        }
    }
    if m.contains("glm") && !openrouter {
        c.thinking_format = ThinkingFormat::Zai;
    }
    if m.contains("qwen") && !openrouter && !dashscope_host {
        c.thinking_format = ThinkingFormat::QwenTemplate;
    }
    if ["mistral", "devstral", "codestral", "pixtral", "mixtral"].iter().any(|x| m.contains(x)) {
        c.tool_id_style = ToolIdStyle::Mistral9;
        c.requires_assistant_after_tool = true;
    }
    if openai_host {
        c.tool_id_style = ToolIdStyle::Max40;
    }
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prices_match_apart_from_families_and_switch_for_long_prompts() {
        let r = Registry::builtin();
        let sol = r.resolve("gpt-5.6-sol").0.price.unwrap();
        let luna = r.resolve("gpt-5.6-luna").0.price.unwrap();
        assert!(luna.input < sol.input);
        let u = |input, cache_read| bp_types::Usage { input, output: 1_000_000, cache_read, ..Default::default() };
        assert!((sol.cost(&u(200_000, 0)) - 20.8).abs() < 1e-9);
        // 300k of prompt is past 272k: every token at the long price.
        assert!((sol.cost(&u(100_000, 200_000)) - (0.8 + 0.16 + 30.0)).abs() < 1e-9);
        assert!((sol.missed(100_000, 200_000) - 0.36).abs() < 1e-9);
        assert!((sol.missed(100_000, 300_000) - 0.72).abs() < 1e-9);
        assert!(r.resolve("claude-opus-5").0.price.unwrap().input > r.resolve("claude-opus-5-5").0.price.unwrap().input);
        assert!(r.resolve("some-unknown-model").0.price.is_none());
        assert_eq!(dollars(0.4249), "$0.42");
        assert_eq!(dollars(0.00312), "$0.0031");
    }

    #[test]
    fn claude_context_windows() {
        let r = Registry::builtin();
        let ctx = |id: &str| {
            let (m, _) = r.resolve(id);
            (m.context, m.max_output, m.default_thinking)
        };
        assert_eq!(ctx("claude-opus-5-5"), (1_000_000, 128_000, ThinkingLevel::Medium));
        assert_eq!(ctx("claude-opus-5").0, 1_000_000);
        assert_eq!(ctx("claude-opus-4-8").0, 1_000_000);
        assert_eq!(ctx("claude-sonnet-5").0, 1_000_000);
        assert_eq!(ctx("claude-haiku-4-5-20251001").0, 200_000);
        assert_eq!(ctx("claude-sonnet-4-6").0, 200_000);
        assert_eq!(ctx("gpt-5.6-sol").0, 1_050_000);
        assert_eq!(ctx("gpt-5.6-terra").1, 128_000);
        assert_eq!(ctx("gpt-5.5").0, 272_000);
    }

    #[test]
    fn deepseek_behind_a_gateway_still_gets_deepseek_quirks() {
        let c = detect_compat("gateway", "https://api.example.com/v1", "deepseek-v4.1-flash");
        assert!(c.reasoning_on_assistant);
        assert_eq!(c.thinking_format, ThinkingFormat::Deepseek);
        assert_eq!(c.max_tokens_field, MaxTokensField::MaxTokens);
        assert!(!c.supports_store);
        assert!(!c.supports_developer_role);
    }

    #[test]
    fn openai_keeps_the_defaults() {
        let c = detect_compat("openai", "https://api.openai.com/v1", "gpt-5");
        assert!(c.supports_store);
        assert_eq!(c.max_tokens_field, MaxTokensField::MaxCompletionTokens);
        assert_eq!(c.tool_id_style, ToolIdStyle::Max40);
    }

    #[test]
    fn registry_resolves_the_default_model() {
        let r = Registry::builtin();
        let (m, _) = r.resolve("deepseek-v4.1-flash");
        assert!(m.known);
        assert_eq!(m.context, 1_000_000);
        assert!(m.reasoning);
        assert!(m.vision);
        assert_eq!(m.default_thinking, ThinkingLevel::Medium);
        assert_eq!(m.thinking_levels.get(&ThinkingLevel::Medium).map(String::as_str), Some(""), "the API's own effort");
        assert_eq!(m.prompt, "default");
        assert_eq!(m.edit_tool, "edit");
        assert_eq!(m.sampling, Sampling::default());
        assert_eq!(m.thinking_levels.get(&ThinkingLevel::Off).map(String::as_str), Some("disabled"));
        // DeepSeek's own API names the same model `deepseek-flash`.
        let (f, _) = r.resolve("deepseek-flash");
        assert!(f.known && f.reasoning && f.vision);
        assert_eq!((f.context, f.default_thinking), (1_048_576, ThinkingLevel::Medium));
        assert!(!r.resolve("deepseek-v4-flash").0.vision, "a v4 flash is not taken for it");
    }

    #[test]
    fn unsupported_thinking_level_snaps_to_a_supported_one() {
        let r = Registry::builtin();
        let (m, _) = r.resolve("deepseek-v4-pro");
        assert_eq!(m.effective_thinking(Some(ThinkingLevel::Low)), ThinkingLevel::Medium);
        assert_eq!(m.effective_thinking(Some(ThinkingLevel::High)), ThinkingLevel::High);
        assert_eq!(m.effective_thinking(None), ThinkingLevel::Medium);
    }

    #[test]
    fn unknown_model_falls_back() {
        let (m, _) = Registry::builtin().resolve("some-new-model");
        assert!(!m.known);
        assert_eq!(m.prompt, "default");
        assert_eq!(m.effective_thinking(Some(ThinkingLevel::High)), ThinkingLevel::Off);
    }

    #[test]
    fn prompt_and_edit_selection_follow_opencode() {
        assert_eq!(prompt_for("kimi-k2.6"), "kimi");
        assert_eq!(prompt_for("glm-5.2"), "default");
        assert_eq!(prompt_for("gpt-5.6-codex"), "codex");
        assert_eq!(edit_tool_for("gpt-5.6"), "apply_patch");
        assert_eq!(edit_tool_for("gpt-oss-120b"), "edit");
        assert_eq!(edit_tool_for("gpt-4.1"), "edit");
    }

    #[test]
    fn glob() {
        assert!(glob_match("deepseek-v4.1-flash*", "deepseek-v4.1-flash"));
        assert!(glob_match("*kimi-k2*", "moonshotai/kimi-k2.5"));
        assert!(!glob_match("deepseek-v4.1*", "deepseek-v4-flash"));
    }
}

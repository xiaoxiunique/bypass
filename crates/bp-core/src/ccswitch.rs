//! Providers from CC Switch (`~/.cc-switch/cc-switch.db`): its Codex
//! entries (app `codex`: a Codex `config.toml` naming a base URL and wire
//! API, plus an `auth.json` with the key), all of them; and the Claude Code
//! entries (app `claude`: `ANTHROPIC_*` variables, spoken over Anthropic
//! Messages) named in `ccswitch_claude`. Read at every start, so a key
//! renewed in CC Switch shows up here; keys stay in its database.
//!
//! An entry names a model or a few; the relay behind it usually serves more.
//! Its `/models` list is cached under ~/.bp/cache and refreshed in the
//! background, as with OpenCode's console.

use crate::config::ProviderConfig;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

fn db_path() -> PathBuf {
    std::env::var_os("CC_SWITCH_DB_PATH").map(PathBuf::from).unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join(".cc-switch/cc-switch.db"))
}

fn cache_path() -> PathBuf {
    crate::config::state_dir().join("cache/cc-switch-models.json")
}

/// One Codex entry, as bp uses it.
#[derive(Debug, Clone, PartialEq)]
struct Entry {
    name: String,
    base_url: String,
    api: &'static str,
    key: Option<String>,
    /// The key goes as a bearer token (else as `x-api-key`, Anthropic's).
    bearer: bool,
    /// The models the entry names.
    models: Vec<String>,
}

/// `Relay` → `relay`, `my proxy copy` → `my-proxy-copy`.
fn slug(name: &str) -> String {
    let s: String = name.trim().to_lowercase().chars().map(|c| if c.is_alphanumeric() { c } else { '-' }).collect();
    s.split('-').filter(|p| !p.is_empty()).collect::<Vec<_>>().join("-")
}

/// A Codex entry's settings: `{"auth": {...}, "config": "<toml>"}`.
fn entry(name: &str, settings: &str) -> Option<Entry> {
    let v: Value = serde_json::from_str(settings).ok()?;
    let cfg: toml::Table = v["config"].as_str()?.parse().ok()?;
    let which = cfg.get("model_provider")?.as_str()?;
    let p = cfg.get("model_providers")?.get(which)?;
    let base_url = p.get("base_url")?.as_str()?.trim_end_matches('/').to_string();
    let api = match p.get("wire_api").and_then(|w| w.as_str()).unwrap_or("responses") {
        "chat" => "openai-completions",
        _ => "openai-responses",
    };
    let key = p
        .get("env_key")
        .and_then(|k| k.as_str())
        .and_then(|k| v["auth"][k].as_str().map(str::to_string).or_else(|| std::env::var(k).ok()))
        .or_else(|| v["auth"]["OPENAI_API_KEY"].as_str().map(str::to_string))
        .filter(|k| !k.is_empty());
    let models = cfg.get("model").and_then(|m| m.as_str()).map(|m| vec![m.to_string()]).unwrap_or_default();
    Some(Entry { name: slug(name), base_url, api, key, bearer: true, models })
}

/// A Claude Code entry's settings: `{"env": {"ANTHROPIC_BASE_URL", ...}}`.
/// `ANTHROPIC_API_KEY` goes as `x-api-key`, `ANTHROPIC_AUTH_TOKEN` as a
/// bearer token, as Claude Code sends them.
fn claude_entry(name: &str, settings: &str) -> Option<Entry> {
    let v: Value = serde_json::from_str(settings).ok()?;
    let env = v["env"].as_object()?;
    let get = |k: &str| env.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
    let base_url = get("ANTHROPIC_BASE_URL").unwrap_or_else(|| "https://api.anthropic.com".into()).trim_end_matches('/').to_string();
    let (key, bearer) = match (get("ANTHROPIC_API_KEY"), get("ANTHROPIC_AUTH_TOKEN")) {
        (Some(k), _) => (Some(k), false),
        (None, Some(t)) => (Some(t), true),
        _ => (None, false),
    };
    // `claude-opus-5-5[1M]`: Claude Code's mark for the long context.
    let mut models: Vec<String> = env
        .iter()
        .filter(|(k, _)| k.starts_with("ANTHROPIC_") && k.ends_with("_MODEL") || *k == "ANTHROPIC_MODEL")
        .filter_map(|(_, v)| v.as_str())
        .map(|m| m.split('[').next().unwrap_or(m).trim().to_string())
        .filter(|m| !m.is_empty())
        .collect();
    models.sort();
    models.dedup();
    // The model Claude Code runs (`ANTHROPIC_MODEL`) first: the one to offer as a default.
    let main = get("ANTHROPIC_MODEL").or_else(|| get("ANTHROPIC_DEFAULT_SONNET_MODEL")).map(|m| m.split('[').next().unwrap_or(&m).trim().to_string());
    if let Some(i) = main.and_then(|m| models.iter().position(|x| *x == m)) {
        let m = models.remove(i);
        models.insert(0, m);
    }
    Some(Entry { name: slug(name), base_url, api: "anthropic", key, bearer, models })
}

/// The Codex entries, and the Claude ones named in `claude` (by their
/// name in CC Switch), read-only (CC Switch may be running). A Claude
/// entry whose name a Codex one took gets `-claude`.
fn entries(claude: &[String]) -> Vec<Entry> {
    let path = db_path();
    if !path.exists() {
        return Vec::new();
    }
    let Ok(db) = rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX) else { return Vec::new() };
    let Ok(mut st) = db.prepare("SELECT app_type, name, settings_config FROM providers WHERE app_type IN ('codex', 'claude') ORDER BY app_type DESC, sort_index, name") else { return Vec::new() };
    let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)));
    let mut out: Vec<Entry> = Vec::new();
    for (app, name, settings) in rows.into_iter().flatten().flatten() {
        let e = match app.as_str() {
            "codex" => entry(&name, &settings),
            _ if claude.iter().any(|c| c.trim() == name) => claude_entry(&name, &settings).map(|mut e| {
                if out.iter().any(|o| o.name == e.name) {
                    e.name = format!("{}-claude", e.name);
                }
                e
            }),
            _ => None,
        };
        if let Some(e) = e.filter(|e| e.key.is_some()) {
            if !out.iter().any(|o| o.name == e.name) {
                out.push(e);
            }
        }
    }
    out
}

/// The names of CC Switch's Claude Code entries, for `bp init` to offer.
pub fn claude_names() -> Vec<String> {
    let Ok(db) = rusqlite::Connection::open_with_flags(db_path(), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX) else { return Vec::new() };
    let Ok(mut st) = db.prepare("SELECT name FROM providers WHERE app_type = 'claude' ORDER BY sort_index, name") else { return Vec::new() };
    st.query_map([], |r| r.get::<_, String>(0)).into_iter().flatten().flatten().collect()
}

/// Each entry's provider and the model it names (what the user chose in
/// CC Switch), for a default model.
pub fn named_models(claude: &[String]) -> Vec<(String, String)> {
    entries(claude).into_iter().filter_map(|e| Some((e.name, e.models.into_iter().next()?))).collect()
}

fn read_cache() -> Value {
    std::fs::read_to_string(cache_path()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null)
}

/// CC Switch's providers (see `entries`), under their names; the models
/// are the relay's list when cached, plus the ones the entry names.
pub fn providers(claude: &[String]) -> BTreeMap<String, ProviderConfig> {
    let cache = read_cache();
    let mut out = BTreeMap::new();
    for e in entries(claude) {
        let mut models: Vec<String> = cache[&e.name]["models"].as_array().into_iter().flatten().filter_map(|m| m.as_str().map(str::to_string)).collect();
        for m in &e.models {
            if !models.contains(m) {
                models.push(m.clone());
            }
        }
        models.sort();
        // A bearer token to an Anthropic relay rides as its own header.
        let (api_key, headers) = match (e.api, e.bearer, e.key) {
            ("anthropic", true, Some(k)) => (None, BTreeMap::from([("Authorization".to_string(), format!("Bearer {k}"))])),
            (_, _, k) => (k, BTreeMap::new()),
        };
        out.insert(
            e.name.clone(),
            // A Codex entry is a relay set up for Codex, which may take Codex alone.
            ProviderConfig { codex_client: Some(e.api == "openai-responses"), api: Some(e.api.into()), base_url: Some(e.base_url), api_key, headers, models, source: Some("cc-switch".into()), ..Default::default() },
        );
    }
    out
}

/// Keeps every entry's model list cached: fetched now (up to 3 s, all at
/// once) for entries never fetched, else refreshed in the background once
/// six hours old.
pub async fn ensure_models_cache(claude: &[String]) {
    let cache = read_cache();
    let now = chrono::Utc::now().timestamp();
    let (mut missing, mut stale) = (Vec::new(), Vec::new());
    for e in entries(claude) {
        match cache[&e.name]["fetched"].as_i64() {
            None => missing.push(e),
            Some(t) if now - t > 6 * 3600 => stale.push(e),
            Some(_) => {}
        }
    }
    if !missing.is_empty() {
        let _ = tokio::time::timeout(Duration::from_secs(3), fetch_all(missing)).await;
    }
    if !stale.is_empty() {
        tokio::spawn(fetch_all(stale));
    }
}

async fn fetch_all(entries: Vec<Entry>) {
    let client = reqwest::Client::new();
    let lists = futures::future::join_all(entries.iter().map(|e| fetch(&client, e))).await;
    // Read again: another bp may have written meanwhile.
    let mut cache = read_cache();
    if !cache.is_object() {
        cache = Value::Object(Default::default());
    }
    for (e, list) in entries.iter().zip(lists) {
        // A failure is noted too, or a relay that is down would hold every
        // start for the full wait; the entry's own model stands meanwhile.
        let models = list.or_else(|| cache[&e.name]["models"].as_array().map(|a| a.iter().filter_map(|m| m.as_str().map(str::to_string)).collect())).unwrap_or_default();
        cache[&e.name] = serde_json::json!({"fetched": chrono::Utc::now().timestamp(), "models": models});
    }
    let path = cache_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    if std::fs::write(&tmp, cache.to_string()).is_ok() {
        let _ = std::fs::rename(tmp, path);
    }
}

/// The relay's chat models: `<base>/models` (Codex's path), else
/// `<base>/v1/models` (Anthropic's, the only one tried for it); image
/// models left out.
async fn fetch(client: &reqwest::Client, e: &Entry) -> Option<Vec<String>> {
    let urls = if e.api == "anthropic" { vec![format!("{}/v1/models", e.base_url)] } else { vec![format!("{}/models", e.base_url), format!("{}/v1/models", e.base_url)] };
    for url in urls {
        let mut rb = client.get(&url).timeout(Duration::from_secs(10)).header("accept", "application/json").header("anthropic-version", "2023-06-01");
        if let Some(k) = &e.key {
            rb = if e.bearer { rb.bearer_auth(k) } else { rb.header("x-api-key", k) };
        }
        let Ok(resp) = rb.send().await else { continue };
        if !resp.status().is_success() {
            continue;
        }
        let Ok(v) = resp.json::<Value>().await else { continue };
        let ids = model_ids(&v);
        if !ids.is_empty() {
            return Some(ids);
        }
    }
    tracing::warn!("cc-switch {}: no model list", e.name);
    None
}

fn model_ids(v: &Value) -> Vec<String> {
    let list = v["data"].as_array().or_else(|| v["models"].as_array()).or_else(|| v.as_array());
    let mut ids: Vec<String> = list
        .into_iter()
        .flatten()
        .filter_map(|m| m["id"].as_str().or_else(|| m["slug"].as_str()).or_else(|| m.as_str()))
        .filter(|id| !id.contains("image") && !id.contains("embedding") && !id.contains("tts") && !id.contains("whisper"))
        .map(str::to_string)
        .collect();
    ids.sort();
    ids.dedup();
    ids
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_entries_parse() {
        let s = r#"{"auth": {"OPENAI_API_KEY": "sk-x"}, "config": "model_provider = \"custom\"\nmodel = \"gpt-5.6-sol\"\n\n[model_providers.custom]\nname = \"Example Team\"\nbase_url = \"https://api.example.team/\"\nwire_api = \"responses\"\n"}"#;
        let e = entry("relay", s).unwrap();
        assert_eq!(e, Entry { name: "relay".into(), base_url: "https://api.example.team".into(), api: "openai-responses", key: Some("sk-x".into()), bearer: true, models: vec!["gpt-5.6-sol".into()] });
        let chat = r#"{"auth": {"DS_KEY": "k"}, "config": "model_provider = \"ds\"\n[model_providers.ds]\nbase_url = \"https://ds.example/v1\"\nwire_api = \"chat\"\nenv_key = \"DS_KEY\"\n"}"#;
        let e = entry("my proxy copy", chat).unwrap();
        assert_eq!((e.name.as_str(), e.api, e.key.as_deref(), e.models.len()), ("my-proxy-copy", "openai-completions", Some("k"), 0));
        assert!(entry("broken", r#"{"config": "model = \"x\""}"#).is_none());
    }

    #[test]
    fn claude_entries_parse() {
        let s = r#"{"env": {"ANTHROPIC_API_KEY": "sk-a", "ANTHROPIC_BASE_URL": "https://sub.example/", "ANTHROPIC_DEFAULT_OPUS_MODEL": "claude-opus-5-5[1M]", "ANTHROPIC_DEFAULT_HAIKU_MODEL": "claude-haiku-4-5-20251001", "ANTHROPIC_DEFAULT_OPUS_MODEL_NAME": "claude-opus-5-5"}}"#;
        let e = claude_entry("work", s).unwrap();
        assert_eq!((e.name.as_str(), e.base_url.as_str(), e.api, e.key.as_deref(), e.bearer), ("work", "https://sub.example", "anthropic", Some("sk-a"), false));
        assert_eq!(e.models, ["claude-haiku-4-5-20251001", "claude-opus-5-5"]);
        let m = claude_entry("m", r#"{"env": {"ANTHROPIC_API_KEY": "k", "ANTHROPIC_MODEL": "claude-sonnet-5-5[1M]", "ANTHROPIC_DEFAULT_HAIKU_MODEL": "claude-haiku-4-5-20251001"}}"#).unwrap();
        assert_eq!(m.models, ["claude-sonnet-5-5", "claude-haiku-4-5-20251001"], "the model Claude Code runs comes first");
        let t = claude_entry("x", r#"{"env": {"ANTHROPIC_AUTH_TOKEN": "tok", "ANTHROPIC_BASE_URL": "https://x.example"}}"#).unwrap();
        assert!(t.bearer && t.key.as_deref() == Some("tok"));
    }

    #[test]
    fn model_lists_drop_image_models() {
        let v = serde_json::json!({"data": [{"id": "gpt-6-sol"}, {"id": "gpt-image-2.5-flare"}, {"id": "gpt-5.6-sol"}]});
        assert_eq!(model_ids(&v), ["gpt-5.6-sol", "gpt-6-sol"]);
    }
}

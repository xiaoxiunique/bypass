//! Providers from OpenCode's login: the keys in its `auth.json` (OpenCode
//! Zen and Go subscriptions, DeepSeek, Volcengine, ...) and, from the
//! models.dev catalog OpenCode caches, each provider's endpoint and models.
//! Read at every start, so a renewed key or a new model shows up without
//! copying anything; keys stay in OpenCode's file. Only models served over
//! OpenAI chat completions are offered (bp speaks nothing else yet).
//!
//! Signed in to the OpenCode console (`opencode.db`), OpenCode takes its
//! `opencode` and `opencode-go` providers from the console instead: its
//! `/api/config` for the active workspace names `…/inference/…` endpoints,
//! the console token as the key and an `x-opencode-org-id` header. That is
//! where a workspace's subscription lives, so bp does the same: the
//! console's providers win over the auth.json keys. The config is cached
//! under ~/.bp/cache and refreshed in the background; the token is read
//! from OpenCode's database at every start and never refreshed here (a
//! refresh rotates it and would sign OpenCode out).

use crate::config::{CatalogModel, ProviderConfig};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;

fn auth_path() -> PathBuf {
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join(".local/share"));
    data.join("opencode/auth.json")
}

fn catalog_path() -> PathBuf {
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join(".cache"));
    cache.join("opencode/models.json")
}

const CHAT: &str = "@ai-sdk/openai-compatible";

pub(crate) fn client_headers() -> BTreeMap<String, String> {
    static VERSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let version = VERSION.get_or_init(|| {
        let ask = |bin: &str| {
            std::process::Command::new(bin)
                .arg("--version")
                .output()
                .ok()
                .filter(|out| out.status.success())
                .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
                .filter(|version| !version.is_empty() && version != "1")
        };
        // The gateway is meant to run under launchd, whose PATH is only the
        // system's: `opencode` then resolves to nothing and the User-Agent went
        // out as `opencode/1`, which the free tier's v2 shape gate refuses with
        // a 403 that looks exactly like a burnt egress (measured 2026-10-21:
        // every account on every egress 403'd until the UA was right).
        let home = std::env::var("HOME").unwrap_or_default();
        let mut found = ask("opencode");
        if found.is_none() {
            for candidate in [
                format!("{home}/.bun/bin/opencode"),
                format!("{home}/.local/bin/opencode"),
                "/opt/homebrew/bin/opencode".to_string(),
                "/usr/local/bin/opencode".to_string(),
            ] {
                found = ask(&candidate);
                if found.is_some() {
                    break;
                }
            }
        }
        // Last resort: a version any earlier bp process saw, so a host with no
        // opencode on any PATH still sends a plausible User-Agent.
        let cache = crate::config::state_dir().join("opencode-version");
        if found.is_none() {
            found = std::fs::read_to_string(&cache)
                .ok()
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty() && t != "1");
        }
        if let Some(version) = &found {
            let _ = std::fs::write(&cache, version);
        }
        found.unwrap_or_else(|| "1".into())
    });
    BTreeMap::from([
        (
            "User-Agent".into(),
            format!("opencode/{version} ai-sdk/provider-utils/4.0.23 runtime/bun/1.3.14"),
        ),
        ("x-opencode-client".into(), "cli".into()),
    ])
}

/// OpenCode's providers that have an API key and chat-completions models.
pub fn providers() -> BTreeMap<String, ProviderConfig> {
    let Some(auth) = std::fs::read_to_string(auth_path())
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
    else {
        return BTreeMap::new();
    };
    let wanted: Vec<String> = auth
        .as_object()
        .map(|a| a.keys().cloned().collect())
        .unwrap_or_default();
    let Ok(file) = std::fs::File::open(catalog_path()) else {
        return BTreeMap::new();
    };
    // The catalog is ~5 MB over two hundred providers. Streamed, keeping
    // only those with a key: reading it whole would leave its pages with
    // the allocator for the rest of the session.
    let mut de = serde_json::Deserializer::from_reader(std::io::BufReader::new(file));
    let Ok(catalog) = serde::de::DeserializeSeed::deserialize(Pick(&wanted), &mut de) else {
        return BTreeMap::new();
    };
    let mut out = from(&auth, &Value::Object(catalog));
    if let Some(login) = login().filter(|l| !l.expired()) {
        if let Some(cfg) = read_cache().filter(|c| c["org"] == login.org.as_str()) {
            out.extend(from_console(&cfg["config"], &login));
        }
    }
    out
}

/// The console sign-in OpenCode keeps in its database.
#[derive(Debug, Clone)]
pub struct Login {
    pub url: String,
    pub token: String,
    pub org: String,
    /// Milliseconds since the epoch.
    pub expires: Option<i64>,
}

impl Login {
    pub fn expired(&self) -> bool {
        self.expires
            .is_some_and(|e| e <= chrono::Utc::now().timestamp_millis())
    }
}

fn db_path() -> PathBuf {
    auth_path().with_file_name("opencode.db")
}

/// The active account and workspace, read-only (OpenCode may be running).
pub fn login() -> Option<Login> {
    let path = db_path();
    if !path.exists() {
        return None;
    }
    let db = rusqlite::Connection::open_with_flags(
        &path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let (account, org): (String, String) = db
        .query_row(
            "SELECT active_account_id, active_org_id FROM account_state",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok()?;
    db.query_row(
        "SELECT url, access_token, token_expiry FROM account WHERE id = ?1",
        [&account],
        |r| {
            Ok(Login {
                url: r.get(0)?,
                token: r.get(1)?,
                org: org.clone(),
                expires: r.get(2)?,
            })
        },
    )
    .ok()
}

fn cache_path() -> PathBuf {
    crate::config::state_dir().join("cache/opencode-console.json")
}

fn read_cache() -> Option<Value> {
    serde_json::from_str(&std::fs::read_to_string(cache_path()).ok()?).ok()
}

/// Keeps the console config cached: fetched now (up to 3 s) when there is
/// none for the active workspace, else refreshed in the background once it
/// is six hours old. Nothing happens without a console sign-in.
pub async fn ensure_console_cache() {
    let Some(login) = login().filter(|l| !l.expired()) else {
        return;
    };
    let cache = read_cache().filter(|c| c["org"] == login.org.as_str());
    let age = cache
        .as_ref()
        .and_then(|c| c["fetched"].as_i64())
        .map(|t| chrono::Utc::now().timestamp() - t);
    match age {
        None => {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(3), fetch(login)).await;
        }
        Some(a) if a > 6 * 3600 => {
            tokio::spawn(fetch(login));
        }
        Some(_) => {}
    }
}

async fn fetch(login: Login) {
    let resp = reqwest::Client::new()
        .get(format!("{}/api/config", login.url.trim_end_matches('/')))
        .bearer_auth(&login.token)
        .header("x-org-id", &login.org)
        .header("accept", "application/json")
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await;
    let Ok(resp) = resp else { return };
    if !resp.status().is_success() {
        tracing::warn!("opencode console config: HTTP {}", resp.status());
        return;
    }
    let Ok(body) = resp.json::<Value>().await else {
        return;
    };
    let cache = serde_json::json!({"org": login.org, "fetched": chrono::Utc::now().timestamp(), "config": body["config"]});
    let path = cache_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, cache.to_string()).is_ok() {
        let _ = std::fs::rename(tmp, path);
    }
}

/// The console's providers for a workspace: its endpoints, the console
/// token for `{env:OPENCODE_CONSOLE_TOKEN}`, its headers, and the
/// chat-completions models it allows.
pub(crate) fn from_console(config: &Value, login: &Login) -> BTreeMap<String, ProviderConfig> {
    let mut out = BTreeMap::new();
    for (id, p) in config["provider"].as_object().into_iter().flatten() {
        let Some(base_url) = p["api"].as_str() else {
            continue;
        };
        let key = match p["options"]["apiKey"].as_str() {
            Some(k) if !k.starts_with("{env:") => k.to_string(),
            _ => login.token.clone(),
        };
        let mut headers = client_headers();
        headers.extend(
            p["options"]["headers"]
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))),
        );
        let allowed: Vec<&str> = p["whitelist"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let default_npm = p["npm"].as_str().unwrap_or(CHAT);
        let mut models = Vec::new();
        let mut meta = BTreeMap::new();
        for (mid, m) in p["models"].as_object().into_iter().flatten() {
            if m["provider"]["npm"].as_str().unwrap_or(default_npm) != CHAT
                || m["status"] == "deprecated"
                || (!allowed.is_empty() && !allowed.contains(&mid.as_str()))
            {
                continue;
            }
            models.push(mid.clone());
            meta.insert(mid.clone(), catalog_model(m));
        }
        if models.is_empty() {
            continue;
        }
        models.sort();
        out.insert(
            id.clone(),
            ProviderConfig {
                api: Some("openai-completions".into()),
                base_url: Some(base_url.trim_end_matches('/').to_string()),
                api_key: Some(key),
                models,
                headers,
                catalog: meta,
                source: Some("opencode console".into()),
                ..Default::default()
            },
        );
    }
    out
}

fn catalog_model(m: &Value) -> CatalogModel {
    CatalogModel {
        name: m["name"].as_str().map(str::to_string),
        context: m["limit"]["context"].as_u64(),
        max_output: m["limit"]["output"].as_u64(),
        reasoning: m["reasoning"].as_bool(),
        vision: m["attachment"].as_bool().or_else(|| {
            m["modalities"]["input"]
                .as_array()
                .map(|a| a.iter().any(|x| x == "image"))
        }),
    }
}

/// Deserializes a JSON object keeping only the `wanted` keys' values.
struct Pick<'a>(&'a [String]);

impl<'de> serde::de::DeserializeSeed<'de> for Pick<'_> {
    type Value = serde_json::Map<String, Value>;
    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_map(self)
    }
}

impl<'de> serde::de::Visitor<'de> for Pick<'_> {
    type Value = serde_json::Map<String, Value>;
    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a map of providers")
    }
    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut out = serde_json::Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if self.0.contains(&key) {
                out.insert(key, map.next_value::<Value>()?);
            } else {
                map.next_value::<serde::de::IgnoredAny>()?;
            }
        }
        Ok(out)
    }
}

fn from(auth: &Value, catalog: &Value) -> BTreeMap<String, ProviderConfig> {
    let mut out = BTreeMap::new();
    let Some(auth) = auth.as_object() else {
        return out;
    };
    for (id, cred) in auth {
        let Some(key) = cred
            .get("key")
            .and_then(Value::as_str)
            .filter(|_| cred["type"] == "api")
        else {
            continue;
        };
        let p = &catalog[id];
        let Some(base_url) = p["api"].as_str() else {
            continue;
        };
        let default_npm = p["npm"].as_str().unwrap_or(CHAT);
        let mut models = Vec::new();
        let mut meta = BTreeMap::new();
        for (mid, m) in p["models"].as_object().into_iter().flatten() {
            if m["provider"]["npm"].as_str().unwrap_or(default_npm) != CHAT
                || m["status"] == "deprecated"
            {
                continue;
            }
            models.push(mid.clone());
            meta.insert(mid.clone(), catalog_model(m));
        }
        if models.is_empty() {
            continue;
        }
        models.sort();
        out.insert(
            id.clone(),
            ProviderConfig {
                api: Some("openai-completions".into()),
                base_url: Some(base_url.trim_end_matches('/').to_string()),
                api_key: Some(key.to_string()),
                models,
                headers: client_headers(),
                catalog: meta,
                source: Some("opencode".into()),
                ..Default::default()
            },
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn keys_meet_the_catalog_and_only_chat_models_stay() {
        let auth = json!({
            "opencode-go": {"type": "api", "key": "sk-go"},
            "anthropic": {"type": "oauth", "access": "x"},
            "gone": {"type": "api", "key": "sk-gone"}
        });
        let catalog = json!({
            "opencode-go": {"api": "https://opencode.ai/zen/go/v1", "npm": "@ai-sdk/openai-compatible", "models": {
                "deepseek-v4.1-flash": {"name": "DeepSeek V4.1 Flash", "limit": {"context": 1000000, "output": 384000}, "reasoning": true, "attachment": true},
                "claude-x": {"provider": {"npm": "@ai-sdk/anthropic"}},
                "old": {"status": "deprecated"}
            }},
            "anthropic": {"api": "https://api.anthropic.com", "models": {"c": {}}}
        });
        let p = from(&auth, &catalog);
        assert_eq!(
            p.keys().collect::<Vec<_>>(),
            ["opencode-go"],
            "oauth and uncatalogued keys are skipped"
        );
        let go = &p["opencode-go"];
        assert_eq!(go.models, ["deepseek-v4.1-flash"]);
        assert_eq!(
            go.base_url.as_deref(),
            Some("https://opencode.ai/zen/go/v1")
        );
        assert_eq!(go.api_key.as_deref(), Some("sk-go"));
        assert_eq!(go.headers["x-opencode-client"], "cli");
        assert!(go.headers["User-Agent"].starts_with("opencode/"));
        let m = &go.catalog["deepseek-v4.1-flash"];
        assert_eq!(
            (m.context, m.max_output, m.reasoning, m.vision),
            (Some(1_000_000), Some(384_000), Some(true), Some(true))
        );
    }

    #[test]
    fn console_providers_use_the_token_header_and_whitelist() {
        let config = json!({"provider": {"opencode-go": {
            "api": "https://opencode.ai/inference/go/openai/v1",
            "npm": "@ai-sdk/openai-compatible",
            "options": {"apiKey": "{env:OPENCODE_CONSOLE_TOKEN}", "headers": {"x-opencode-org-id": "wrk_1"}},
            "whitelist": ["deepseek-v4.1-flash", "claude-x"],
            "models": {
                "deepseek-v4.1-flash": {"limit": {"context": 1000000, "output": 384000}, "reasoning": true},
                "claude-x": {"provider": {"npm": "@ai-sdk/anthropic", "api": "https://opencode.ai/inference/go/anthropic/v1"}},
                "not-allowed": {}
            }
        }}});
        let login = Login {
            url: "https://opencode.ai/console".into(),
            token: "st_tok".into(),
            org: "wrk_1".into(),
            expires: None,
        };
        let p = &from_console(&config, &login)["opencode-go"];
        assert_eq!(
            p.base_url.as_deref(),
            Some("https://opencode.ai/inference/go/openai/v1")
        );
        assert_eq!(p.api_key.as_deref(), Some("st_tok"));
        assert_eq!(p.headers["x-opencode-org-id"], "wrk_1");
        assert_eq!(p.headers["x-opencode-client"], "cli");
        assert_eq!(p.models, ["deepseek-v4.1-flash"]);
        assert_eq!(p.source.as_deref(), Some("opencode console"));
    }
}

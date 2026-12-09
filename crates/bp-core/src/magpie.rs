//! Providers from magpie (github.com/yetone/magpie): a gateway on this
//! machine, at 127.0.0.1:3425 unless `MAGPIE_ADDR` moves it, that pools the
//! user's plans and keys behind OpenAI Chat, OpenAI Responses and Anthropic
//! Messages. Each model is offered on the API magpie passes it straight
//! through on (its `native_endpoints`): `magpie-anthropic` for a Claude
//! model, so its cache breakpoints reach Anthropic as sent,
//! `magpie-responses` for one served on Responses, `magpie` (chat
//! completions) for the rest, routing groups included, which magpie
//! translates anyway.
//!
//! The list (`/v1/models`) is fetched at every start, quickly as the
//! gateway is local, and cached under ~/.bp/cache for when it is down.

use crate::config::{CatalogModel, ProviderConfig};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

/// The gateway, as `http://host:port`.
pub fn base() -> String {
    let addr = std::env::var("MAGPIE_ADDR").ok().filter(|a| !a.trim().is_empty()).unwrap_or_else(|| "127.0.0.1:3425".into());
    let addr = addr.trim().trim_start_matches("http://").trim_end_matches('/');
    // Listening on every interface: reached on loopback.
    let addr = addr.strip_prefix("0.0.0.0").map(|port| format!("127.0.0.1{port}")).unwrap_or_else(|| addr.to_string());
    format!("http://{addr}")
}

/// magpie is installed here (its settings folder exists).
pub fn installed() -> bool {
    dirs::home_dir().is_some_and(|h| h.join(".config/magpie").is_dir())
}

fn cache_path() -> PathBuf {
    crate::config::state_dir().join("cache/magpie-models.json")
}

/// The model list again from the gateway; false when it did not answer
/// (the cached list stands).
pub async fn refresh() -> bool {
    let url = format!("{}/v1/models", base());
    let Ok(resp) = reqwest::Client::new().get(&url).timeout(Duration::from_secs(2)).bearer_auth("magpie").send().await else { return false };
    if !resp.status().is_success() {
        return false;
    }
    let Ok(v) = resp.json::<Value>().await else { return false };
    if !v["data"].is_array() {
        return false;
    }
    let path = cache_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&tmp, v.to_string()).is_ok() && std::fs::rename(tmp, path).is_ok()
}

/// The provider a model goes to: the API magpie passes it through on,
/// chat completions first (DeepSeek and kin are tuned for it here).
fn route(model: &Value) -> &'static str {
    let native: Vec<&str> = model["native_endpoints"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    if native.is_empty() || native.contains(&"/v1/chat/completions") {
        "magpie"
    } else if native.contains(&"/v1/messages") {
        "magpie-anthropic"
    } else if native.contains(&"/v1/responses") {
        "magpie-responses"
    } else {
        "magpie"
    }
}

/// magpie's providers, from the cached list.
pub fn providers() -> BTreeMap<String, ProviderConfig> {
    let v: Value = std::fs::read_to_string(cache_path()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null);
    from_list(&v, &base())
}

fn from_list(v: &Value, base: &str) -> BTreeMap<String, ProviderConfig> {
    let mut out: BTreeMap<String, ProviderConfig> = BTreeMap::new();
    for m in v["data"].as_array().into_iter().flatten() {
        let Some(id) = m["id"].as_str() else { continue };
        let name = route(m);
        let p = out.entry(name.to_string()).or_insert_with(|| ProviderConfig {
            api: Some(match name {
                "magpie-anthropic" => "anthropic",
                "magpie-responses" => "openai-responses",
                _ => "openai-completions",
            }.into()),
            base_url: Some(format!("{base}/v1")),
            api_key: Some("magpie".into()),
            source: Some("magpie".into()),
            ..Default::default()
        });
        p.models.push(id.to_string());
        p.catalog.insert(
            id.to_string(),
            CatalogModel {
                name: m["display_name"].as_str().map(str::to_string),
                context: m["context_window"].as_u64().filter(|n| *n > 0),
                max_output: m["max_output_tokens"].as_u64().filter(|n| *n > 0),
                reasoning: m["reasoning"].as_bool(),
                vision: None,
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
    fn each_model_goes_on_the_api_magpie_passes_it_through() {
        let v = json!({"data": [
            {"id": "claude/claude-sonnet-5-5", "native_endpoints": ["/v1/messages"], "context_window": 1000000, "reasoning": true},
            {"id": "codex/gpt-6.1-sol", "native_endpoints": ["/v1/responses"]},
            {"id": "deepseek/deepseek-v4.1-flash", "native_endpoints": ["/v1/chat/completions", "/v1/messages"]},
            {"id": "group/daily-coding"}
        ]});
        let p = from_list(&v, "http://127.0.0.1:3425");
        assert_eq!(p["magpie-anthropic"].models, ["claude/claude-sonnet-5-5"]);
        assert_eq!(p["magpie-anthropic"].api.as_deref(), Some("anthropic"));
        assert_eq!(p["magpie-anthropic"].catalog["claude/claude-sonnet-5-5"].context, Some(1000000));
        assert_eq!(p["magpie-responses"].models, ["codex/gpt-6.1-sol"]);
        assert_eq!(p["magpie"].models, ["deepseek/deepseek-v4.1-flash", "group/daily-coding"]);
        assert_eq!(p["magpie"].base_url.as_deref(), Some("http://127.0.0.1:3425/v1"));
    }

    #[test]
    fn the_gateway_address_follows_magpie_addr() {
        let prev = std::env::var_os("MAGPIE_ADDR");
        unsafe { std::env::set_var("MAGPIE_ADDR", "0.0.0.0:4000") };
        let b = base();
        unsafe {
            match prev {
                Some(v) => std::env::set_var("MAGPIE_ADDR", v),
                None => std::env::remove_var("MAGPIE_ADDR"),
            }
        }
        assert_eq!(b, "http://127.0.0.1:4000");
    }
}

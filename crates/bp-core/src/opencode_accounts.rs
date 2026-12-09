//! OpenCode console accounts bp signs in to itself (`bp login opencode
//! <name>`), for a subscription that is not the one OpenCode is signed in
//! to — a friend's, approved by its owner in their own browser through the
//! console's device flow. Each is bp's own session: its tokens are kept in
//! `~/.bp/accounts.json` and renewed here, apart from OpenCode's login, and
//! it becomes a provider named after it, serving that workspace's Go models.

use crate::config::{state_dir, ProviderConfig};
use crate::opencode::{from_console, Login};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;

pub const CONSOLE: &str = "https://opencode.ai/console";
const CLIENT_ID: &str = "opencode-cli";
/// Tokens last 30 days; renewed when under 3 are left, at a start, so a
/// session that runs for days keeps a valid one.
const RENEW_BEFORE_MS: i64 = 3 * 24 * 3600 * 1000;
/// The workspace's config is fetched again after this long.
const CONFIG_MAX_AGE: i64 = 6 * 3600;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Account {
    pub url: String,
    pub email: String,
    pub org: String,
    pub org_name: String,
    pub access: String,
    pub refresh: String,
    /// Milliseconds since the epoch.
    pub expires: i64,
    /// The workspace's `/api/config`, and when it was fetched (seconds).
    #[serde(default)]
    pub config: Value,
    #[serde(default)]
    pub fetched: i64,
}

fn path() -> PathBuf {
    state_dir().join("accounts.json")
}

pub fn load() -> BTreeMap<String, Account> {
    load_checked().unwrap_or_default()
}

fn load_checked() -> Result<BTreeMap<String, Account>> {
    let p = path();
    let text = match std::fs::read_to_string(&p) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", p.display())),
    };
    serde_json::from_str(&text).with_context(|| format!("parsing {}", p.display()))
}

fn save(all: &BTreeMap<String, Account>) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let p = path();
    std::fs::create_dir_all(p.parent().unwrap())?;
    let tmp = p.with_extension(format!("tmp.{}", std::process::id()));
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(serde_json::to_string_pretty(all)?.as_bytes())?;
    f.sync_all()?;
    std::fs::rename(tmp, p)?;
    Ok(())
}

/// Held while reading, renewing and writing accounts, so two bp processes
/// never renew with the same refresh token (renewal rotates it: the second
/// would fail and the account would need signing in again).
fn lock() -> Result<std::fs::File> {
    std::fs::create_dir_all(state_dir())?;
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(state_dir().join("accounts.lock"))?;
    f.lock()?;
    Ok(f)
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .unwrap_or_default()
}

async fn get(url: &str, token: &str, org: Option<&str>) -> Result<Value> {
    let mut req = client()
        .get(url)
        .bearer_auth(token)
        .header("accept", "application/json");
    if let Some(org) = org {
        req = req.header("x-org-id", org);
    }
    let resp = req.send().await.with_context(|| format!("GET {url}"))?;
    let status = resp.status();
    if !status.is_success() {
        bail!("GET {url}: HTTP {status}");
    }
    Ok(resp.json().await?)
}

async fn post(url: &str, body: Value) -> Result<Value> {
    // Pending and refused grants come back as errors with a JSON body.
    let resp = client()
        .post(url)
        .header("accept", "application/json")
        .json(&body)
        .send()
        .await
        .with_context(|| format!("POST {url}"))?;
    let status = resp.status();
    let v: Value = resp
        .json()
        .await
        .with_context(|| format!("POST {url}: HTTP {status}, not JSON"))?;
    Ok(v)
}

/// A sign-in waiting for the owner's approval.
pub struct DeviceCode {
    pub url: String,
    pub user_code: String,
    pub expires_in: u64,
    device_code: String,
    interval: u64,
    server: String,
}

pub async fn start(server: &str) -> Result<DeviceCode> {
    let server = server.trim_end_matches('/');
    let v = post(
        &format!("{server}/auth/device/code"),
        json!({"client_id": CLIENT_ID}),
    )
    .await?;
    let (Some(code), Some(user), Some(uri)) = (
        v["device_code"].as_str(),
        v["user_code"].as_str(),
        v["verification_uri_complete"].as_str(),
    ) else {
        bail!("unexpected answer from the console: {v}");
    };
    let url = reqwest::Url::parse(&format!("{server}/"))?.join(uri)?;
    if !matches!(url.scheme(), "http" | "https") {
        bail!("unexpected verification link: {url}");
    }
    Ok(DeviceCode {
        url: url.to_string(),
        user_code: user.to_string(),
        expires_in: v["expires_in"].as_u64().unwrap_or(600),
        device_code: code.to_string(),
        interval: v["interval"].as_u64().unwrap_or(5).max(1),
        server: server.to_string(),
    })
}

/// The tokens a grant or a renewal gives: (access, refresh, expiry in ms).
fn tokens(v: &Value) -> Option<(String, String, i64)> {
    let expires = chrono::Utc::now().timestamp_millis() + v["expires_in"].as_i64()? * 1000;
    Some((
        v["access_token"].as_str()?.to_string(),
        v["refresh_token"].as_str()?.to_string(),
        expires,
    ))
}

/// Waits for the owner to approve; the tokens.
pub async fn wait(dc: &DeviceCode) -> Result<(String, String, i64)> {
    let mut interval = dc.interval;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(dc.expires_in);
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(interval)).await;
        if std::time::Instant::now() > deadline {
            bail!("the code expired before it was approved; run the command again");
        }
        let v = post(&format!("{}/auth/device/token", dc.server), json!({"grant_type": "urn:ietf:params:oauth:grant-type:device_code", "device_code": dc.device_code, "client_id": CLIENT_ID})).await?;
        if let Some(t) = tokens(&v) {
            return Ok(t);
        }
        match v["error"].as_str() {
            Some("authorization_pending") => {}
            Some("slow_down") => interval += 5,
            Some("access_denied") => bail!("the owner declined"),
            Some("expired_token") => {
                bail!("the code expired before it was approved; run the command again")
            }
            _ => bail!("sign-in failed: {v}"),
        }
    }
}

/// The signed-in user's email.
pub async fn email(server: &str, token: &str) -> Result<String> {
    let v = get(&format!("{server}/api/user"), token, None).await?;
    Ok(v["email"].as_str().unwrap_or("?").to_string())
}

/// The user's workspaces: (id, name).
pub async fn orgs(server: &str, token: &str) -> Result<Vec<(String, String)>> {
    let v = get(&format!("{server}/api/orgs"), token, None).await?;
    Ok(v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|o| {
            Some((
                o["id"].as_str()?.to_string(),
                o["name"].as_str().unwrap_or("").to_string(),
            ))
        })
        .collect())
}

/// A workspace's provider config, as OpenCode fetches it.
pub async fn config(server: &str, token: &str, org: &str) -> Result<Value> {
    Ok(get(&format!("{server}/api/config"), token, Some(org)).await?["config"].clone())
}

/// The Go models a workspace's config offers (none: no Go subscription).
pub fn go_models(config: &Value, org: &str) -> Vec<String> {
    let login = Login {
        url: String::new(),
        token: String::new(),
        org: org.to_string(),
        expires: None,
    };
    from_console(config, &login)
        .remove("opencode-go")
        .map(|p| p.models)
        .unwrap_or_default()
}

pub fn add(name: &str, account: Account) -> Result<()> {
    let _l = lock()?;
    let mut all = load_checked()?;
    all.insert(name.to_string(), account);
    save(&all)
}

pub fn remove(name: &str) -> Result<bool> {
    let _l = lock()?;
    let mut all = load_checked()?;
    let had = all.remove(name).is_some();
    if had {
        save(&all)?;
    }
    Ok(had)
}

/// At a start: renews tokens near expiry and refetches stale configs. A
/// failure is logged and the account left as it was.
pub async fn ensure() {
    if !path().exists() {
        return;
    }
    let Ok(_l) = tokio::task::spawn_blocking(lock)
        .await
        .unwrap_or_else(|e| Err(e.into()))
    else {
        return;
    };
    let mut all = match load_checked() {
        Ok(a) => a,
        Err(e) => {
            tracing::warn!("loading {}: {e:#}", path().display());
            return;
        }
    };
    let now = chrono::Utc::now();
    let names: Vec<String> = all.keys().cloned().collect();
    let mut config_changed = false;
    for name in names {
        let Some(a) = all.get(&name).cloned() else { continue };
        let mut access = a.access.clone();
        if a.expires - now.timestamp_millis() < RENEW_BEFORE_MS {
            let v = post(&format!("{}/auth/device/token", a.url), json!({"grant_type": "refresh_token", "refresh_token": a.refresh, "client_id": CLIENT_ID})).await;
            match v.ok().as_ref().and_then(tokens) {
                Some((new_access, refresh, expires)) => {
                    access = new_access.clone();
                    if let Some(slot) = all.get_mut(&name) {
                        (slot.access, slot.refresh, slot.expires) = (new_access, refresh, expires);
                    }
                    // Persist immediately: refresh_token rotation invalidates the old one.
                    if let Err(e) = save(&all) {
                        tracing::warn!("saving {} after renewing {name}: {e:#}", path().display());
                    }
                }
                None => {
                    tracing::warn!(
                        "opencode account {name}: renewal failed; `bp login opencode {name}` again"
                    );
                    continue;
                }
            }
        }
        if now.timestamp() - a.fetched > CONFIG_MAX_AGE {
            match config(&a.url, &access, &a.org).await {
                Ok(c) => {
                    if let Some(slot) = all.get_mut(&name) {
                        (slot.config, slot.fetched) = (c, now.timestamp());
                    }
                    config_changed = true;
                }
                Err(e) => tracing::warn!("opencode account {name}: {e:#}"),
            }
        }
    }
    if config_changed {
        if let Err(e) = save(&all) {
            tracing::warn!("saving {}: {e:#}", path().display());
        }
    }
}

/// Each account's Go provider, under the account's name.
pub fn providers() -> BTreeMap<String, ProviderConfig> {
    let now = chrono::Utc::now().timestamp_millis();
    let mut out = BTreeMap::new();
    for (name, a) in load() {
        if a.expires <= now {
            continue;
        }
        let login = Login {
            url: a.url.clone(),
            token: a.access.clone(),
            org: a.org.clone(),
            expires: Some(a.expires),
        };
        let source = format!("opencode account {} ({})", a.email, a.org_name);
        let mut all = from_console(&a.config, &login);
        if let Some(mut p) = all.remove("opencode-go") {
            p.source = Some(source);
            out.insert(name, p);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_account_becomes_a_go_provider_under_its_name() {
        let home = tempfile::tempdir().unwrap();
        let _g = crate::session::tests_env::home(home.path());
        let config = json!({"provider": {
            "opencode-go": {"api": "https://opencode.ai/inference/go/openai/v1", "options": {"apiKey": "{env:OPENCODE_CONSOLE_TOKEN}", "headers": {"x-opencode-org-id": "wrk_f"}}, "models": {"deepseek-v4.1-flash": {}}},
            "opencode": {"api": "https://opencode.ai/inference/openai/v1", "models": {"x": {}, "paid": {"cost": {"input": 1, "output": 5}}, "big-pickle": {"cost": {"input": 0, "output": 0, "cache_read": 0}}}}
        }});
        assert_eq!(go_models(&config, "wrk_f"), ["deepseek-v4.1-flash"]);
        let far = chrono::Utc::now().timestamp_millis() + 10 * 24 * 3600 * 1000;
        let acc = |expires| Account {
            url: CONSOLE.into(),
            email: "f@x".into(),
            org: "wrk_f".into(),
            org_name: "F".into(),
            access: "st_f".into(),
            refresh: "r".into(),
            expires,
            config: config.clone(),
            fetched: 0,
        };
        add("go1", acc(far)).unwrap();
        add("go2", acc(1)).unwrap();
        let p = providers();
        assert_eq!(
            p.keys().collect::<Vec<_>>(),
            ["go1"],
            "an expired account offers nothing, and Zen's models are not offered"
        );
        assert_eq!(
            (
                p["go1"].api_key.as_deref(),
                p["go1"].headers["x-opencode-org-id"].as_str()
            ),
            (Some("st_f"), "wrk_f")
        );
        assert_eq!(p["go1"].source.as_deref(), Some("opencode account f@x (F)"));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(path()).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(remove("go2").unwrap() && !remove("go2").unwrap());
    }
}

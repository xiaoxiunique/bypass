//! `bp login opencode <name>`: another of your OpenCode console accounts or
//! workspaces (say, work and personal), signed in by approving a link in a
//! browser signed in to it; its Go models become the provider `<name>`.
//! `bp logout <name>` forgets it.

use anyhow::{bail, Result};
use bp_core::opencode_accounts as acc;

pub async fn run(service: Option<&str>, name: Option<&str>, url: &str) -> Result<()> {
    let (Some(service), Some(name)) = (service, name) else {
        return list();
    };
    if service != "opencode" {
        bail!("only `bp login opencode <name>` is supported");
    }
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        bail!("name it with letters, digits, - or _ (it becomes the provider name, as in {name}/deepseek-v4.1-flash)");
    }
    let cfg = bp_core::Config::load(&std::env::current_dir()?)?;
    if cfg.provider.get(name).is_some_and(|p| !p.source.as_deref().unwrap_or("").starts_with("opencode account")) {
        bail!("a provider named {name} exists already; pick another name");
    }
    let dc = acc::start(url).await?;
    println!("Open this link in a browser signed in to that opencode.ai account and approve:\n\n  {}\n\n  code: {}  (valid for {} minutes)\n\nWaiting for approval…", dc.url, dc.user_code, dc.expires_in / 60);
    let (access, refresh, expires) = acc::wait(&dc).await?;
    let email = acc::email(url, &access).await?;
    // Each workspace, and whether it has a Go subscription.
    let mut found = Vec::new();
    for (id, org_name) in acc::orgs(url, &access).await? {
        let config = acc::config(url, &access, &id).await.unwrap_or_default();
        let models = acc::go_models(&config, &id);
        found.push((id, org_name, config, models));
    }
    let go: Vec<usize> = (0..found.len()).filter(|i| !found[*i].3.is_empty()).collect();
    let pick = match go.len() {
        0 => bail!("signed in as {email}, but none of its {} workspace(s) has a Go subscription", found.len()),
        1 => go[0],
        _ => {
            println!("{email} has several workspaces with Go:");
            for (n, i) in go.iter().enumerate() {
                println!("  {}. {} ({} models)", n + 1, found[*i].1, found[*i].3.len());
            }
            let n = choose(go.len())?;
            go[n]
        }
    };
    let (org, org_name, config, models) = found.swap_remove(pick);
    let account = acc::Account { url: url.trim_end_matches('/').to_string(), email: email.clone(), org, org_name: org_name.clone(), access, refresh, expires, config, fetched: chrono::Utc::now().timestamp() };
    acc::add(name, account)?;
    println!("✓ {name}: {email}, workspace {org_name}, {} Go models — e.g. --model {name}/{}", models.len(), models.iter().find(|m| m.contains("deepseek-v4.1-flash")).unwrap_or(&models[0]));
    println!("  bp renews its sign-in itself; `bp logout {name}` forgets it.");
    Ok(())
}

fn choose(n: usize) -> Result<usize> {
    loop {
        print!("Which one (1-{n})? ");
        use std::io::Write;
        std::io::stdout().flush()?;
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line)? == 0 {
            bail!("no choice made");
        }
        if let Ok(k) = line.trim().parse::<usize>() {
            if (1..=n).contains(&k) {
                return Ok(k - 1);
            }
        }
    }
}

fn list() -> Result<()> {
    let all = acc::load();
    if all.is_empty() {
        println!("No accounts. Add one: bp login opencode <name>");
    }
    let now = chrono::Utc::now().timestamp_millis();
    for (name, a) in all {
        let left = (a.expires - now) / (24 * 3600 * 1000);
        let state = if a.expires <= now { "expired: bp login opencode again".to_string() } else { format!("signed in, token good for {left} more days (renewed automatically)") };
        println!("{name:<10} {} · {} · {}", a.email, a.org_name, state);
    }
    Ok(())
}

pub fn logout(name: &str) -> Result<()> {
    if acc::remove(name)? {
        println!("✓ {name} forgotten");
    } else {
        println!("no account named {name}");
    }
    Ok(())
}

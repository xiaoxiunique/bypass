//! `bp mcp`: the `[mcp.<name>]` servers in ~/.config/bp/config.toml, edited
//! in place (comments and order kept). `import-amux` registers every server
//! of amux's MCP hub through `amux mcp-stdio <name>`, so the hub runs one
//! shared, lazily started process and bp spawns nothing of its own.

use anyhow::{bail, Context, Result};
use std::path::PathBuf;

fn config_path() -> PathBuf {
    bp_core::config::config_dir().join("config.toml")
}

pub(crate) fn load() -> Result<toml_edit::DocumentMut> {
    let text = std::fs::read_to_string(config_path()).unwrap_or_default();
    text.parse().context("~/.config/bp/config.toml is not valid TOML")
}

pub(crate) fn save(doc: &toml_edit::DocumentMut) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let path = config_path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("toml.tmp.{}", std::process::id()));
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(doc.to_string().as_bytes())?;
    f.sync_all()?;
    std::fs::rename(tmp, path)?;
    Ok(())
}

/// The `[mcp]` table, created implicit (only `[mcp.<name>]` headers).
pub(crate) fn mcp_table(doc: &mut toml_edit::DocumentMut) -> &mut toml_edit::Table {
    // `mcp = { ... }` inline: made a table, its servers kept.
    if let Some(inline) = doc.get("mcp").and_then(|i| i.as_inline_table()).cloned() {
        let mut t = inline.into_table();
        t.set_implicit(true);
        doc["mcp"] = toml_edit::Item::Table(t);
    }
    if !doc.contains_table("mcp") {
        let mut t = toml_edit::Table::new();
        t.set_implicit(true);
        doc["mcp"] = toml_edit::Item::Table(t);
    }
    doc["mcp"].as_table_mut().unwrap()
}

pub fn list() -> Result<()> {
    let cfg = bp_core::Config::load(&std::env::current_dir()?)?;
    if cfg.mcp.is_empty() {
        println!("No MCP servers configured. Add `[mcp.<name>]` in ~/.config/bp/config.toml (`bp config`).");
        return Ok(());
    }
    for (name, c) in &cfg.mcp {
        let on = if c.enabled == Some(false) && cfg.mcp_all_on != Some(true) { "off" } else { "on " };
        let how = c.url.clone().unwrap_or_else(|| c.command.join(" "));
        let about = c.description.as_deref().map(|d| format!("  — {d}")).unwrap_or_default();
        println!("{on}  {name:<20} {how}{about}");
    }
    if cfg.mcp_all_on == Some(true) {
        println!("\nmcp_all_on = true: every server starts in every session; `/mcp` in the TUI switches them per session.");
    } else {
        println!("\n`on` servers start in every session; `/mcp` in the TUI switches them per session.");
    }
    Ok(())
}

/// Adds amux's hub servers that bp does not have yet, off by default: all
/// of them at once is ~230 tool schemas in every request.
pub fn import_amux() -> Result<()> {
    let hub = dirs::home_dir().unwrap_or_default().join(".config/amux/mcp.json");
    let text = std::fs::read_to_string(&hub).with_context(|| format!("cannot read {}", hub.display()))?;
    let json: serde_json::Value = serde_json::from_str(&text)?;
    let Some(servers) = json["servers"].as_object() else { bail!("{} has no servers", hub.display()) };
    let amux = which("amux").unwrap_or_else(|| "amux".into());
    let mut doc = load()?;
    let table = mcp_table(&mut doc);
    let (mut added, mut kept) = (Vec::new(), Vec::new());
    for (name, s) in servers {
        if table.contains_key(name) {
            kept.push(name.clone());
            continue;
        }
        let mut t = toml_edit::Table::new();
        let mut cmd = toml_edit::Array::new();
        for a in [amux.as_str(), "mcp-stdio", name.as_str()] {
            cmd.push(a);
        }
        t["command"] = toml_edit::value(cmd);
        t["enabled"] = toml_edit::value(false);
        if let Some(d) = s["description"].as_str() {
            t["description"] = toml_edit::value(d);
        }
        table.insert(name, toml_edit::Item::Table(t));
        added.push(name.clone());
    }
    save(&doc)?;
    if !added.is_empty() {
        println!("added (off): {}", added.join(", "));
    }
    if !kept.is_empty() {
        println!("already there, left as is: {}", kept.join(", "));
    }
    println!("Turn one on for every session with `bp mcp enable <name>`, or for one session with /mcp.");
    Ok(())
}

pub fn set_enabled(name: &str, on: bool) -> Result<()> {
    let mut doc = load()?;
    let table = mcp_table(&mut doc);
    let Some(t) = table.get_mut(name).and_then(|i| i.as_table_mut()) else { bail!("no MCP server named {name}; see bp mcp list") };
    t["enabled"] = toml_edit::value(on);
    save(&doc)?;
    println!("{name}: {} in new sessions", if on { "on" } else { "off" });
    Ok(())
}

pub fn remove(name: &str) -> Result<()> {
    let mut doc = load()?;
    if mcp_table(&mut doc).remove(name).is_none() {
        bail!("no MCP server named {name}; see bp mcp list");
    }
    save(&doc)?;
    println!("removed {name}");
    Ok(())
}

fn which(cmd: &str) -> Option<String> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join(cmd)).find(|p| p.is_file()).map(|p| p.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_inline_mcp_table_keeps_its_servers() {
        let mut doc: toml_edit::DocumentMut = "model = \"a/b\"\nmcp = { mine = { command = [\"x\"] } }\n".parse().unwrap();
        let t = mcp_table(&mut doc);
        assert!(t.contains_key("mine"));
        t.insert("new", toml_edit::Item::Table(toml_edit::Table::new()));
        let text = doc.to_string();
        assert!(text.contains("mine") && text.contains("[mcp.new]"), "{text}");
    }
}

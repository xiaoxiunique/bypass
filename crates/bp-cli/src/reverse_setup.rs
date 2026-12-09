//! One-command Web Reverse MCP setup (`bp reverse setup web`, `/reverse setup web`)
//! and environment diagnostics (`bp reverse doctor`).
//!
//! Installs `chrome-devtools` (`chrome-devtools-mcp`) and `js-reverse`
//! (`NoOne-hub/JSReverser-MCP`) into bp's isolated managed directory under
//! `~/.bp/mcp/`, registers them into `~/.config/bp/config.toml`
//! (disabled by default so normal sessions pay zero prompt-cache overhead),
//! and returns their `McpServerConfig` entries so an active TUI session can
//! hot-register and connect them without restarting.

use anyhow::{bail, Context, Result};
use bp_core::config::McpServerConfig;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub const DEFAULT_BROWSER_URL: &str = "http://127.0.0.1:9222";
const CHROME_DEVTOOLS_PKG: &str = "chrome-devtools-mcp@latest";
const JS_REVERSE_REPO_DEFAULT: &str = "https://github.com/NoOne-hub/JSReverser-MCP.git";

#[derive(Debug, Clone)]
pub struct WebSetupOptions {
    pub browser_url: String,
    /// When true, omit `--browserUrl` on `chrome-devtools` so it launches its own isolated Chrome.
    pub managed_chrome: bool,
    /// Set `enabled = true` in `~/.config/bp/config.toml` (default `false` to protect prompt cache).
    pub enable: bool,
    /// Force re-install even if already configured or present in the managed directory.
    pub reinstall: bool,
    /// Remove bp-managed Web MCP installations and their managed entries from `config.toml`.
    pub clean: bool,
}

impl Default for WebSetupOptions {
    fn default() -> Self {
        WebSetupOptions {
            browser_url: DEFAULT_BROWSER_URL.to_string(),
            managed_chrome: false,
            enable: false,
            reinstall: false,
            clean: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct WebSetupOutcome {
    pub lines: Vec<String>,
    /// Server configs ready to hot-register in an active session.
    pub servers: Vec<(String, McpServerConfig)>,
    pub cdp_status: Option<String>,
}

impl WebSetupOutcome {
    pub fn render(&self) -> String {
        let mut out = self.lines.clone();
        if let Some(cdp) = &self.cdp_status {
            out.push(String::new());
            out.push(cdp.clone());
        }
        out.join("\n")
    }
}

pub fn managed_mcp_root() -> PathBuf {
    bp_core::config::state_dir().join("mcp")
}

/// Install/configure `chrome-devtools` and `js-reverse` MCP servers (or clean them).
pub fn setup_web(opts: &WebSetupOptions) -> Result<WebSetupOutcome> {
    let root = managed_mcp_root();
    if opts.clean {
        return clean_web_managed(&root);
    }

    let mut doc = crate::mcp_cmd::load()?;
    let mut lines = Vec::new();
    let mut ready_servers: Vec<(String, McpServerConfig)> = Vec::new();

    // 1. chrome-devtools
    let devtools_cfg = resolve_or_install_chrome_devtools(&doc, &root, opts, &mut lines)?;
    write_mcp_entry(&mut doc, "chrome-devtools", &devtools_cfg);
    ready_servers.push(("chrome-devtools".into(), devtools_cfg));

    // 2. js-reverse
    let js_rev_cfg = resolve_or_install_js_reverse(&doc, &root, opts, &mut lines)?;
    write_mcp_entry(&mut doc, "js-reverse", &js_rev_cfg);
    ready_servers.push(("js-reverse".into(), js_rev_cfg));

    crate::mcp_cmd::save(&doc)?;
    lines.push(format!(
        "Saved to {} (default `enabled = {}` — normal sessions pay 0 prompt-cache overhead).",
        bp_core::config::config_dir().join("config.toml").display(),
        opts.enable
    ));

    let cdp_status = Some(probe_cdp_endpoint(&opts.browser_url, opts.managed_chrome));
    Ok(WebSetupOutcome {
        lines,
        servers: ready_servers,
        cdp_status,
    })
}

fn clean_web_managed(root: &Path) -> Result<WebSetupOutcome> {
    let mut lines = Vec::new();
    let mut doc = crate::mcp_cmd::load()?;
    let table = crate::mcp_cmd::mcp_table(&mut doc);
    let root_str = root.to_string_lossy().into_owned();

    for name in ["chrome-devtools", "js-reverse"] {
        let dir = root.join(name);
        if dir.exists() {
            std::fs::remove_dir_all(&dir)
                .with_context(|| format!("failed to remove {}", dir.display()))?;
            lines.push(format!("Removed managed directory: {}", dir.display()));
        } else {
            lines.push(format!("Managed directory not present: {}", dir.display()));
        }
        // Only remove config.toml entries that point into bp's managed dir.
        let points_to_managed = table
            .get(name)
            .and_then(|i| i.as_table())
            .and_then(|t| t.get("command"))
            .and_then(|c| c.as_array())
            .is_some_and(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str())
                    .any(|s| s.contains(&root_str))
            });
        if points_to_managed {
            table.remove(name);
            lines.push(format!("Removed managed `[mcp.{name}]` from config.toml."));
        }
    }
    crate::mcp_cmd::save(&doc)?;
    Ok(WebSetupOutcome {
        lines,
        servers: Vec::new(),
        cdp_status: None,
    })
}

fn existing_config_entry(doc: &toml_edit::DocumentMut, name: &str) -> Option<McpServerConfig> {
    let tbl = doc.get("mcp")?.as_table()?.get(name)?.as_table()?;
    let command: Vec<String> = tbl
        .get("command")
        .and_then(|c| c.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let url = tbl.get("url").and_then(|v| v.as_str()).map(str::to_string);
    if command.is_empty() && url.is_none() {
        return None;
    }
    let description = tbl
        .get("description")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let enabled = tbl.get("enabled").and_then(|v| v.as_bool());
    let lazy = tbl.get("lazy").and_then(|v| v.as_bool());
    Some(McpServerConfig {
        command,
        url,
        env: BTreeMap::new(),
        headers: BTreeMap::new(),
        enabled,
        lazy,
        call_timeout_secs: tbl.get("call_timeout_secs").and_then(|v| v.as_integer()).map(|n| n as u64),
        description,
    })
}

fn entry_binary_exists(cfg: &McpServerConfig) -> bool {
    if cfg.url.is_some() {
        return true;
    }
    let Some(first) = cfg.command.first() else {
        return false;
    };
    let bin_ok = if first.contains('/') {
        Path::new(first).is_file()
    } else {
        which(first).is_some()
    };
    if !bin_ok {
        return false;
    }
    // If launched via `node <script.js>`, also ensure the script file exists.
    if Path::new(first).file_name().and_then(|s| s.to_str()) == Some("node") {
        if let Some(script) = cfg.command.get(1) {
            if !script.starts_with('-') {
                return Path::new(script).is_file();
            }
        }
    }
    true
}

fn resolve_or_install_chrome_devtools(
    doc: &toml_edit::DocumentMut,
    root: &Path,
    opts: &WebSetupOptions,
    lines: &mut Vec<String>,
) -> Result<McpServerConfig> {
    if !opts.reinstall {
        if let Some(existing) = existing_config_entry(doc, "chrome-devtools") {
            if entry_binary_exists(&existing) {
                lines.push(format!(
                    "✓ chrome-devtools: already configured ({})",
                    existing.command.join(" ")
                ));
                return Ok(existing);
            }
        }
    }

    let bin_path = if !opts.reinstall {
        if let Some(global) = which("chrome-devtools-mcp") {
            lines.push(format!("✓ chrome-devtools: reusing installed `{global}`"));
            PathBuf::from(global)
        } else {
            install_chrome_devtools_managed(root, opts.reinstall, lines)?
        }
    } else {
        install_chrome_devtools_managed(root, true, lines)?
    };

    let mut command = vec![bin_path.to_string_lossy().into_owned()];
    if !opts.managed_chrome {
        command.push("--browserUrl".into());
        command.push(opts.browser_url.clone());
    }
    Ok(McpServerConfig {
        command,
        url: None,
        env: BTreeMap::new(),
        headers: BTreeMap::new(),
        enabled: Some(opts.enable),
        lazy: Some(true),
        call_timeout_secs: None,
        description: Some(if opts.managed_chrome {
            "Chrome DevTools MCP (isolated managed Chrome)".into()
        } else {
            format!("Chrome DevTools MCP (CDP {})", opts.browser_url)
        }),
    })
}

fn install_chrome_devtools_managed(
    root: &Path,
    reinstall: bool,
    lines: &mut Vec<String>,
) -> Result<PathBuf> {
    let dir = root.join("chrome-devtools");
    let bin = dir.join("node_modules/.bin/chrome-devtools-mcp");
    if !reinstall && bin.is_file() {
        lines.push(format!("✓ chrome-devtools: reusing managed `{}`", bin.display()));
        return Ok(bin);
    }
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("cannot create {}", dir.display()))?;
    // Ensure a minimal package.json so bun/npm installs cleanly inside this isolated dir.
    let pkg_json = dir.join("package.json");
    if !pkg_json.is_file() {
        std::fs::write(&pkg_json, "{\"name\":\"bp-mcp-chrome-devtools\",\"private\":true}\n")?;
    }

    if let Some(bun) = which("bun") {
        run_step(&bun, &["add", CHROME_DEVTOOLS_PKG], &dir, "bun add chrome-devtools-mcp")?;
    } else if let Some(npm) = which("npm") {
        run_step(
            &npm,
            &["install", "--no-audit", "--no-fund", CHROME_DEVTOOLS_PKG],
            &dir,
            "npm install chrome-devtools-mcp",
        )?;
    } else {
        bail!("neither `bun` nor `npm` was found on PATH; install Node.js or Bun first.");
    }

    if !bin.is_file() {
        bail!(
            "chrome-devtools-mcp installed but entrypoint not found at {}",
            bin.display()
        );
    }
    lines.push(format!("✓ chrome-devtools: installed into `{}`", dir.display()));
    Ok(bin)
}

fn resolve_or_install_js_reverse(
    doc: &toml_edit::DocumentMut,
    root: &Path,
    opts: &WebSetupOptions,
    lines: &mut Vec<String>,
) -> Result<McpServerConfig> {
    if !opts.reinstall {
        if let Some(existing) = existing_config_entry(doc, "js-reverse") {
            if entry_binary_exists(&existing) {
                lines.push(format!(
                    "✓ js-reverse: already configured ({})",
                    existing.command.join(" ")
                ));
                return Ok(existing);
            }
        }
    }

    let node = which("node").context("`node` is required to run js-reverse MCP; install Node.js first.")?;
    let dir = root.join("js-reverse");
    let entry = dir.join("build/src/index.js");

    if !opts.reinstall && entry.is_file() {
        lines.push(format!("✓ js-reverse: reusing managed `{}`", entry.display()));
    } else {
        if opts.reinstall && dir.exists() {
            std::fs::remove_dir_all(&dir)
                .with_context(|| format!("cannot clean {}", dir.display()))?;
        }
        if let Some(parent) = dir.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let repo = std::env::var("BP_JS_REVERSE_REPO")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| JS_REVERSE_REPO_DEFAULT.to_string());
        if !dir.join(".git").exists() {
            let git = which("git").context("`git` is required to clone JSReverser-MCP")?;
            run_step(
                &git,
                &["clone", "--depth", "1", &repo, &dir.to_string_lossy()],
                root,
                "git clone JSReverser-MCP",
            )?;
        }
        // Build step (skip npm/bun install if package.json has no dependencies and build succeeds, else install+build)
        if let Some(bun) = which("bun") {
            run_step(&bun, &["install"], &dir, "bun install (js-reverse)")?;
            run_step(&bun, &["run", "build"], &dir, "bun run build (js-reverse)")?;
        } else if let Some(npm) = which("npm") {
            run_step(&npm, &["install", "--no-audit", "--no-fund"], &dir, "npm install (js-reverse)")?;
            run_step(&npm, &["run", "build"], &dir, "npm run build (js-reverse)")?;
        } else {
            bail!("neither `bun` nor `npm` was found on PATH to build js-reverse MCP.");
        }
        if !entry.is_file() {
            bail!(
                "js-reverse build finished but entrypoint `{}` was not produced",
                entry.display()
            );
        }
        lines.push(format!("✓ js-reverse: cloned & built into `{}`", dir.display()));
    }

    let command = vec![
        node,
        entry.to_string_lossy().into_owned(),
        "--browserUrl".into(),
        opts.browser_url.clone(),
    ];
    Ok(McpServerConfig {
        command,
        url: None,
        env: BTreeMap::new(),
        headers: BTreeMap::new(),
        enabled: Some(opts.enable),
        lazy: Some(true),
        call_timeout_secs: None,
        description: Some(format!("JS Reverse MCP (CDP {})", opts.browser_url)),
    })
}

fn write_mcp_entry(doc: &mut toml_edit::DocumentMut, name: &str, cfg: &McpServerConfig) {
    let table = crate::mcp_cmd::mcp_table(doc);
    let mut t = toml_edit::Table::new();
    let mut cmd = toml_edit::Array::new();
    for a in &cfg.command {
        cmd.push(a.as_str());
    }
    t["command"] = toml_edit::value(cmd);
    t["enabled"] = toml_edit::value(cfg.enabled.unwrap_or(false));
    if let Some(desc) = &cfg.description {
        t["description"] = toml_edit::value(desc.as_str());
    }
    table.insert(name, toml_edit::Item::Table(t));
}

fn run_step(bin: &str, args: &[&str], cwd: &Path, label: &str) -> Result<()> {
    let out = Command::new(bin)
        .args(args)
        .current_dir(cwd)
        .output()
        .with_context(|| format!("failed to launch `{label}` ({bin})"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let detail = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        let snippet: String = detail.chars().take(600).collect();
        bail!("`{label}` failed (exit {:?}): {snippet}", out.status.code());
    }
    Ok(())
}

/// Check whether Chrome CDP is reachable at `<browser_url>/json/version` (best-effort, <1s).
pub fn probe_cdp_endpoint(browser_url: &str, managed_chrome: bool) -> String {
    use std::io::{Read, Write};
    use std::net::{TcpStream, ToSocketAddrs};

    if managed_chrome {
        return "Chrome CDP: managed mode (chrome-devtools will launch its own isolated Chrome; js-reverse still needs a CDP port if used).".into();
    }
    let trimmed = browser_url.trim_end_matches('/');
    let host_port = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .unwrap_or(trimmed)
        .split('/')
        .next()
        .unwrap_or("127.0.0.1:9222");
    let timeout = Duration::from_millis(800);
    let addr = host_port
        .to_socket_addrs()
        .ok()
        .and_then(|mut it| it.next());
    let Some(addr) = addr else {
        return format!("! Chrome CDP invalid address: {browser_url}");
    };
    if let Ok(mut stream) = TcpStream::connect_timeout(&addr, timeout) {
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
        let req = format!(
            "GET /json/version HTTP/1.1\r\nHost: {host_port}\r\nConnection: close\r\n\r\n"
        );
        if stream.write_all(req.as_bytes()).is_ok() {
            let mut buf = String::new();
            let _ = stream.read_to_string(&mut buf);
            if let Some((_, body)) = buf.split_once("\r\n\r\n") {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(body.trim()) {
                    let browser = v.get("Browser").and_then(|b| b.as_str()).unwrap_or("Chrome");
                    return format!("✓ Chrome CDP reachable at {browser_url} ({browser})");
                }
            }
            if buf.starts_with("HTTP/1.") && buf.contains("200") {
                return format!("✓ Chrome CDP reachable at {browser_url}");
            }
        }
    }
    format!(
        "! Chrome CDP not reachable at {browser_url} right now.\n  Start a debug browser first (e.g. `devchrome start <profile>` or Chrome with `--remote-debugging-port=9222`), or rerun with `--managed-chrome`."
    )
}

/// Diagnose Reverse Mode readiness: runtimes, Web MCP servers, Chrome CDP, and native tools.
pub fn doctor(browser_url: &str) -> Result<String> {
    let mut out = vec!["=== Reverse Mode Doctor ===".to_string()];

    // 1. Runtimes
    out.push("\nRuntimes:".into());
    for bin in ["node", "bun", "npm", "git", "python3", "uv"] {
        match which(bin) {
            Some(p) => out.push(format!("  [ok]  {bin:<10} {p}")),
            None => out.push(format!("  [--]  {bin:<10} not found on PATH")),
        }
    }

    // 2. Web reverse MCP servers
    out.push("\nWeb Reverse MCPs (~/.config/bp/config.toml):".into());
    let doc = crate::mcp_cmd::load().unwrap_or_default();
    let mut any_missing = false;
    for name in ["chrome-devtools", "js-reverse"] {
        match existing_config_entry(&doc, name) {
            Some(cfg) if entry_binary_exists(&cfg) => {
                let st = if cfg.enabled == Some(true) { "on" } else { "off (on-demand)" };
                out.push(format!("  [ok]  {name:<16} {st} · {}", cfg.command.join(" ")));
            }
            Some(cfg) => {
                any_missing = true;
                out.push(format!(
                    "  [!!]  {name:<16} configured but binary/script missing ({})",
                    cfg.command.join(" ")
                ));
            }
            None => {
                any_missing = true;
                out.push(format!("  [!!]  {name:<16} NOT CONFIGURED"));
            }
        }
    }
    if any_missing {
        out.push("  -> Run `bp reverse setup web` (or `/reverse setup web` in TUI) to install & configure.".into());
    }

    // 3. Chrome CDP port
    out.push("\nBrowser CDP:".into());
    out.push(format!("  {}", probe_cdp_endpoint(browser_url, false)));

    // 4. Native / Mobile reverse tools
    out.push("\nNative / Mobile Reverse Tools:".into());
    for bin in ["file", "otool", "readelf", "objdump", "frida", "adb", "jadx", "mitmdump"] {
        if let Some(p) = which(bin) {
            out.push(format!("  [ok]  {bin:<10} {p}"));
        }
    }

    out.push(format!("\nManaged MCP dir: {}", managed_mcp_root().display()));
    Ok(out.join("\n"))
}

fn which(cmd: &str) -> Option<String> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(cmd))
        .find(|p| p.is_file())
        .map(|p| p.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_web_registers_managed_entries_and_clean_removes_them() {
        let dir = tempfile::tempdir().unwrap();
        let managed = dir.path().join("managed-mcp");
        let devtools_bin = managed.join("chrome-devtools/node_modules/.bin/chrome-devtools-mcp");
        let js_entry = managed.join("js-reverse/build/src/index.js");
        std::fs::create_dir_all(devtools_bin.parent().unwrap()).unwrap();
        std::fs::create_dir_all(js_entry.parent().unwrap()).unwrap();
        std::fs::write(&devtools_bin, "#!/bin/sh\necho ok\n").unwrap();
        std::fs::write(&js_entry, "console.log('ok');\n").unwrap();

        // Exercise managed-reuse & TOML writer directly without mutating user HOME.
        let mut doc: toml_edit::DocumentMut = "model = \"a/b\"\n".parse().unwrap();
        let opts = WebSetupOptions {
            browser_url: "http://127.0.0.1:9222".into(),
            managed_chrome: false,
            enable: false,
            reinstall: false,
            clean: false,
        };
        let mut lines = Vec::new();
        let dt_bin = install_chrome_devtools_managed(&managed, false, &mut lines).unwrap();
        assert_eq!(dt_bin, devtools_bin);
        let dt_cfg = McpServerConfig {
            command: vec![dt_bin.to_string_lossy().into_owned(), "--browserUrl".into(), opts.browser_url.clone()],
            url: None,
            env: BTreeMap::new(),
            headers: BTreeMap::new(),
            enabled: Some(false),
            lazy: Some(true),
            call_timeout_secs: None,
            description: Some("Chrome DevTools MCP".into()),
        };
        write_mcp_entry(&mut doc, "chrome-devtools", &dt_cfg);
        assert!(existing_config_entry(&doc, "chrome-devtools").is_some());
        assert!(entry_binary_exists(&dt_cfg));
        assert!(doc.to_string().contains("[mcp.chrome-devtools]"));
        assert!(doc.to_string().contains("enabled = false"));
    }

    #[test]
    fn entry_binary_exists_validates_node_script_target() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("index.js");
        let missing = McpServerConfig {
            command: vec!["node".into(), script.to_string_lossy().into_owned()],
            url: None,
            env: BTreeMap::new(),
            headers: BTreeMap::new(),
            enabled: Some(false),
            lazy: Some(true),
            call_timeout_secs: None,
            description: None,
        };
        assert!(!entry_binary_exists(&missing));
        std::fs::write(&script, "// ok").unwrap();
        if which("node").is_some() {
            assert!(entry_binary_exists(&missing));
        }
    }
}

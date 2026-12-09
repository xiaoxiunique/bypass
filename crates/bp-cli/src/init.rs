//! `bp init`: check and set bp up on this machine, item by item, safe to run
//! again — on PATH, the default model usable, the scheduler running, MCP
//! servers ready, the optional CLI tools offered; OpenCode's and CC Switch's
//! providers offered first, with a default model from them. And `/init`: have the agent write the project's AGENTS.md.

use anyhow::Result;
use std::path::Path;

fn line(ok: bool, what: &str, detail: &str) {
    println!("{} {what:<16} {detail}", if ok { "✓" } else { "✗" });
}

fn on_path(name: &str) -> Option<std::path::PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

pub fn run(cwd: &Path) -> Result<()> {
    let mut problems = 0;
    // On PATH: the scheduler and external hosts start `bp` by name.
    match on_path("bp") {
        Some(p) => line(true, "bp on PATH", &p.display().to_string()),
        None => {
            problems += 1;
            line(
                false,
                "bp on PATH",
                &format!(
                    "not found; link it: ln -s {} ~/.local/bin/bp",
                    std::env::current_exe()
                        .map(|e| e.display().to_string())
                        .unwrap_or_default()
                ),
            );
        }
    }
    let cfg_path = bp_core::config::config_dir().join("config.toml");
    let cfg = match bp_core::Config::load(cwd) {
        Ok(c) => c,
        Err(e) => {
            line(false, "config", &format!("{}: {e:#}", cfg_path.display()));
            anyhow::bail!("invalid config at {}: {e:#}", cfg_path.display());
        }
    };
    // Providers other tools already have on this machine, offered first so
    // the checks below see them.
    let mut cfg = if imports(&cfg)? { bp_core::Config::load(cwd)? } else { cfg };
    let registry = bp_core::config::registry()?;
    if cfg.model.is_none() && (pick_model(&cfg, &registry)? || (std::io::IsTerminal::is_terminal(&std::io::stdin()) && paste_key(&cfg)?)) {
        cfg = bp_core::Config::load(cwd)?;
    }
    let models = cfg.all_models();
    if cfg_path.exists() {
        line(true, "config", &cfg_path.display().to_string());
    } else if !models.is_empty() {
        line(
            true,
            "config",
            &format!("using environment variables (no {})", cfg_path.display()),
        );
    } else {
        line(
            false,
            "config",
            &format!("{} (not found; run `bp config` or export an API key)", cfg_path.display()),
        );
    }
    let providers: std::collections::BTreeSet<&str> = models
        .iter()
        .filter_map(|(m, _)| m.split('/').next())
        .collect();
    if models.is_empty() {
        problems += 1;
    }
    line(
        !models.is_empty(),
        "models",
        &format!(
            "{} from {} providers (bp models lists them)",
            models.len(),
            providers.len()
        ),
    );
    match cfg.default_model() {
        Ok(spec) => match cfg.resolve_model(spec, &registry) {
            Ok(_) => line(true, "default model", spec),
            Err(e) => {
                problems += 1;
                line(false, "default model", &format!("{spec}: {e:#}"));
            }
        },
        Err(_) => {
            problems += 1;
            line(
                false,
                "default model",
                "none: export ANTHROPIC_API_KEY / OPENAI_API_KEY / OPENROUTER_API_KEY / DEEPSEEK_API_KEY, or set `model = \"provider/model\"` via `bp config`",
            );
        }
    }
    if cfg!(target_os = "macos") {
        match crate::sched::ensure() {
            Ok(s) => line(true, "scheduler", &s),
            Err(e) => {
                problems += 1;
                line(
                    false,
                    "scheduler",
                    &format!("{e} (cron jobs and wake-ups will not run)"),
                );
            }
        }
    } else {
        line(
            true,
            "scheduler",
            "macOS launchd only (use systemd/cron to run `bp scheduler run`)",
        );
    }
    let on = cfg
        .mcp
        .values()
        .filter(|m| m.enabled != Some(false))
        .count();
    line(
        true,
        "MCP",
        &format!(
            "{} servers, {on} on by default (/mcp switches them)",
            cfg.mcp.len()
        ),
    );
    cli_tools();
    println!(
        "{}",
        if problems == 0 {
            "bp is ready."
        } else {
            "Fix the ✗ items above, then run `bp init` again."
        }
    );
    Ok(())
}

/// Command-line tools the system prompt points the model at when they are
/// installed, with their Homebrew formula.
const TOOLS: &[(&str, &str)] = &[
    ("rg", "ripgrep"),
    ("fd", "fd"),
    ("uv", "uv"),
    ("bun", "bun"),
    ("jq", "jq"),
    ("sd", "sd"),
    ("ast-grep", "ast-grep"),
    ("yq", "yq"),
    ("gh", "gh"),
    ("shellcheck", "shellcheck"),
];

/// Optional, so a missing one is not a ✗: listed, and installed with
/// Homebrew when the user says yes.
fn cli_tools() {
    let missing: Vec<&(&str, &str)> = TOOLS.iter().filter(|(bin, _)| on_path(bin).is_none()).collect();
    if missing.is_empty() {
        let all: Vec<&str> = TOOLS.iter().map(|(bin, _)| *bin).collect();
        line(true, "CLI tools", &all.join(", "));
        return;
    }
    let bins: Vec<&str> = missing.iter().map(|(bin, _)| *bin).collect();
    println!("- {:<16} not installed: {} (optional; bp searches with rg, runs Python with uv, …)", "CLI tools", bins.join(", "));
    if on_path("brew").is_none() {
        let pm: Vec<&str> = bins.iter().copied().filter(|b| !matches!(*b, "uv" | "bun")).collect();
        let mut how = Vec::new();
        if !pm.is_empty() {
            how.push(format!("{} with your package manager", pm.join(", ")));
        }
        if bins.contains(&"uv") {
            how.push("uv: curl -LsSf https://astral.sh/uv/install.sh | sh".into());
        }
        if bins.contains(&"bun") {
            how.push("bun: curl -fsSL https://bun.sh/install | bash".into());
        }
        println!("  install {}", how.join("; "));
        return;
    }
    let formulas: Vec<&str> = missing.iter().map(|(_, f)| *f).collect();
    let cmd = format!("brew install {}", formulas.join(" "));
    use std::io::{IsTerminal, Write};
    if !std::io::stdin().is_terminal() {
        println!("  install them: {cmd}");
        return;
    }
    print!("  Install them now ({cmd})? [y/N] ");
    let _ = std::io::stdout().flush();
    let mut answer = String::new();
    let _ = std::io::stdin().read_line(&mut answer);
    if !matches!(answer.trim(), "y" | "Y" | "yes") {
        return;
    }
    match std::process::Command::new("brew").arg("install").args(&formulas).status() {
        Ok(s) if s.success() => line(true, "CLI tools", &format!("installed {}", bins.join(", "))),
        Ok(s) => line(false, "CLI tools", &format!("`{cmd}` exited with {s}")),
        Err(e) => line(false, "CLI tools", &format!("cannot run brew: {e}")),
    }
}

/// `bp` started with no model, on a terminal: the part of `bp init` that
/// makes it usable (OpenCode's and CC Switch's providers, a default model),
/// before the TUI. False when nothing was set up.
pub fn first_run(cwd: &Path) -> Result<bool> {
    println!("bp has no model yet. Looking for providers on this machine (`bp init` checks the rest):");
    let cfg = bp_core::Config::load(cwd)?;
    let cfg = if imports(&cfg)? { bp_core::Config::load(cwd)? } else { cfg };
    if pick_model(&cfg, &bp_core::config::registry()?)? {
        return Ok(true);
    }
    paste_key(&cfg)
}

/// A vendor whose API key can be pasted in when nothing else is set up.
struct Vendor {
    name: &'static str,
    label: &'static str,
    base: &'static str,
    /// Answers 200 to a good key and 401 to a bad one.
    check: &'static str,
    /// The models offered first, as the vendor names them.
    prefer: &'static [&'static str],
}

const VENDORS: &[Vendor] = &[
    Vendor { name: "deepseek", label: "DeepSeek", base: "https://api.deepseek.com/v1", check: "https://api.deepseek.com/v1/models", prefer: &["deepseek-flash", "deepseek-v4-pro"] },
    Vendor { name: "kimi", label: "Kimi (Moonshot)", base: "https://api.moonshot.cn/v1", check: "https://api.moonshot.cn/v1/models", prefer: &["kimi-k3", "kimi-k2.6"] },
    Vendor { name: "glm", label: "Zhipu GLM", base: "https://open.bigmodel.cn/api/paas/v4", check: "https://open.bigmodel.cn/api/paas/v4/models", prefer: &["glm-5.4", "glm-5.3"] },
    // Its `/models` is public; a key is checked on `/key`.
    Vendor { name: "openrouter", label: "OpenRouter", base: "https://openrouter.ai/api/v1", check: "https://openrouter.ai/api/v1/key", prefer: &["deepseek/deepseek-v4.1-flash", "anthropic/claude-sonnet-5-5", "openai/gpt-6.1-sol", "moonshotai/kimi-k3"] },
];

/// Nothing on this machine to use: an API key pasted in for one vendor,
/// checked against it, and written to config.toml (mode 600) as
/// `[provider.<name>]` with the vendor's models, one of them the default.
fn paste_key(cfg: &bp_core::Config) -> Result<bool> {
    use std::io::Write;
    println!("- {:<16} none found here; paste an API key for one of:", "providers");
    for (i, v) in VENDORS.iter().enumerate() {
        println!("    {}) {}", i + 1, v.label);
    }
    print!("  Pick one (Enter skips): ");
    let _ = std::io::stdout().flush();
    let mut answer = String::new();
    let _ = std::io::stdin().read_line(&mut answer);
    let Some(v) = answer.trim().parse::<usize>().ok().and_then(|i| VENDORS.get(i.wrapping_sub(1))) else { return Ok(false) };
    if cfg.provider.contains_key(v.name) {
        println!("  [provider.{}] is set up already; set `model` in config.toml (`bp config`)", v.name);
        return Ok(false);
    }
    for _ in 0..3 {
        let key = read_secret(&format!("  {} API key (hidden): ", v.label))?;
        if key.is_empty() {
            return Ok(false);
        }
        let models = match tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(vendor_models(v, &key))) {
            Ok(m) if !m.is_empty() => m,
            Ok(_) => {
                println!("  {} lists no chat models for this key", v.label);
                return Ok(false);
            }
            Err(e) => {
                println!("  {e}");
                continue;
            }
        };
        println!("  Default model:");
        for (i, m) in models.iter().take(9).enumerate() {
            println!("    {}) {}/{m}", i + 1, v.name);
        }
        print!("  Pick one [1]: ");
        let _ = std::io::stdout().flush();
        let mut answer = String::new();
        let _ = std::io::stdin().read_line(&mut answer);
        let i = answer.trim().parse::<usize>().ok().filter(|i| (1..=models.len().min(9)).contains(i)).unwrap_or(1);
        let mut doc = crate::mcp_cmd::load()?;
        let mut t = toml_edit::Table::new();
        t["base_url"] = toml_edit::value(v.base);
        t["api_key"] = toml_edit::value(key.as_str());
        t["models"] = toml_edit::value(models.iter().collect::<toml_edit::Array>());
        if !doc.contains_key("provider") {
            let mut p = toml_edit::Table::new();
            p.set_implicit(true);
            doc["provider"] = toml_edit::Item::Table(p);
        }
        doc["provider"][v.name] = toml_edit::Item::Table(t);
        doc["model"] = toml_edit::value(format!("{}/{}", v.name, models[i - 1]));
        crate::mcp_cmd::save(&doc)?;
        println!("  saved to {}", bp_core::config::config_dir().join("config.toml").display());
        return Ok(true);
    }
    Ok(false)
}

/// The vendor's chat models for `key`, its preferred ones first; an error
/// says why the key is no good. A long list (OpenRouter's hundreds) is cut
/// to the preferred ones.
async fn vendor_models(v: &Vendor, key: &str) -> std::result::Result<Vec<String>, String> {
    let client = reqwest::Client::new();
    let timeout = std::time::Duration::from_secs(15);
    let r = client.get(v.check).timeout(timeout).bearer_auth(key).send().await.map_err(|e| format!("cannot reach {}: {e}", v.label))?;
    match r.status().as_u16() {
        401 | 403 => return Err(format!("{} refused the key ({}); paste it again, or Enter to stop", v.label, r.status())),
        s if !(200..300).contains(&s) => return Err(format!("{} answered {}", v.label, r.status())),
        _ => {}
    }
    let list: serde_json::Value = if v.check.ends_with("/models") {
        r.json().await.map_err(|e| e.to_string())?
    } else {
        let r = client.get(format!("{}/models", v.base)).timeout(timeout).send().await.map_err(|e| e.to_string())?;
        r.json().await.map_err(|e| e.to_string())?
    };
    Ok(chat_models(&list, v.prefer))
}

fn chat_models(list: &serde_json::Value, prefer: &[&str]) -> Vec<String> {
    let mut ids: Vec<String> = list["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m["id"].as_str())
        .filter(|id| !["embedding", "image", "tts", "whisper", "audio", "rerank", "ocr"].iter().any(|w| id.contains(w)))
        .map(str::to_string)
        .collect();
    ids.sort();
    ids.dedup();
    let first: Vec<String> = prefer.iter().filter(|p| ids.iter().any(|i| i == *p)).map(|p| p.to_string()).collect();
    if ids.len() > 30 && !first.is_empty() {
        return first;
    }
    ids.retain(|i| !first.contains(i));
    first.into_iter().chain(ids).collect()
}

/// A line typed with nothing shown, for a key.
fn read_secret(prompt: &str) -> Result<String> {
    use crossterm::event::{read, Event, KeyCode, KeyEventKind, KeyModifiers};
    use std::io::Write;
    print!("{prompt}");
    let _ = std::io::stdout().flush();
    crossterm::terminal::enable_raw_mode()?;
    let mut s = String::new();
    let r = loop {
        match read() {
            Ok(Event::Key(k)) if k.kind != KeyEventKind::Release => match k.code {
                KeyCode::Enter => break Ok(()),
                KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => break Err(anyhow::anyhow!("cancelled")),
                KeyCode::Char(c) => s.push(c),
                KeyCode::Backspace => {
                    s.pop();
                }
                _ => {}
            },
            Ok(Event::Paste(p)) => s.push_str(&p),
            Ok(_) => {}
            Err(e) => break Err(e.into()),
        }
    };
    let _ = crossterm::terminal::disable_raw_mode();
    println!();
    r.map(|_| s.trim().to_string())
}

/// `question [Y/n]` on the terminal; Enter is yes.
fn ask(question: &str) -> bool {
    use std::io::Write;
    print!("  {question} [Y/n] ");
    let _ = std::io::stdout().flush();
    let mut answer = String::new();
    let _ = std::io::stdin().read_line(&mut answer);
    matches!(answer.trim(), "" | "y" | "Y" | "yes")
}

/// OpenCode's logins (its Go and Zen plans, the keys it holds), CC Switch's
/// entries and magpie's gateway, found here and not read yet: offered for
/// bp to read at every start. Off until the user says yes, as they are
/// another program's credentials; yes sets `opencode_import`,
/// `ccswitch_import` or `magpie_import`.
fn imports(cfg: &bp_core::Config) -> Result<bool> {
    use std::io::IsTerminal;
    let tty = std::io::stdin().is_terminal();
    let mut doc = crate::mcp_cmd::load()?;
    let mut changed = false;
    if cfg.opencode_import != Some(true) {
        let found: Vec<String> = bp_core::opencode::providers().into_keys().collect();
        if !found.is_empty() {
            println!("- {:<16} signed in: {}", "OpenCode", found.join(", "));
            if !tty {
                println!("  to use them: `opencode_import = true` in config.toml");
            } else if ask("Use these providers in bp?") {
                doc["opencode_import"] = toml_edit::value(true);
                changed = true;
            }
        }
    }
    if cfg.ccswitch_import != Some(true) {
        let codex: Vec<String> = bp_core::ccswitch::providers(&[]).into_keys().collect();
        let claude = bp_core::ccswitch::claude_names();
        if !codex.is_empty() || !claude.is_empty() {
            let mut what = Vec::new();
            if !codex.is_empty() {
                what.push(format!("Codex {}", codex.join(", ")));
            }
            if !claude.is_empty() {
                what.push(format!("Claude Code {}", claude.join(", ")));
            }
            println!("- {:<16} {}", "CC Switch", what.join("; "));
            if !tty {
                println!("  to use them: `ccswitch_import = true` and `ccswitch_claude = [<names>]` in config.toml");
            } else if ask("Use these providers in bp?") {
                doc["ccswitch_import"] = toml_edit::value(true);
                if !claude.is_empty() && cfg.ccswitch_claude.is_none() {
                    doc["ccswitch_claude"] = toml_edit::value(claude.iter().collect::<toml_edit::Array>());
                }
                changed = true;
            }
        }
    }
    if cfg.magpie_import != Some(true) {
        // The gateway's list now, so the models are there to pick from.
        let up = tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(bp_core::magpie::refresh()));
        if up || bp_core::magpie::installed() {
            let n: usize = bp_core::magpie::providers().values().map(|p| p.models.len()).sum();
            let state = if up { format!("gateway at {}, {n} models", bp_core::magpie::base()) } else { format!("installed, gateway at {} not answering", bp_core::magpie::base()) };
            println!("- {:<16} {state}", "magpie");
            if !tty {
                println!("  to use it: `magpie_import = true` in config.toml");
            } else if ask("Use magpie's models in bp?") {
                doc["magpie_import"] = toml_edit::value(true);
                changed = true;
            }
        }
    }
    if changed {
        crate::mcp_cmd::save(&doc)?;
    }
    Ok(changed)
}

/// No default model yet: one per provider offered, OpenCode Go first (the
/// plan is for exactly this), then magpie's, a CC Switch entry with the
/// model it names; the first unless the user picks another.
fn pick_model(cfg: &bp_core::Config, registry: &bp_llm::models::Registry) -> Result<bool> {
    use std::io::{IsTerminal, Write};
    let mut names: Vec<&String> = cfg.provider.keys().collect();
    names.sort_by_key(|n| match cfg.provider[*n].source.as_deref() {
        _ if n.as_str() == "opencode-go" => 0,
        Some("magpie") => 1,
        Some("cc-switch") => 2,
        _ => 3,
    });
    let named: std::collections::BTreeMap<String, String> = if cfg.ccswitch_import == Some(true) {
        bp_core::ccswitch::named_models(cfg.ccswitch_claude.as_deref().unwrap_or(&[])).into_iter().collect()
    } else {
        Default::default()
    };
    let all = cfg.all_models();
    let mut options = Vec::new();
    for name in names {
        let prefix = format!("{name}/");
        let mine: Vec<&str> = all.iter().filter_map(|(m, _)| m.strip_prefix(&prefix)).collect();
        // bp's prompts and defaults are tuned on DeepSeek v4.1 Flash.
        let pick = named.get(name).map(String::as_str).filter(|m| mine.contains(m)).or_else(|| mine.iter().copied().find(|m| *m == "deepseek-v4.1-flash" || m.ends_with("/deepseek-v4.1-flash"))).or_else(|| mine.first().copied());
        if let Some(m) = pick {
            let spec = format!("{name}/{m}");
            if cfg.resolve_model(&spec, registry).is_ok() {
                options.push(spec);
            }
        }
    }
    if options.is_empty() {
        return Ok(false);
    }
    if !std::io::stdin().is_terminal() {
        println!("  no default model: set `model = \"{}\"` in config.toml (bp models lists the rest)", options[0]);
        return Ok(false);
    }
    println!("  Default model:");
    for (i, o) in options.iter().take(9).enumerate() {
        println!("    {}) {o}", i + 1);
    }
    print!("  Pick one [1] (bp models lists every model): ");
    let _ = std::io::stdout().flush();
    let mut answer = String::new();
    let _ = std::io::stdin().read_line(&mut answer);
    let i = answer.trim().parse::<usize>().ok().filter(|i| (1..=options.len().min(9)).contains(i)).unwrap_or(1);
    let mut doc = crate::mcp_cmd::load()?;
    doc["model"] = toml_edit::value(options[i - 1].as_str());
    crate::mcp_cmd::save(&doc)?;
    Ok(true)
}

/// `bp config`: the config file in the user's editor, then parsed, so a
/// mistake is told now rather than at the next start.
pub fn edit_config() -> Result<i32> {
    let path = bp_core::config::config_dir().join("config.toml");
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let status = open_in_editor(&path)?;
    if !status.success() {
        return Ok(status.code().unwrap_or(1));
    }
    match bp_core::Config::load(&std::env::current_dir()?) {
        Ok(_) => {
            println!("✓ {} is valid", path.display());
            Ok(0)
        }
        Err(e) => {
            eprintln!(
                "✗ {}: {e:#}
  run `bp config` again to fix it",
                path.display()
            );
            Ok(1)
        }
    }
}

/// $VISUAL / $EDITOR (vim if unset) on `path`, waited for.
fn open_in_editor(path: &Path) -> Result<std::process::ExitStatus> {
    let editor = ["VISUAL", "EDITOR"]
        .iter()
        .filter_map(|v| std::env::var(v).ok())
        .find(|e| !e.trim().is_empty())
        .unwrap_or_else(|| "vim".into());
    // `code -w` and the like: the program, then its own arguments.
    let mut parts = editor.split_whitespace();
    let program = parts.next().unwrap_or("vim");
    std::process::Command::new(program)
        .args(parts)
        .arg(path)
        .status()
        .map_err(|e| anyhow::anyhow!("cannot start {program}: {e}"))
}

/// `bp prompt <model>`: that model's system prompt in the user's editor, as
/// `~/.config/bp/prompts/<id>.md`, seeded from the built-in prompt it uses
/// now. `provider/model` is accepted; the file is keyed by the model id alone.
pub fn edit_prompt(spec: &str) -> Result<i32> {
    let cfg = bp_core::Config::load(&std::env::current_dir()?)?;
    let id = match spec.split_once('/') {
        Some((p, id)) if cfg.provider.contains_key(p) => id,
        _ => spec,
    };
    let path = bp_core::prompt::custom_path(id);
    let named = bp_core::config::registry()?.resolve(id).0.prompt;
    if !path.is_file() {
        std::fs::create_dir_all(path.parent().unwrap())?;
        std::fs::write(&path, bp_core::prompt::base_prompt(&named))?;
    }
    let status = open_in_editor(&path)?;
    if !status.success() {
        return Ok(status.code().unwrap_or(1));
    }
    println!(
        "✓ {id} uses {} in new sessions; delete it to go back to the built-in `{named}` prompt",
        path.display()
    );
    Ok(0)
}

const INIT_PROMPT: &str = "Analyze this repository and write an AGENTS.md at its root, for coding agents (like you) that will work here. If one exists, improve it in place: keep what is still true, correct what is not, and never drop the user's own rules.

Find things out by reading, not guessing: manifests and build files, CI configuration, existing docs (README, CONTRIBUTING, docs/), the git history, and rules written for other agents (CLAUDE.md, .cursor/rules/, .cursorrules, .github/copilot-instructions.md) — fold what they say in.

Cover, briefly and concretely:
- Project structure: what lives where (only the directories that matter).
- Commands: build, lint and format, test — and how to run a single test.
- Code style: language versions, formatting, imports, naming, error handling, the patterns the code follows.
- Testing: the framework, where tests live, how they are named.
- Commits and pull requests: the convention the history shows.
- Anything surprising: generated files, required environment variables, things not to touch.

Keep it short — about 30 to 60 lines of terse bullets — in the language of the existing docs (English if there are none). Check the commands you list (run them when that is cheap). End by saying what you wrote and what you could not determine.";

/// `/init [notes]` as the message to send.
pub fn prompt(args: &str) -> String {
    let extra = if args.trim().is_empty() {
        String::new()
    } else {
        format!("\n\nThe user adds: {}", args.trim())
    };
    format!("<command-name>/init</command-name>\n{INIT_PROMPT}{extra}")
}

/// `text` as sent: `/init …` becomes the AGENTS.md request.
pub fn expand(text: &str) -> Option<String> {
    let rest = text.trim().strip_prefix("/init")?;
    (rest.is_empty() || rest.starts_with(char::is_whitespace)).then(|| prompt(rest))
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_vendors_chat_models_come_preferred_first() {
        let v = serde_json::json!({"data": [{"id": "deepseek-v4-pro"}, {"id": "deepseek-flash"}, {"id": "text-embedding-3"}]});
        assert_eq!(super::chat_models(&v, &["deepseek-flash", "deepseek-v4-pro"]), ["deepseek-flash", "deepseek-v4-pro"]);
        let many = serde_json::json!({"data": (0..40).map(|i| serde_json::json!({"id": format!("m{i}")})).chain([serde_json::json!({"id": "x/best"})]).collect::<Vec<_>>()});
        assert_eq!(super::chat_models(&many, &["x/best", "x/gone"]), ["x/best"], "a long list is cut to the preferred");
    }

    #[test]
    fn slash_init_expands_with_notes() {
        let p = super::expand("/init focus on the rust crates").unwrap();
        assert!(
            p.starts_with("<command-name>/init</command-name>\nAnalyze this repository")
                && p.ends_with("The user adds: focus on the rust crates")
        );
        assert!(super::expand("/initiate").is_none());
        assert!(super::expand("/init").is_some());
    }
}

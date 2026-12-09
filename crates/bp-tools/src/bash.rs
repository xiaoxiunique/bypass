//! bash: runs a command with `$SHELL -c` (zsh here), keeps the output's
//! tail, saves everything to a file when it is cut, kills the whole process
//! group on abort or on a timeout the model asked for. Output format follows
//! OpenCode's shell tool.
//!
//! Waiting costs no turns: a command that outlives the default timeout goes
//! on in the background and its end is reported (`terminals`), a background
//! command can be waited on until it is ready (`until_output`, `until`), and
//! a foreground command that would only sit in `sleep` is refused.

use async_trait::async_trait;
use bp_core::tool::{arg_opt_str, arg_str, arg_u64};
use bp_core::{Tool, ToolCtx, ToolOutput};
use serde_json::{json, Value};
use std::io::Write;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::io::AsyncReadExt;

pub const DEFAULT_TIMEOUT_MS: u64 = 120_000;
/// How long `run_in_background` with a readiness condition waits in the
/// call itself; after that the session is told when it is ready.
const READY_INLINE: Duration = Duration::from_secs(60);
const READY_LIMIT: Duration = Duration::from_secs(30 * 60);
/// A foreground `sleep` this long or longer is refused.
const SLEEP_LIMIT_SECS: f64 = 5.0;
pub const MAX_LINES: usize = 2000;
pub const MAX_BYTES: usize = 50 * 1024;

pub struct BashTool {
    pub shell: String,
    pub tmp_dir: PathBuf,
    /// When a command without its own `timeout` moves to the background.
    pub default_timeout_ms: u64,
}

impl BashTool {
    pub fn new(tmp_dir: PathBuf) -> Self {
        let shell = pick_posix_shell();
        let _ = std::fs::create_dir_all(&tmp_dir);
        BashTool { shell, tmp_dir, default_timeout_ms: DEFAULT_TIMEOUT_MS }
    }
}

/// Choose a POSIX-compatible shell: honours `$SHELL` for sh/bash/zsh/dash/ksh,
/// falls back to `/bin/bash` or `/bin/sh` for non-POSIX shells (`fish`, `csh`,
/// `tcsh`, `nu`, `elvish`) or minimal Linux containers without zsh.
pub fn pick_posix_shell() -> String {
    if let Ok(s) = std::env::var("SHELL") {
        let s = s.trim();
        if !s.is_empty() && std::path::Path::new(s).is_file() {
            let name = std::path::Path::new(s)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("");
            if !matches!(name, "fish" | "csh" | "tcsh" | "nu" | "elvish") {
                return s.to_string();
            }
        }
    }
    if std::path::Path::new("/bin/bash").is_file() {
        "/bin/bash".into()
    } else {
        "/bin/sh".into()
    }
}

/// OpenCode's `tail`: last lines within both limits. If a single line exceeds
/// `max_bytes`, returns its valid UTF-8 tail instead of an empty string.
pub fn tail(text: &str, max_lines: usize, max_bytes: usize) -> (String, bool) {
    let lines: Vec<&str> = text.split('\n').collect();
    if lines.len() <= max_lines && text.len() <= max_bytes {
        return (text.to_string(), false);
    }
    let mut out: Vec<&str> = Vec::new();
    let mut bytes = 0;
    for l in lines.iter().rev() {
        if out.len() >= max_lines {
            break;
        }
        let size = l.len() + usize::from(!out.is_empty());
        if bytes + size > max_bytes {
            if out.is_empty() && max_bytes > 0 {
                let mut start = l.len().saturating_sub(max_bytes);
                while start < l.len() && !l.is_char_boundary(start) {
                    start += 1;
                }
                out.push(&l[start..]);
            }
            break;
        }
        out.push(l);
        bytes += size;
    }
    out.reverse();
    (out.join("\n"), true)
}

/// Terminal output as text: escape sequences (colours, cursor moves,
/// window titles) dropped, and a line redrawn with `\r` (a progress bar)
/// kept as it was last drawn. Programs that ignore `NO_COLOR` still send
/// them, and they would cost the model tokens and break the TUI.
pub fn clean_output(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match it.next() {
            // CSI: parameters, then one final byte in @..~.
            Some('[') => {
                while let Some(&n) = it.peek() {
                    it.next();
                    if ('@'..='~').contains(&n) {
                        break;
                    }
                }
            }
            // OSC: up to BEL or ESC \.
            Some(']') => {
                while let Some(n) = it.next() {
                    if n == '\x07' || (n == '\x1b' && it.peek() == Some(&'\\')) {
                        if n == '\x1b' {
                            it.next();
                        }
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    if !out.contains('\r') {
        return out;
    }
    out.split('\n').map(|l| l.trim_end_matches('\r').rsplit('\r').next().unwrap_or("")).collect::<Vec<_>>().join("\n")
}

/// Signals the process group `pid` leads. Never pid 0: `kill(0, …)` would
/// hit bp's own group.
fn kill_group(pid: u32, sig: i32) {
    if let Ok(p) = i32::try_from(pid) {
        if p > 0 {
            unsafe {
                libc::kill(-p, sig);
            }
        }
    }
}

/// Why a foreground command would only wait: a `sleep` of `SLEEP_LIMIT_SECS`
/// or more, or a `while`/`until` loop that polls with `sleep`.
pub fn waits_in_sleep(command: &str) -> Option<String> {
    static SLEEP: OnceLock<regex::Regex> = OnceLock::new();
    static POLL: OnceLock<regex::Regex> = OnceLock::new();
    let sleep = SLEEP.get_or_init(|| regex::Regex::new(r"(?:^|[\s;&|(])sleep\s+(\d+(?:\.\d+)?)([smh]?)\b").unwrap());
    let poll = POLL.get_or_init(|| regex::Regex::new(r"(?s)\b(?:while|until)\b.*\bsleep\b").unwrap());
    for c in sleep.captures_iter(command) {
        // `sleep 20 &` runs alongside, it does not hold the command.
        let rest = command[c.get(0).unwrap().end()..].trim_start();
        if rest.starts_with('&') && !rest.starts_with("&&") {
            continue;
        }
        let n: f64 = c[1].parse().unwrap_or(0.0);
        let secs = n * match &c[2] {
            "m" => 60.0,
            "h" => 3600.0,
            _ => 1.0,
        };
        if secs >= SLEEP_LIMIT_SECS {
            return Some(format!("`sleep {}{}`", &c[1], &c[2]));
        }
    }
    poll.is_match(command).then(|| "a loop that polls with `sleep`".into())
}

fn parse_ready(args: &Value) -> Result<Option<crate::terminals::Ready>, String> {
    if let Some(p) = arg_opt_str(args, "until_output").filter(|p| !p.is_empty()) {
        return regex::Regex::new(p).map(|r| Some(crate::terminals::Ready::Output(r))).map_err(|e| format!("until_output is not a valid regex: {e}"));
    }
    Ok(arg_opt_str(args, "until").filter(|c| !c.trim().is_empty()).map(|c| crate::terminals::Ready::Command(c.to_string())))
}

impl BashTool {
    /// `run_in_background`: started, given a moment to say something (or
    /// fail), then left running. With a readiness condition, waited on here
    /// for up to `READY_INLINE`, then watched in the background.
    async fn background(&self, command: &str, cwd: &std::path::Path, ready: Option<crate::terminals::Ready>, keep: bool, ctx: &ToolCtx) -> ToolOutput {
        let path = ctx.env.shims_dir.as_ref().map(|s| format!("{}:{}", s.display(), std::env::var("PATH").unwrap_or_default()));
        let t = crate::terminals::global();
        let started = if keep {
            let health = match &ready {
                Some(crate::terminals::Ready::Command(c)) => Some(c.clone()),
                _ => None,
            };
            t.start_kept(&self.shell, command, cwd, &self.tmp_dir.join("bg"), path, &ctx.session_id, health)
        } else {
            t.start(&self.shell, command, cwd, &self.tmp_dir.join("bg"), path, &ctx.session_id).map(|v| (v, false))
        };
        let v = match started {
            Ok((v, true)) => {
                let mut o = ToolOutput::ok(format!("Already running as {} ({}): reused, not started again. bash_output({}) reads its output.", v.id, crate::terminals::state(&v), v.id));
                o.metadata = json!({"background": v.id, "reused": true});
                return o;
            }
            Ok((v, false)) => v,
            Err(e) => return ToolOutput::err(e),
        };
        let mut readiness = None;
        if let Some(r) = ready {
            let deadline = tokio::time::Instant::now() + READY_INLINE;
            loop {
                match t.check_ready(&v.id, &r, &self.shell, cwd).await {
                    crate::terminals::ReadyState::Ready(why) => {
                        readiness = Some(format!("Ready ({why})."));
                        break;
                    }
                    crate::terminals::ReadyState::Exited => {
                        readiness = Some("It has already ended.".into());
                        break;
                    }
                    crate::terminals::ReadyState::Waiting if tokio::time::Instant::now() >= deadline || ctx.cancel.is_cancelled() => {
                        t.watch_ready(v.id.clone(), r, self.shell.clone(), cwd.to_path_buf(), ctx.session_id.clone(), READY_LIMIT);
                        readiness = Some(format!("Not ready after {}s; you will be told when it is (or that it ended). Do other work or end your turn: do not wait for it with sleep.", READY_INLINE.as_secs()));
                        break;
                    }
                    crate::terminals::ReadyState::Waiting => tokio::time::sleep(Duration::from_millis(if matches!(r, crate::terminals::Ready::Command(_)) { 1000 } else { 200 })).await,
                }
            }
        } else {
            for _ in 0..15 {
                tokio::time::sleep(Duration::from_millis(100)).await;
                if t.list().iter().any(|x| x.id == v.id && !x.running) {
                    break;
                }
            }
        }
        let (out, _, now) = t.read_new(&v.id).unwrap_or_else(|| (String::new(), false, v.clone()));
        let first = if out.trim().is_empty() { "(no output yet)".to_string() } else { tail(&out, 40, 4096).0 };
        let mut o = ToolOutput::ok(format!(
            "{} in the background as {} (pid {}, {}).{} Output so far:\n{first}\n\nRead new output with bash_output (id {}), stop it with kill_shell; you are told when it ends. Full log: {}",
            if now.running { "Running" } else { "Started" },
            v.id,
            v.pid,
            crate::terminals::state(&now),
            readiness.map(|r| format!(" {r}")).unwrap_or_default(),
            v.id,
            v.log.display()
        ));
        o.metadata = json!({"background": v.id});
        o
    }
}

#[async_trait]
impl Tool for BashTool {
    fn name(&self) -> &str {
        "bash"
    }
    fn description(&self) -> String {
        include_str!("../desc/bash.txt").replace("${TMP}", &self.tmp_dir.display().to_string())
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "The command to execute"},
                "timeout": {"type": "integer", "description": "Optional timeout in milliseconds"},
                "workdir": {"type": "string", "description": "The directory to run the command in, relative to the working directory or absolute. Defaults to the working directory. Use this instead of 'cd' commands."},
                "run_in_background": {"type": "boolean", "description": "Run it in the background and return at once with an id; you are told when it ends. Read its output with bash_output, stop it with kill_shell"},
                "until_output": {"type": "string", "description": "With run_in_background: a regex; the call waits until a line of the command's output matches (a server's 'listening on'), then returns while the command keeps running"},
                "until": {"type": "string", "description": "With run_in_background: a shell check run every second until it exits 0 (`nc -z localhost 8080`, `curl -sf localhost:8080/health`, `test -f out.json`); the call waits for it, then returns while the command keeps running"},
                "keep_alive": {"type": "boolean", "description": "With run_in_background, for something that must stay up (iproxy, a proxy, a dev server): restarted when it exits or, with `until`, when that check keeps failing; you hear only if it cannot be brought back. Starting the same command again reuses the running one"}
            },
            "required": ["command"]
        })
    }
    async fn execute(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let command = match arg_str(&args, "command") {
            Ok(c) => c.to_string(),
            Err(e) => return ToolOutput::err(e),
        };
        let asked_timeout = arg_u64(&args, "timeout").filter(|t| *t > 0);
        let timeout_ms = asked_timeout.unwrap_or(self.default_timeout_ms);
        let cwd = match arg_opt_str(&args, "workdir").filter(|w| !w.trim().is_empty()) {
            Some(w) => crate::fs_tools::resolve(&ctx.cwd, w),
            None => ctx.cwd.clone(),
        };
        if !cwd.is_dir() {
            return ToolOutput::err(format!("workdir does not exist: {}", cwd.display()));
        }
        if args.get("run_in_background").and_then(Value::as_bool) == Some(true) {
            let ready = match parse_ready(&args) {
                Ok(r) => r,
                Err(e) => return ToolOutput::err(e),
            };
            let keep = args.get("keep_alive").and_then(Value::as_bool) == Some(true);
            return self.background(&command, &cwd, ready, keep, ctx).await;
        }
        if let Some(why) = waits_in_sleep(&command) {
            return ToolOutput::err(format!(
                "Refused: {why} would only make you wait. Start what you are waiting for with run_in_background, with until_output (a line it prints when ready) or until (a check command), and you get control back when it is ready; or end your turn: you are told when a background command ends. A pause under {SLEEP_LIMIT_SECS}s is fine."
            ));
        }
        let mut cmd = tokio::process::Command::new(&self.shell);
        // One stream, in order: stderr joins stdout for the whole script.
        cmd.arg("-c").arg(format!("exec 2>&1\n{command}"));
        cmd.current_dir(&cwd).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null());
        cmd.process_group(0).kill_on_drop(true);
        if let Some(shims) = &ctx.env.shims_dir {
            let path = std::env::var("PATH").unwrap_or_default();
            cmd.env("PATH", format!("{}:{path}", shims.display()));
        }
        cmd.env("BP", "1").env("TERM", "dumb").env("NO_COLOR", "1").env("FORCE_COLOR", "0").env("GIT_PAGER", "cat").env("PAGER", "cat");
        // amux's lifecycle hook belongs to this session alone: a bp run from
        // this shell (a test, `bp -p`) would report under the same session
        // and pane, overwriting its conversation id and its status.
        cmd.env_remove("BP_LIFECYCLE_COMMAND");
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => return ToolOutput::err(format!("failed to start {}: {e}", self.shell)),
        };
        let pid = child.id().unwrap_or(0);
        let started = std::time::Instant::now();
        let mut stdout = child.stdout.take().expect("piped");

        let mut mem: Vec<u8> = Vec::new();
        let mut total: usize = 0;
        let mut spill: Option<(std::fs::File, PathBuf)> = None;
        let mut buf = vec![0u8; 16 * 1024];
        let deadline = tokio::time::sleep(Duration::from_millis(timeout_ms.saturating_add(100)));
        tokio::pin!(deadline);
        let mut expired = false;
        let mut aborted = false;
        let mut eof = false;
        let mut exited: Option<std::process::ExitStatus> = None;
        while !eof {
            // Once the shell is gone, stop waiting on anything it left behind
            // holding the pipe: drain until it goes quiet.
            let quiet = async {
                if exited.is_some() {
                    tokio::time::sleep(Duration::from_millis(200)).await
                } else {
                    std::future::pending::<()>().await
                }
            };
            tokio::select! {
                st = child.wait(), if exited.is_none() => {
                    exited = Some(st.unwrap_or_else(|_| std::os::unix::process::ExitStatusExt::from_raw(1)));
                }
                _ = quiet => break,
                n = stdout.read(&mut buf) => match n {
                    Ok(0) | Err(_) => eof = true,
                    Ok(n) => {
                        total += n;
                        mem.extend_from_slice(&buf[..n]);
                        if spill.is_none() && mem.len() > 2 * MAX_BYTES {
                            spill = open_spill(&ctx.env.truncate_dir, &ctx.call_id);
                            if let Some((f, _)) = &mut spill {
                                let _ = f.write_all(&mem);
                            }
                        } else if let Some((f, _)) = &mut spill {
                            let _ = f.write_all(&buf[..n]);
                        }
                        if spill.is_some() && mem.len() > 2 * MAX_BYTES {
                            let drop = mem.len() - 2 * MAX_BYTES;
                            mem.drain(..drop);
                        }
                    }
                },
                _ = &mut deadline => { expired = true; break; }
                _ = ctx.cancel.cancelled() => { aborted = true; break; }
            }
        }
        // Over the default timeout: it goes on in the background, and its end
        // is reported, rather than being killed for running long.
        if expired && !aborted && asked_timeout.is_none() {
            let so_far = match &spill {
                Some((_, p)) => std::fs::read(p).unwrap_or_else(|_| mem.clone()),
                None => mem.clone(),
            };
            let t = crate::terminals::global();
            return match t.adopt(&command, child, stdout, &so_far, started, &self.tmp_dir.join("bg"), &ctx.session_id) {
                Ok(v) => {
                    let (out, _) = tail(&clean_output(&String::from_utf8_lossy(&mem)), 40, 4096);
                    let mut o = ToolOutput::ok(format!(
                        "Still running after {}s, so it goes on in the background as {} (pid {}). Output so far:\n{}\n\nYou are told when it ends: do other work or end your turn, and do not poll it with sleep. bash_output({}) reads new output, kill_shell stops it. Full log: {}",
                        timeout_ms / 1000,
                        v.id,
                        v.pid,
                        if out.trim().is_empty() { "(no output yet)" } else { &out },
                        v.id,
                        v.log.display()
                    ));
                    o.metadata = json!({"background": v.id, "timed_out": true});
                    o
                }
                Err(e) => ToolOutput::err(format!("Still running after {}s and could not be moved to the background: {e}", timeout_ms / 1000)),
            };
        }
        if expired || aborted {
            kill_group(pid, libc::SIGTERM);
            if tokio::time::timeout(Duration::from_secs(3), child.wait()).await.is_err() {
                kill_group(pid, libc::SIGKILL);
            }
        }
        let status = match exited {
            Some(s) => Some(s),
            None => tokio::time::timeout(Duration::from_secs(5), child.wait()).await.ok().and_then(|r| r.ok()),
        };
        // Children that outlive the shell keep the pipe open; reap the group
        // only when the shell was not already cleanly waited or the pipe is still open.
        if !expired && !aborted && (!eof || status.is_none()) {
            kill_group(pid, libc::SIGKILL);
        }

        let raw = clean_output(&String::from_utf8_lossy(&mem));
        let (mut out, mut cut) = tail(&raw, MAX_LINES, MAX_BYTES);
        if spill.is_some() {
            cut = true;
        }
        let file = match (&spill, cut) {
            (Some((_, p)), _) => Some(p.clone()),
            (None, true) => {
                let s = open_spill(&ctx.env.truncate_dir, &ctx.call_id);
                s.map(|(mut f, p)| {
                    let _ = f.write_all(raw.as_bytes());
                    p
                })
            }
            _ => None,
        };
        if out.is_empty() {
            out = "(no output)".into();
        }
        if let (true, Some(f)) = (cut, &file) {
            out = format!("...output truncated...\n\nFull output saved to: {}\n\n{out}", f.display());
        }
        let code = status.and_then(|s| s.code());
        let mut meta = Vec::new();
        if expired {
            meta.push(format!("shell tool terminated command after exceeding timeout {timeout_ms} ms. If this command is expected to take longer and is not waiting for interactive input, retry with a larger timeout value in milliseconds."));
        }
        if aborted {
            meta.push("User aborted the command".to_string());
        }
        if let Some(c) = code.filter(|&c| c != 0) {
            meta.push(format!("Command exited with code {c}"));
        }
        if !meta.is_empty() {
            out.push_str(&format!("\n\n<shell_metadata>\n{}\n</shell_metadata>", meta.join("\n")));
        }
        let mut o = ToolOutput::ok(out);
        o.is_error = expired || aborted || code.is_some_and(|c| c != 0);
        o.truncated = true;
        o.metadata = json!({"exit": code, "bytes": total, "truncated": cut, "timed_out": expired});
        o
    }
}

fn open_spill(dir: &std::path::Path, call_id: &str) -> Option<(std::fs::File, PathBuf)> {
    std::fs::create_dir_all(dir).ok()?;
    let safe: String = call_id.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-').collect();
    let p = dir.join(format!("tool_{}_{}", if safe.is_empty() { "bash" } else { &safe }, rand_suffix()));
    let f = std::fs::File::create(&p).ok()?;
    Some((f, p))
}

pub fn rand_suffix() -> String {
    let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("{:x}", n & 0xffff_ffff_ffff)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_sequences_and_redrawn_lines_are_cleaned() {
        let wrangler = "\x1b[33m▲ \x1b[43;33m[\x1b[43;30mWARNING\x1b[43;33m]\x1b[0m \x1b[1mProxy detected.\x1b[0m\n";
        assert_eq!(clean_output(wrangler), "▲ [WARNING] Proxy detected.\n");
        assert_eq!(clean_output("\x1b]0;title\x07done\x1b]2;t\x1b\\!"), "done!");
        assert_eq!(clean_output("Building 10%\rBuilding 55%\rBuilding 100%\nok\r\n"), "Building 100%\nok\n");
        assert_eq!(clean_output("plain"), "plain");
    }
    use bp_core::tool::RunEnv;
    use std::sync::Arc;
    use tokio_util::sync::CancellationToken;

    fn ctx(dir: &std::path::Path) -> ToolCtx {
        ToolCtx {
            cwd: dir.into(),
            session_id: "s".into(),
            call_id: "call1".into(),
            cancel: CancellationToken::new(),
            steered: Default::default(),
            env: Arc::new(RunEnv { truncate_dir: dir.join("trunc"), ..Default::default() }),
        }
    }

    #[tokio::test]
    async fn runs_merges_stderr_and_reports_no_output() {
        let d = tempfile::tempdir().unwrap();
        let t = BashTool::new(d.path().join("tmp"));
        let o = t.execute(json!({"command": "echo out; echo err 1>&2"}), &ctx(d.path())).await;
        assert_eq!(o.text, "out\nerr\n");
        let o = t.execute(json!({"command": "true"}), &ctx(d.path())).await;
        assert_eq!(o.text, "(no output)");
        assert_eq!(o.metadata["exit"], 0);
        let o = t.execute(json!({"command": "exit 3"}), &ctx(d.path())).await;
        assert_eq!(o.metadata["exit"], 3);
        assert!(o.is_error && o.text.contains("Command exited with code 3"), "{}", o.text);
    }

    #[tokio::test]
    async fn a_nested_bp_does_not_inherit_the_lifecycle_hook() {
        // Set for this process, as amux sets it for the session's bp.
        std::env::set_var("BP_LIFECYCLE_COMMAND", r#"["amux","hook-event","bp"]"#);
        let d = tempfile::tempdir().unwrap();
        let t = BashTool::new(d.path().join("tmp"));
        let o = t.execute(json!({"command": "echo ${BP_LIFECYCLE_COMMAND:-unset}"}), &ctx(d.path())).await;
        assert_eq!(o.text, "unset\n");
        let v = crate::terminals::global()
            .start("/bin/sh", "echo ${BP_LIFECYCLE_COMMAND:-unset}", d.path(), &d.path().join("bg"), None, "s")
            .expect("background start");
        tokio::time::sleep(Duration::from_millis(500)).await;
        let (out, _, _) = crate::terminals::global().read_new(&v.id).unwrap();
        assert_eq!(out, "unset\n");
    }

    fn ctx_for(dir: &std::path::Path, session: &str) -> ToolCtx {
        ToolCtx { session_id: session.into(), ..ctx(dir) }
    }

    #[test]
    fn sleeping_in_the_foreground_is_spotted() {
        for c in ["sleep 30", "make & sleep 8; tail log", "sleep 1m", "until curl -sf x; do sleep 1; done", "while ! nc -z h 1; do\n  sleep 0.5\ndone"] {
            assert!(waits_in_sleep(c).is_some(), "{c}");
        }
        for c in ["sleep 2; ls", "sleep 20 & echo started", "kill 1; sleep 1.5", "for f in *.png; do convert $f; sleep 1; done", "echo asleep 30", "cargo test"] {
            assert!(waits_in_sleep(c).is_none(), "{c}");
        }
    }

    #[tokio::test]
    async fn a_foreground_sleep_is_refused_and_a_background_one_is_not() {
        let d = tempfile::tempdir().unwrap();
        let t = BashTool::new(d.path().join("tmp"));
        let o = t.execute(json!({"command": "sleep 30; echo late"}), &ctx(d.path())).await;
        assert!(o.is_error && o.text.starts_with("Refused: `sleep 30`") && o.text.contains("run_in_background"), "{}", o.text);
        let o = t.execute(json!({"command": "sleep 0.2; echo ok"}), &ctx(d.path())).await;
        assert_eq!(o.text.trim(), "ok");
        let o = t.execute(json!({"command": "sleep 30", "run_in_background": true}), &ctx(d.path())).await;
        assert!(!o.is_error, "{}", o.text);
        crate::terminals::global().kill(o.metadata["background"].as_str().unwrap());
    }

    #[tokio::test]
    async fn a_command_over_the_default_timeout_goes_on_in_the_background_and_its_end_is_reported() {
        let d = tempfile::tempdir().unwrap();
        let mut t = BashTool::new(d.path().join("tmp"));
        t.default_timeout_ms = 300;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        crate::terminals::global().attach("adopt", crate::fleet::Delivery { handle: bp_core::Handle::detached(), idle: tx });
        let o = t.execute(json!({"command": "echo begin; sleep 1; echo finished"}), &ctx_for(d.path(), "adopt")).await;
        assert!(!o.is_error && o.text.contains("goes on in the background as bg") && o.text.contains("begin"), "{}", o.text);
        let p = tokio::time::timeout(Duration::from_secs(10), rx.recv()).await.unwrap().unwrap();
        assert!(p.text.contains("exited 0") && p.text.contains("finished"), "{}", p.text);
        crate::terminals::global().detach("adopt");
    }

    #[tokio::test]
    async fn a_background_command_is_waited_on_until_it_is_ready() {
        let d = tempfile::tempdir().unwrap();
        let t = BashTool::new(d.path().join("tmp"));
        let start = std::time::Instant::now();
        let o = t.execute(json!({"command": "sleep 0.5; echo listening on 8080; sleep 20", "run_in_background": true, "until_output": "listening on \\d+"}), &ctx(d.path())).await;
        assert!(o.text.contains("Ready (listening on 8080)") && start.elapsed() < Duration::from_secs(5), "{}", o.text);
        crate::terminals::global().kill(o.metadata["background"].as_str().unwrap());
        let o = t.execute(json!({"command": "sleep 0.5; touch ready.flag; sleep 20", "run_in_background": true, "until": "test -f ready.flag"}), &ctx(d.path())).await;
        assert!(o.text.contains("Ready (`test -f ready.flag` succeeded)"), "{}", o.text);
        crate::terminals::global().kill(o.metadata["background"].as_str().unwrap());
        let o = t.execute(json!({"command": "exit 2", "run_in_background": true, "until_output": "never"}), &ctx(d.path())).await;
        assert!(o.text.contains("It has already ended."), "{}", o.text);
        let o = t.execute(json!({"command": "true", "run_in_background": true, "until_output": "("}), &ctx(d.path())).await;
        assert!(o.is_error && o.text.contains("not a valid regex"), "{}", o.text);
    }

    #[tokio::test]
    async fn keep_alive_waits_for_health_and_a_second_start_reuses_it() {
        let d = tempfile::tempdir().unwrap();
        let t = BashTool::new(d.path().join("tmp"));
        let args = json!({"command": "sleep 0.5; touch up; sleep 60", "run_in_background": true, "keep_alive": true, "until": "test -f up"});
        let start = std::time::Instant::now();
        let o = t.execute(args.clone(), &ctx(d.path())).await;
        assert!(o.text.contains("kept alive") && o.text.contains("Ready (`test -f up` succeeded)") && start.elapsed() < Duration::from_secs(4), "{:?} {}", start.elapsed(), o.text);
        let again = t.execute(args, &ctx(d.path())).await;
        assert!(again.text.starts_with(&format!("Already running as {}", o.metadata["background"].as_str().unwrap())), "{}", again.text);
        crate::terminals::global().kill(o.metadata["background"].as_str().unwrap());
    }

    #[tokio::test]
    async fn timeout_kills_and_explains() {
        let d = tempfile::tempdir().unwrap();
        let t = BashTool::new(d.path().join("tmp"));
        let start = std::time::Instant::now();
        let o = t.execute(json!({"command": "echo start; tail -f /dev/null", "timeout": 300}), &ctx(d.path())).await;
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(o.text.starts_with("start\n"));
        assert!(o.text.contains("<shell_metadata>\nshell tool terminated command after exceeding timeout 300 ms."), "{}", o.text);
    }

    #[tokio::test]
    async fn long_output_keeps_the_tail_and_saves_the_rest() {
        let d = tempfile::tempdir().unwrap();
        let t = BashTool::new(d.path().join("tmp"));
        let o = t.execute(json!({"command": "seq 1 5000"}), &ctx(d.path())).await;
        assert!(o.text.starts_with("...output truncated...\n\nFull output saved to: "), "{}", &o.text[..100]);
        assert!(o.text.ends_with("5000\n") || o.text.ends_with("5000"), "{}", &o.text[o.text.len() - 20..]);
        let file = o.text.lines().nth(2).unwrap().trim_start_matches("Full output saved to: ");
        let saved = std::fs::read_to_string(file).unwrap();
        assert!(saved.starts_with("1\n2\n"));
    }

    #[tokio::test]
    async fn background_children_do_not_hold_the_call() {
        let d = tempfile::tempdir().unwrap();
        let t = BashTool::new(d.path().join("tmp"));
        let start = std::time::Instant::now();
        let o = t.execute(json!({"command": "sleep 20 & echo started"}), &ctx(d.path())).await;
        assert!(start.elapsed() < Duration::from_secs(3), "{:?}", start.elapsed());
        assert_eq!(o.text, "started\n");
    }

    #[tokio::test]
    async fn workdir_and_shims_path() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("sub")).unwrap();
        let t = BashTool::new(d.path().join("tmp"));
        let o = t.execute(json!({"command": "pwd", "workdir": "sub"}), &ctx(d.path())).await;
        assert!(o.text.trim().ends_with("/sub"), "{}", o.text);
    }

    #[test]
    fn tail_respects_both_limits() {
        assert_eq!(tail("a\nb\nc", 2, 100), ("b\nc".into(), true));
        assert_eq!(tail("aaaa\nbb", 10, 3), ("bb".into(), true));
        assert_eq!(tail("x", 10, 10), ("x".into(), false));
        let (s, cut) = tail("abcdefghij", 10, 4);
        assert_eq!((s.as_str(), cut), ("ghij", true));
    }
}

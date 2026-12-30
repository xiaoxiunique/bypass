//! Background terminals: commands `bash` starts with `run_in_background`
//! (dev servers, watchers, long builds). Each runs in its own process
//! group, its output in a log file; the model reads it with `bash_output`
//! and stops it with `kill_shell`, the user sees them with `/ps` and stops
//! them with `/kill`. One table per process (the session and its
//! subagents), and everything still running is stopped when bp exits.
//! A command that ends on its own is reported to the session that started
//! it (`attach`), as subagents are: into the running turn, or as a new turn.
//! So is one that becomes ready (`watch_ready`: a line in its output, or a
//! check command that succeeds), and a foreground command `bash` hands over
//! when it outlives its default timeout (`adopt`): waiting costs no turns.
//! A command can also be kept alive (`start_kept`: tunnels such as iproxy,
//! proxies, dev servers): restarted when it exits or fails its health check,
//! with the session told only when it cannot be brought back.

use async_trait::async_trait;
use bp_core::tool::arg_str;
use bp_core::{Tool, ToolCtx, ToolOutput};
use serde_json::{json, Value};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// What one read returns at most (the newest part).
const READ_MAX: usize = 30 * 1024;
/// A kept-alive command: how often its health check runs, how long after a
/// start a failing check is forgiven, how many failures in a row bring a
/// restart, and how many quick restarts in a row mean giving up.
const HEALTH_EVERY: Duration = Duration::from_secs(2);
const HEALTH_GRACE: Duration = Duration::from_secs(10);
const HEALTH_FAILS: u32 = 3;
const RESTARTS_BEFORE_GIVING_UP: u32 = 3;
/// A run this long counts as a recovery: the next failure starts afresh.
const STABLE_RUN: Duration = Duration::from_secs(30);

struct Term {
    id: String,
    command: String,
    /// The current process: a kept-alive command gets a new one at each restart.
    pid: Arc<AtomicU32>,
    cwd: PathBuf,
    owner: String,
    keep: bool,
    restarts: Arc<AtomicU32>,
    /// Why it was last restarted.
    note: Arc<Mutex<String>>,
    started: Instant,
    log: PathBuf,
    /// The exit code once it ended (`-1`: killed by a signal), and how
    /// long it had run.
    exit: Arc<Mutex<Option<(i32, u64)>>>,
    /// How far the model has read the log.
    read_at: u64,
    /// No report when it ends: stopped on purpose, or its end already read.
    quiet: Arc<AtomicBool>,
}

/// One background terminal, as listed.
#[derive(Debug, Clone)]
pub struct TermView {
    pub id: String,
    pub command: String,
    pub pid: u32,
    pub running: bool,
    pub exit: Option<i32>,
    pub secs: u64,
    pub log: PathBuf,
    /// The last non-empty line of its output.
    pub last_line: String,
    /// Kept alive, and how often and why it was restarted.
    pub keep: bool,
    pub restarts: u32,
    pub note: String,
}

#[derive(Default)]
pub struct Terminals {
    terms: Mutex<Vec<Term>>,
    next: Mutex<u32>,
    /// The session told when one of its commands ends, and how.
    delivery: Arc<Mutex<Option<(String, crate::fleet::Delivery)>>>,
}

/// The process's table.
pub fn global() -> &'static Terminals {
    static T: OnceLock<Terminals> = OnceLock::new();
    T.get_or_init(Terminals::default)
}

fn kill_group(pid: u32, sig: i32) {
    if let Ok(p) = i32::try_from(pid) {
        if p > 0 {
            unsafe {
                libc::kill(-p, sig);
            }
        }
    }
}

fn last_line(log: &Path) -> String {
    let Ok(mut f) = std::fs::File::open(log) else { return String::new() };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let _ = f.seek(SeekFrom::Start(len.saturating_sub(4096)));
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).lines().rev().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").chars().take(200).collect()
}

impl Term {
    fn view(&self) -> TermView {
        let exit = *self.exit.lock().unwrap();
        TermView {
            id: self.id.clone(),
            command: self.command.clone(),
            pid: self.pid.load(Ordering::SeqCst),
            running: exit.is_none(),
            exit: exit.map(|(c, _)| c),
            secs: exit.map(|(_, s)| s).unwrap_or_else(|| self.started.elapsed().as_secs()),
            log: self.log.clone(),
            last_line: last_line(&self.log),
            keep: self.keep,
            restarts: self.restarts.load(Ordering::SeqCst),
            note: self.note.lock().unwrap().clone(),
        }
    }
}

/// `shell -c command` in `cwd`, in a process group of its own, its output
/// appended to `log`.
fn spawn_into(shell: &str, command: &str, cwd: &Path, log: &Path, path_env: Option<&str>) -> Result<tokio::process::Child, String> {
    let out = std::fs::OpenOptions::new().create(true).append(true).open(log).map_err(|e| e.to_string())?;
    let err = out.try_clone().map_err(|e| e.to_string())?;
    let mut cmd = tokio::process::Command::new(shell);
    cmd.arg("-c").arg(command).current_dir(cwd);
    cmd.stdin(std::process::Stdio::null()).stdout(out).stderr(err);
    cmd.process_group(0);
    if let Some(p) = path_env {
        cmd.env("PATH", p);
    }
    cmd.env("BP", "1").env("TERM", "dumb").env("NO_COLOR", "1").env("FORCE_COLOR", "0").env("GIT_PAGER", "cat").env("PAGER", "cat");
    // amux's lifecycle hook belongs to this session alone: a bp run from
    // this shell (a test, `bp -p`) would report under the same session
    // and pane, overwriting its conversation id and its status.
    cmd.env_remove("BP_LIFECYCLE_COMMAND");
    cmd.spawn().map_err(|e| format!("failed to start {shell}: {e}"))
}

impl Terminals {
    /// Report the commands session `session_id` starts to it when they end
    /// (the TUI and `--rpc`; `-p` exits instead). Replaces an earlier one.
    pub fn attach(&self, session_id: &str, delivery: crate::fleet::Delivery) {
        *self.delivery.lock().unwrap() = Some((session_id.to_string(), delivery));
    }

    /// Stop reporting to `session_id`, which is closing: its runner's
    /// channel can then close.
    pub fn detach(&self, session_id: &str) {
        let mut d = self.delivery.lock().unwrap();
        if d.as_ref().is_some_and(|(s, _)| s == session_id) {
            *d = None;
        }
    }

    /// Start `command` with `shell -c` in `cwd`, output to a log in `dir`,
    /// on behalf of session `owner`.
    pub fn start(&self, shell: &str, command: &str, cwd: &Path, dir: &Path, path_env: Option<String>, owner: &str) -> Result<TermView, String> {
        let id = self.next_id();
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let log = dir.join(format!("{}-{id}.log", std::process::id()));
        std::fs::File::create(&log).map_err(|e| e.to_string())?;
        let child = spawn_into(shell, command, cwd, &log, path_env.as_deref())?;
        Ok(self.track(id, command, cwd, child, log, Instant::now(), owner, None))
    }

    /// Start `command` and keep it alive for session `owner`: restarted when
    /// it exits or, with a `health` check, when the check fails several times
    /// in a row; the session hears only when it cannot be brought back. The
    /// same command already kept alive in `cwd` is reused (true).
    #[allow(clippy::too_many_arguments)]
    pub fn start_kept(&'static self, shell: &str, command: &str, cwd: &Path, dir: &Path, path_env: Option<String>, owner: &str, health: Option<String>) -> Result<(TermView, bool), String> {
        if let Some(t) = self.terms.lock().unwrap().iter().find(|t| t.keep && t.command == command && t.cwd == cwd && t.owner == owner && t.exit.lock().unwrap().is_none()) {
            return Ok((t.view(), true));
        }
        let id = self.next_id();
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let log = dir.join(format!("{}-{id}.log", std::process::id()));
        std::fs::File::create(&log).map_err(|e| e.to_string())?;
        let child = spawn_into(shell, command, cwd, &log, path_env.as_deref())?;
        let t = Term {
            id: id.clone(),
            command: command.to_string(),
            pid: Arc::new(AtomicU32::new(child.id().unwrap_or(0))),
            cwd: cwd.to_path_buf(),
            owner: owner.to_string(),
            keep: true,
            restarts: Arc::new(AtomicU32::new(0)),
            note: Arc::default(),
            started: Instant::now(),
            log: log.clone(),
            exit: Arc::new(Mutex::new(None)),
            read_at: 0,
            quiet: Arc::new(AtomicBool::new(false)),
        };
        let (pid, restarts, note, exit, quiet) = (t.pid.clone(), t.restarts.clone(), t.note.clone(), t.exit.clone(), t.quiet.clone());
        let v = t.view();
        self.terms.lock().unwrap().push(t);
        let (shell, command, cwd, owner) = (shell.to_string(), command.to_string(), cwd.to_path_buf(), owner.to_string());
        tokio::spawn(async move {
            let mut child = child;
            let mut quick = 0u32;
            let mut backoff = Duration::from_secs(1);
            loop {
                let spawned = Instant::now();
                let (mut healthy, mut bad) = (false, 0u32);
                let reason = loop {
                    tokio::select! {
                        st = child.wait() => break format!("exited {}", st.ok().and_then(|s| s.code()).unwrap_or(-1)),
                        _ = tokio::time::sleep(HEALTH_EVERY), if health.is_some() => {
                            let ok = tokio::process::Command::new(&shell).arg("-c").arg(health.as_deref().unwrap_or("true")).current_dir(&cwd).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).kill_on_drop(true).status();
                            if matches!(tokio::time::timeout(Duration::from_secs(10), ok).await, Ok(Ok(s)) if s.success()) {
                                (healthy, bad) = (true, 0);
                            } else if healthy || spawned.elapsed() >= HEALTH_GRACE {
                                bad += 1;
                                if bad >= HEALTH_FAILS {
                                    kill_group(pid.load(Ordering::SeqCst), libc::SIGTERM);
                                    if tokio::time::timeout(Duration::from_secs(3), child.wait()).await.is_err() {
                                        kill_group(pid.load(Ordering::SeqCst), libc::SIGKILL);
                                        let _ = child.wait().await;
                                    }
                                    break format!("health check `{}` failed {HEALTH_FAILS} times", health.as_deref().unwrap_or(""));
                                }
                            }
                        }
                    }
                };
                let secs = spawned.elapsed().as_secs();
                if quiet.load(Ordering::SeqCst) {
                    *exit.lock().unwrap() = Some((-1, secs));
                    return;
                }
                if spawned.elapsed() >= STABLE_RUN {
                    (quick, backoff) = (0, Duration::from_secs(1));
                }
                quick += 1;
                let tail = String::from_utf8_lossy(&read_log_tail(&log, 4096)).to_lowercase();
                let in_use = tail.contains("address already in use") || tail.contains("eaddrinuse");
                if in_use || quick > RESTARTS_BEFORE_GIVING_UP {
                    *exit.lock().unwrap() = Some((-1, secs));
                    let why = if in_use { format!("{reason}: its port is taken{}", port_holders(&command).await) } else { format!("{reason}, {} restarts in a row did not hold", quick - 1) };
                    deliver(&self.delivery, &owner, given_up_report(&id, &command, &log, &why));
                    return;
                }
                restarts.fetch_add(1, Ordering::SeqCst);
                *note.lock().unwrap() = reason.clone();
                let _ = std::fs::OpenOptions::new().append(true).open(&log).and_then(|mut f| std::io::Write::write_all(&mut f, format!("\n--- bp: {reason}; restarting in {}s ---\n", backoff.as_secs()).as_bytes()));
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(30));
                if quiet.load(Ordering::SeqCst) {
                    *exit.lock().unwrap() = Some((-1, secs));
                    return;
                }
                match spawn_into(&shell, &command, &cwd, &log, path_env.as_deref()) {
                    Ok(c) => {
                        pid.store(c.id().unwrap_or(0), Ordering::SeqCst);
                        child = c;
                    }
                    Err(e) => {
                        *exit.lock().unwrap() = Some((-1, secs));
                        deliver(&self.delivery, &owner, given_up_report(&id, &command, &log, &e));
                        return;
                    }
                }
            }
        });
        Ok((v, false))
    }

    /// Take over a foreground command still running: `first` is what it has
    /// written so far, the rest of `stdout` goes on into the log.
    #[allow(clippy::too_many_arguments)]
    pub fn adopt(&self, command: &str, child: tokio::process::Child, mut stdout: tokio::process::ChildStdout, first: &[u8], started: Instant, dir: &Path, owner: &str) -> Result<TermView, String> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let id = self.next_id();
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let log = dir.join(format!("{}-{id}.log", std::process::id()));
        std::fs::write(&log, first).map_err(|e| e.to_string())?;
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let copy_to = log.clone();
        tokio::spawn(async move {
            if let Ok(mut f) = tokio::fs::OpenOptions::new().append(true).open(&copy_to).await {
                let mut buf = vec![0u8; 16 * 1024];
                while let Ok(n) = stdout.read(&mut buf).await {
                    if n == 0 || f.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            }
            let _ = done_tx.send(());
        });
        Ok(self.track(id, command, Path::new(""), child, log, started, owner, Some(done_rx)))
    }

    fn next_id(&self) -> String {
        let mut n = self.next.lock().unwrap();
        *n += 1;
        format!("bg{}", *n)
    }

    /// Register `child` and report its end to `owner`; `drained` resolves
    /// once its output is all in the log.
    #[allow(clippy::too_many_arguments)]
    fn track(&self, id: String, command: &str, cwd: &Path, mut child: tokio::process::Child, log: PathBuf, started: Instant, owner: &str, drained: Option<tokio::sync::oneshot::Receiver<()>>) -> TermView {
        let pid = child.id().unwrap_or(0);
        let exit = Arc::new(Mutex::new(None));
        let reaped = exit.clone();
        let quiet = Arc::new(AtomicBool::new(false));
        let (report_quiet, delivery, report_owner) = (quiet.clone(), self.delivery.clone(), owner.to_string());
        let (report_id, report_cmd, report_log) = (id.clone(), command.to_string(), log.clone());
        tokio::spawn(async move {
            let code = child.wait().await.ok().map(|s| s.code().unwrap_or(-1)).unwrap_or(-1);
            let secs = started.elapsed().as_secs();
            *reaped.lock().unwrap() = Some((code, secs));
            if let Some(d) = drained {
                let _ = tokio::time::timeout(Duration::from_secs(2), d).await;
            }
            // One that ends at once is in `bash`'s own answer, read then.
            tokio::time::sleep_until(tokio::time::Instant::from_std(started + Duration::from_secs(2))).await;
            if report_quiet.load(Ordering::SeqCst) {
                return;
            }
            let v = TermView { id: report_id, command: report_cmd, pid, running: false, exit: Some(code), secs, log: report_log, last_line: String::new(), keep: false, restarts: 0, note: String::new() };
            deliver(&delivery, &report_owner, ended_report(&v));
        });
        let t = Term { id, command: command.to_string(), pid: Arc::new(AtomicU32::new(pid)), cwd: cwd.to_path_buf(), owner: owner.to_string(), keep: false, restarts: Arc::default(), note: Arc::default(), started, log, exit, read_at: 0, quiet };
        let v = t.view();
        self.terms.lock().unwrap().push(t);
        v
    }

    /// Whether terminal `id` is ready: its output has a line matching the
    /// pattern, or the check command succeeds (run with `shell` in `cwd`).
    pub async fn check_ready(&self, id: &str, ready: &Ready, shell: &str, cwd: &Path) -> ReadyState {
        // Once it has ended, its end is the news (reported on its own).
        let Some(v) = self.list().into_iter().find(|v| v.id == id && v.running) else { return ReadyState::Exited };
        let state = match ready {
            Ready::Output(re) => {
                let text = crate::bash::clean_output(&String::from_utf8_lossy(&read_log_tail(&v.log, 256 * 1024)));
                text.lines().find(|l| re.is_match(l)).map(|l| ReadyState::Ready(l.trim().chars().take(200).collect()))
            }
            Ready::Command(c) => {
                let run = tokio::process::Command::new(shell).arg("-c").arg(c).current_dir(cwd).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).kill_on_drop(true).status();
                matches!(tokio::time::timeout(Duration::from_secs(10), run).await, Ok(Ok(s)) if s.success()).then(|| ReadyState::Ready(format!("`{c}` succeeded")))
            }
        };
        match state {
            Some(_) if !self.list().iter().any(|x| x.id == id && x.running) => ReadyState::Exited,
            Some(s) => s,
            None => ReadyState::Waiting,
        }
    }

    /// Keep checking terminal `id` in the background and tell `owner` when
    /// it is ready, or that it is not after `limit`. Its end is reported as
    /// any other, so nothing more is said if it exits first.
    pub fn watch_ready(&'static self, id: String, ready: Ready, shell: String, cwd: PathBuf, owner: String, limit: Duration) {
        tokio::spawn(async move {
            let until = Instant::now() + limit;
            loop {
                tokio::time::sleep(Duration::from_millis(if matches!(ready, Ready::Command(_)) { 1000 } else { 300 })).await;
                let text = match self.check_ready(&id, &ready, &shell, &cwd).await {
                    ReadyState::Waiting if Instant::now() < until => continue,
                    ReadyState::Exited => return,
                    ReadyState::Ready(why) => format!("<terminal-notification>\n{id} is ready ({why}), still running.\n</terminal-notification>\nA background command you were waiting on is ready: carry on. bash_output({id}) has its output."),
                    ReadyState::Waiting => format!("<terminal-notification>\n{id} is not ready after {}s and still running.\n</terminal-notification>\nCheck bash_output({id}) for what it is doing.", limit.as_secs()),
                };
                deliver(&self.delivery, &owner, text);
                return;
            }
        });
    }

    pub fn list(&self) -> Vec<TermView> {
        self.terms.lock().unwrap().iter().map(Term::view).collect()
    }

    pub fn running(&self) -> usize {
        self.terms.lock().unwrap().iter().filter(|t| t.exit.lock().unwrap().is_none()).count()
    }

    /// Output since the last read (its newest `READ_MAX` bytes), and the
    /// terminal's state.
    pub fn read_new(&self, id: &str) -> Option<(String, bool, TermView)> {
        let mut terms = self.terms.lock().unwrap();
        let t = terms.iter_mut().find(|t| t.id == id)?;
        let mut f = std::fs::File::open(&t.log).ok()?;
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        let from = t.read_at.max(len.saturating_sub(READ_MAX as u64));
        let skipped = from > t.read_at;
        let _ = f.seek(SeekFrom::Start(from));
        let mut buf = Vec::new();
        let _ = f.read_to_end(&mut buf);
        t.read_at = len;
        // Its end, read here, needs no report as well.
        if t.exit.lock().unwrap().is_some() {
            t.quiet.store(true, Ordering::SeqCst);
        }
        Some((crate::bash::clean_output(&String::from_utf8_lossy(&buf)), skipped, t.view()))
    }

    /// SIGTERM to its process group, SIGKILL two seconds later if it is
    /// still there. False when no such terminal is running.
    pub fn kill(&self, id: &str) -> bool {
        let terms = self.terms.lock().unwrap();
        let Some(t) = terms.iter().find(|t| t.id == id && t.exit.lock().unwrap().is_none()) else { return false };
        t.quiet.store(true, Ordering::SeqCst);
        stop(t.pid.load(Ordering::SeqCst), t.exit.clone());
        true
    }

    /// Stops every running terminal; how many.
    pub fn kill_all(&self) -> usize {
        let terms = self.terms.lock().unwrap();
        let mut n = 0;
        for t in terms.iter().filter(|t| t.exit.lock().unwrap().is_none()) {
            t.quiet.store(true, Ordering::SeqCst);
            stop(t.pid.load(Ordering::SeqCst), t.exit.clone());
            n += 1;
        }
        n
    }

    /// A temporary checkout must not disappear under a background command.
    /// Stop only this child's commands, leaving sibling and parent jobs alone.
    pub async fn shutdown_owner(&self, owner: &str) {
        let active: Vec<_> = self.terms.lock().unwrap().iter()
            .filter(|t| t.owner == owner && t.exit.lock().unwrap().is_none())
            .map(|t| {
                t.quiet.store(true, Ordering::SeqCst);
                (t.pid.clone(), t.exit.clone())
            }).collect();
        if active.is_empty() { return; }
        for (pid, _) in &active { kill_group(pid.load(Ordering::SeqCst), libc::SIGTERM); }
        tokio::time::sleep(Duration::from_millis(300)).await;
        for (pid, exit) in active {
            if exit.lock().unwrap().is_none() { kill_group(pid.load(Ordering::SeqCst), libc::SIGKILL); }
        }
    }

    /// At exit: everything still running gets SIGTERM then, briefly after,
    /// SIGKILL (no runtime left to wait on).
    pub fn shutdown(&self) {
        for t in self.terms.lock().unwrap().iter() {
            t.quiet.store(true, Ordering::SeqCst);
        }
        let pids: Vec<u32> = self.terms.lock().unwrap().iter().filter(|t| t.exit.lock().unwrap().is_none()).map(|t| t.pid.load(Ordering::SeqCst)).collect();
        for p in &pids {
            kill_group(*p, libc::SIGTERM);
        }
        if !pids.is_empty() {
            std::thread::sleep(Duration::from_millis(300));
            for p in &pids {
                kill_group(*p, libc::SIGKILL);
            }
        }
    }
}

/// What makes a background command ready.
pub enum Ready {
    /// A line of its output matches.
    Output(regex::Regex),
    /// This shell command exits 0.
    Command(String),
}

pub enum ReadyState {
    Ready(String),
    Waiting,
    Exited,
}

/// Into `owner`'s running turn, or as a new turn when it is idle.
fn deliver(delivery: &Mutex<Option<(String, crate::fleet::Delivery)>>, owner: &str, text: String) {
    let d = delivery.lock().unwrap().as_ref().filter(|(s, _)| s == owner).map(|(_, d)| d.clone());
    if let Some(d) = d {
        if let Err(p) = d.handle.try_steer(bp_core::PendingInput::new(text)) {
            let _ = d.idle.send(p);
        }
    }
}

fn stop(pid: u32, exit: Arc<Mutex<Option<(i32, u64)>>>) {
    kill_group(pid, libc::SIGTERM);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(2)).await;
        if exit.lock().unwrap().is_none() {
            kill_group(pid, libc::SIGKILL);
        }
    });
}

/// What the session is told when a command it started ends on its own:
/// its state and the end of its unread output (the rest via `bash_output`).
fn ended_report(v: &TermView) -> String {
    let raw = read_log_tail(&v.log, 16 * 1024);
    let text = crate::bash::clean_output(&String::from_utf8_lossy(&raw));
    let (out, cut) = crate::bash::tail(text.trim_end(), 20, 2048);
    let out = if out.trim().is_empty() { "(no output)".to_string() } else if cut { format!("…\n{out}") } else { out };
    format!("<terminal-notification>\n{} ({}): {}\n{out}\n</terminal-notification>\nA background command you started has ended. Act on the result; bash_output({}) has the rest of its output, the full log is {}.", v.id, state(v), v.command, v.id, v.log.display())
}

fn read_log_tail(path: &Path, max: u64) -> Vec<u8> {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else { return Vec::new() };
    let Ok(len) = f.metadata().map(|m| m.len()) else { return Vec::new() };
    let from = len.saturating_sub(max);
    if f.seek(SeekFrom::Start(from)).is_err() {
        return Vec::new();
    }
    let mut buf = Vec::new();
    let _ = f.take(max).read_to_end(&mut buf);
    buf
}

/// "running 3m 2s" / "exited 0 after 12s", and for a kept-alive one
/// ", kept alive, restarted 2x (exited 1)".
pub fn state(v: &TermView) -> String {
    let t = if v.secs >= 60 { format!("{}m {}s", v.secs / 60, v.secs % 60) } else { format!("{}s", v.secs) };
    let s = match v.exit {
        None => format!("running {t}"),
        Some(-1) => format!("killed after {t}"),
        Some(c) => format!("exited {c} after {t}"),
    };
    match (v.keep, v.restarts) {
        (false, _) => s,
        (true, 0) => format!("{s}, kept alive"),
        (true, n) => format!("{s}, kept alive, restarted {n}x ({})", v.note),
    }
}

/// The processes listening on the ports a command names (`iproxy 2222:22`,
/// `-p 8899`), for when it cannot bind: someone else may hold them.
async fn port_holders(command: &str) -> String {
    static PORT: OnceLock<regex::Regex> = OnceLock::new();
    let re = PORT.get_or_init(|| regex::Regex::new(r"\b(\d{4,5})\b").unwrap());
    let mut out = String::new();
    for c in re.captures_iter(command).take(4) {
        let port = &c[1];
        let Ok(o) = tokio::process::Command::new("lsof").args(["-nP", &format!("-iTCP:{port}"), "-sTCP:LISTEN"]).output().await else { continue };
        let text = String::from_utf8_lossy(&o.stdout);
        if let Some(l) = text.lines().nth(1) {
            let f: Vec<&str> = l.split_whitespace().collect();
            out.push_str(&format!("; port {port} is held by {} (pid {})", f.first().unwrap_or(&"?"), f.get(1).unwrap_or(&"?")));
        }
    }
    out
}

fn given_up_report(id: &str, command: &str, log: &Path, why: &str) -> String {
    let text = crate::bash::clean_output(&String::from_utf8_lossy(&read_log_tail(log, 8 * 1024)));
    let (out, _) = crate::bash::tail(text.trim_end(), 15, 2048);
    format!("<terminal-notification>\n{id} could not be kept alive ({why}): {command}\n{out}\n</terminal-notification>\nA background command you asked to keep alive is down and was not restarted again. Fix the cause, then start it again; the full log is {}.", log.display())
}

pub struct BashOutputTool;

#[async_trait]
impl Tool for BashOutputTool {
    fn name(&self) -> &str {
        "bash_output"
    }
    fn description(&self) -> String {
        "Read the new output of a background command started with bash `run_in_background` (only what arrived since the last read), and whether it is still running. Use it to check on a dev server, watcher or long build.".into()
    }
    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"id": {"type": "string", "description": "The background command's id (bg1, bg2, ...)"}}, "required": ["id"]})
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    async fn execute(&self, args: Value, _ctx: &ToolCtx) -> ToolOutput {
        let id = match arg_str(&args, "id") {
            Ok(i) => i,
            Err(e) => return ToolOutput::err(e),
        };
        let Some((out, skipped, v)) = global().read_new(id) else {
            let known: Vec<String> = global().list().into_iter().map(|v| v.id).collect();
            return ToolOutput::err(format!("No background command {id}. Known: {}", if known.is_empty() { "none".into() } else { known.join(", ") }));
        };
        let head = format!("{id} ({}): {}", state(&v), v.command);
        let body = if out.trim().is_empty() { "(no new output)".to_string() } else if skipped { format!("(older output skipped; all of it is in {})\n{out}", v.log.display()) } else { out };
        ToolOutput::ok(format!("{head}\n\n{body}"))
    }
}

pub struct KillShellTool;

#[async_trait]
impl Tool for KillShellTool {
    fn name(&self) -> &str {
        "kill_shell"
    }
    fn description(&self) -> String {
        "Stop a background command started with bash `run_in_background` (its whole process group: SIGTERM, then SIGKILL).".into()
    }
    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"id": {"type": "string", "description": "The background command's id (bg1, bg2, ...)"}}, "required": ["id"]})
    }
    async fn execute(&self, args: Value, _ctx: &ToolCtx) -> ToolOutput {
        let id = match arg_str(&args, "id") {
            Ok(i) => i,
            Err(e) => return ToolOutput::err(e),
        };
        if global().kill(id) {
            ToolOutput::ok(format!("Stopped {id}."))
        } else {
            ToolOutput::err(format!("{id} is not a running background command."))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn start_read_and_kill() {
        let d = tempfile::tempdir().unwrap();
        let t = Terminals::default();
        let v = t.start("/bin/sh", "echo up; sleep 30", d.path(), d.path(), None, "s").unwrap();
        assert_eq!(v.id, "bg1");
        tokio::time::sleep(Duration::from_millis(300)).await;
        let (out, _, v) = t.read_new("bg1").unwrap();
        assert_eq!((out.trim(), v.running), ("up", true));
        assert_eq!(t.read_new("bg1").unwrap().0, "", "only new output");
        assert_eq!(t.running(), 1);
        assert!(t.kill("bg1"));
        for _ in 0..50 {
            if t.running() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(t.running(), 0);
        assert!(state(&t.list()[0]).starts_with("killed"), "{}", state(&t.list()[0]));
        let quick = t.start("/bin/sh", "exit 3", d.path(), d.path(), None, "s").unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(t.list().iter().find(|v| v.id == quick.id).unwrap().exit, Some(3));
        assert_eq!(t.kill_all(), 0);
    }

    fn kept_table() -> (&'static Terminals, tokio::sync::mpsc::UnboundedReceiver<bp_core::PendingInput>) {
        let t: &'static Terminals = Box::leak(Box::default());
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        t.attach("s", crate::fleet::Delivery { handle: bp_core::Handle::detached(), idle: tx });
        (t, rx)
    }

    #[tokio::test]
    async fn a_kept_alive_command_is_restarted_then_given_up_on_and_reported() {
        let d = tempfile::tempdir().unwrap();
        let (t, mut rx) = kept_table();
        let (v, reused) = t.start_kept("/bin/sh", "echo run; sleep 0.2; exit 1", d.path(), d.path(), None, "s", None).unwrap();
        assert!(!reused);
        let p = tokio::time::timeout(Duration::from_secs(20), rx.recv()).await.unwrap().unwrap();
        assert!(p.text.contains(&format!("{} could not be kept alive (exited 1, 3 restarts in a row did not hold)", v.id)), "{}", p.text);
        let now = t.list().into_iter().find(|x| x.id == v.id).unwrap();
        assert_eq!((now.running, now.restarts), (false, 3));
        assert!(std::fs::read_to_string(&now.log).unwrap().matches("run").count() >= 4);
    }

    #[tokio::test]
    async fn a_failing_health_check_restarts_it_quietly() {
        let d = tempfile::tempdir().unwrap();
        let (t, mut rx) = kept_table();
        let (v, _) = t.start_kept("/bin/sh", "touch ok; sleep 60", d.path(), d.path(), None, "s", Some("test -f ok".into())).unwrap();
        tokio::time::sleep(Duration::from_secs(3)).await;
        std::fs::remove_file(d.path().join("ok")).unwrap();
        for _ in 0..40 {
            if t.list()[0].restarts == 1 && d.path().join("ok").exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        let now = t.list().into_iter().find(|x| x.id == v.id).unwrap();
        assert!(now.running && now.restarts == 1 && now.note.contains("health check `test -f ok` failed"), "{now:?}");
        assert!(state(&now).ends_with("kept alive, restarted 1x (health check `test -f ok` failed 3 times)"), "{}", state(&now));
        assert!(rx.try_recv().is_err(), "a restart that works is not reported");
        let (again, reused) = t.start_kept("/bin/sh", "touch ok; sleep 60", d.path(), d.path(), None, "s", Some("test -f ok".into())).unwrap();
        assert!(reused && again.id == v.id);
        assert!(t.kill(&v.id));
        tokio::time::sleep(Duration::from_secs(3)).await;
        let now = t.list().into_iter().find(|x| x.id == v.id).unwrap();
        assert!(!now.running && now.restarts == 1, "kill stops it for good: {now:?}");
    }

    #[tokio::test]
    async fn a_port_held_by_someone_else_is_reported_at_once_with_its_holder() {
        let d = tempfile::tempdir().unwrap();
        let (t, mut rx) = kept_table();
        let port = { let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap(); l.local_addr().unwrap().port() };
        let holder = t.start("/bin/sh", &format!("python3 -c \"import socket,time;s=socket.socket();s.setsockopt(socket.SOL_SOCKET,socket.SO_REUSEADDR,1);s.bind(('127.0.0.1',{port}));s.listen();time.sleep(30)\""), d.path(), d.path(), None, "other").unwrap();
        tokio::time::sleep(Duration::from_millis(700)).await;
        let (v, _) = t.start_kept("/bin/sh", &format!("python3 -c \"import socket;socket.socket().bind(('127.0.0.1',{port}))\""), d.path(), d.path(), None, "s", None).unwrap();
        let p = tokio::time::timeout(Duration::from_secs(10), rx.recv()).await.unwrap().unwrap();
        assert!(p.text.contains(&format!("{} could not be kept alive", v.id)) && p.text.contains(&format!("port {port} is held by")), "{}", p.text);
        assert_eq!(t.list().into_iter().find(|x| x.id == v.id).unwrap().restarts, 0, "no retries against a taken port");
        t.kill(&holder.id);
    }

    #[tokio::test]
    async fn readiness_found_later_is_reported_while_it_runs() {
        let d = tempfile::tempdir().unwrap();
        let t: &'static Terminals = Box::leak(Box::default());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        t.attach("s", crate::fleet::Delivery { handle: bp_core::Handle::detached(), idle: tx });
        let v = t.start("/bin/sh", "sleep 0.5; echo server up; sleep 20", d.path(), d.path(), None, "s").unwrap();
        t.watch_ready(v.id.clone(), Ready::Output(regex::Regex::new("up$").unwrap()), "/bin/sh".into(), d.path().into(), "s".into(), Duration::from_secs(10));
        let p = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap();
        assert!(p.text.contains(&format!("{} is ready (server up), still running.", v.id)), "{}", p.text);
        assert!(t.list()[0].running);
        t.kill_all();
    }

    #[tokio::test]
    async fn a_command_that_ends_on_its_own_is_reported_to_its_session_only() {
        let d = tempfile::tempdir().unwrap();
        let t = Terminals::default();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        t.attach("s", crate::fleet::Delivery { handle: bp_core::Handle::detached(), idle: tx });
        let ends = t.start("/bin/sh", "sleep 0.2; echo built; exit 4", d.path(), d.path(), None, "s").unwrap();
        t.start("/bin/sh", "sleep 0.2; exit 0", d.path(), d.path(), None, "another session").unwrap();
        let killed = t.start("/bin/sh", "sleep 30", d.path(), d.path(), None, "s").unwrap();
        let read = t.start("/bin/sh", "exit 0", d.path(), d.path(), None, "s").unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        t.read_new(&read.id).unwrap();
        assert!(t.kill(&killed.id));
        let p = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap();
        let text = p.text;
        assert!(text.contains(&format!("{} (exited 4 after", ends.id)) && text.contains("built"), "{text}");
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert!(rx.try_recv().is_err(), "another session's, a killed one and one whose end was read are not reported");
        t.detach("s");
        assert!(t.delivery.lock().unwrap().is_none());
    }
}

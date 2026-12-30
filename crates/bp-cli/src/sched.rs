//! The scheduler daemon and `bp cron`. The daemon is bp itself
//! (`bp scheduler run`), installed as a launchd agent; every run is a child
//! process, so nothing accumulates in the daemon.

use anyhow::{bail, Context, Result};
use bp_core::jobs::{self, Job, Run};
use chrono::{Local, Utc};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(target_os = "macos")]
const LABEL: &str = "dev.bp.scheduler";
const MAX_CONCURRENT: usize = 2;

#[cfg(target_os = "macos")]
fn plist_path() -> PathBuf {
    dirs::home_dir().unwrap_or_default().join("Library/LaunchAgents").join(format!("{LABEL}.plist"))
}

/// The prompt as delivered: a model's own wake-up says so.
fn message_for(job: &Job) -> String {
    if job.created_by.starts_with("model:") {
        format!("[Scheduled wake-up, set by you at {}: {}]\n\n{}", job.created_at.with_timezone(&Local).format("%Y-%m-%d %H:%M"), job.describe(), job.prompt)
    } else {
        job.prompt.clone()
    }
}

/// A live scheduler request travels on the runner's command queue, not as
/// ordinary model text. The socket reply acknowledges completion, not enqueue.
pub struct LiveJob {
    job: Job,
    reply: Option<tokio::sync::oneshot::Sender<Value>>,
    started_at: chrono::DateTime<Utc>,
    queued: std::time::Instant,
}

impl LiveJob {
    pub fn new(job: Job, reply: Option<tokio::sync::oneshot::Sender<Value>>) -> Self {
        Self { job, reply, started_at: Utc::now(), queued: std::time::Instant::now() }
    }

    pub async fn execute(self, agent: &mut bp_core::Agent, bg: &mut crate::execution::Background, goal: &crate::goal::SharedGoal) {
        let report = match self.execute_inner(agent, bg, goal).await {
            Ok(report) => report,
            Err(reason) => json!({"status":"error","exit_code":1,"reason":reason,"session_id":agent.session_id}),
        };
        let summary = agent.messages.last().filter(|m| m.role == bp_types::Role::Assistant).map(|m| m.text()).unwrap_or_default();
        let run = from_report(&self.job.id, self.started_at, report, &summary);
        agent.handle().emit(bp_types::AgentEvent::Notice { message: format!("Scheduled job {}: {} — {}", self.job.id, run.status, run.summary.chars().take(100).collect::<String>()) });
        if let Some(reply) = self.reply {
            if reply.send(json!(run)).is_ok() { return; }
        }
        if let Err(e) = jobs::append_run(&run) { tracing::warn!("recording live job: {e}"); }
    }

    async fn execute_inner(&self, agent: &mut bp_core::Agent, bg: &mut crate::execution::Background, goal: &crate::goal::SharedGoal) -> Result<Value, String> {
        if self.job.worktree || self.job.target != format!("session:{}", agent.session_id) {
            return Err("not a live job for this session".into());
        }
        if self.job.model.as_ref().is_some_and(|m| m != &agent.model.label()) {
            return Err("the requested model differs from the live session".into());
        }
        if self.job.max_cost.is_some_and(|n| !n.is_finite() || n <= 0.0) { return Err("invalid job budget".into()); }
        let timeout = Duration::from_secs(self.job.timeout_secs).saturating_sub(self.queued.elapsed());
        if timeout.is_zero() || self.reply.as_ref().is_some_and(|r| r.is_closed()) {
            return Ok(json!({"status":"timeout","reason":"expired in the session queue","exit_code":124,"session_id":agent.session_id}));
        }
        let (input, pursuit) = crate::execution::prompt(&message_for(&self.job))?;
        {
            let mut g = goal.lock().unwrap();
            if g.is_some() || bg.fleet.pending() { return Err("session has an unfinished goal or background task".into()); }
            *g = pursuit;
        }
        let budget = agent.env.budget.clone();
        let before = budget.snapshot();
        if let Some(usd) = self.job.max_cost {
            let cap = before.spent_usd + usd;
            budget.set_limit(Some(before.limit_usd.map_or(cap, |limit| limit.min(cap))));
        }
        bg.timeout = Some(timeout);
        bg.cancel = tokio_util::sync::CancellationToken::new();
        let report = crate::execution::run(agent, input, goal, bg).await;
        bg.timeout = None;
        bg.cancel = tokio_util::sync::CancellationToken::new();
        if self.job.max_cost.is_some() { budget.set_limit(before.limit_usd); }
        if let Some(g) = goal.lock().unwrap().take() {
            g.announce(&agent.handle(), "stop", None, Some("scheduled execution ended".into()));
        }
        Ok(report)
    }
}

fn from_report(id: &str, started_at: chrono::DateTime<Utc>, result: Value, last: &str) -> Run {
    let status = result["status"].as_str().unwrap_or("error").to_string();
    let reason = result["reason"].as_str().unwrap_or("no run result");
    let summary = if result["exit_code"] == 0 && !last.trim().is_empty() { last } else { reason };
    Run { job_id: id.into(), started_at, ended_at: Utc::now(), status,
        session_id: result["session_id"].as_str().map(str::to_string),
        summary: summary.chars().take(500).collect(), result: Some(result) }
}

/// Falling back to a subprocess is safe only before sending. An ambiguous
/// timeout or a lost reply must never launch the same job a second time.
async fn live_run(sid: &str, job: &Job) -> Result<Option<Run>> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let socket = match tokio::net::UnixStream::connect(crate::socket::path_for(sid)).await {
        Ok(sock) => sock,
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let (r, mut w) = socket.into_split();
    let cmd = json!({"id":1, "type":"scheduled_run", "job":job});
    w.write_all(format!("{cmd}\n").as_bytes()).await?;
    let line = BufReader::new(r).lines().next_line().await?.context("lost acknowledgement from the session")?;
    let resp: Value = serde_json::from_str(&line)?;
    if resp["success"] != true { bail!("{}", resp["error"].as_str().unwrap_or("live job rejected")); }
    Ok(Some(serde_json::from_value(resp["data"].clone())?))
}

/// Read the event stream incrementally. A scheduled job may produce hours
/// of tool logs, but only the last answer and terminal record are needed.
#[derive(Default)]
struct Capture {
    session: Option<String>,
    last: String,
    result: Option<Value>,
}

impl Capture {
    fn line(&mut self, l: &str) {
        let Ok(v) = serde_json::from_str::<Value>(l) else { return };
        match v["type"].as_str() {
            Some("session_info") => self.session = v["session_id"].as_str().map(str::to_owned),
            Some("run_result") => self.result = Some(v),
            Some("message_end") => {
                let text = v.pointer("/message/parts").and_then(Value::as_array).into_iter().flatten()
                    .filter_map(|p| (p["type"] == "text").then(|| p["text"].as_str()).flatten()).collect::<Vec<_>>().join("\n");
                if !text.trim().is_empty() { self.last = text.chars().take(500).collect(); }
            }
            _ => {}
        }
    }
}

async fn capture(mut child: tokio::process::Child) -> Result<(std::process::ExitStatus, Capture, String)> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut err = child.stderr.take().unwrap();
    let output = async {
        let mut result = Capture::default();
        while let Some(line) = lines.next_line().await? { result.line(&line); }
        Ok::<_, std::io::Error>(result)
    };
    let errors = async {
        let mut buf = [0; 4096];
        let mut tail = Vec::new();
        loop {
            let n = err.read(&mut buf).await?;
            if n == 0 { break; }
            tail.extend_from_slice(&buf[..n]);
            if tail.len() > 8192 { tail.drain(..tail.len() - 4096); }
        }
        Ok::<_, std::io::Error>(String::from_utf8_lossy(&tail).trim().to_string())
    };
    Ok(tokio::try_join!(child.wait(), output, errors)?)
}

/// Run one job to completion; returns the run record.
pub async fn run_job(job: &Job) -> Run {
    let started_at = Utc::now();
    let session = job.target.strip_prefix("session:").map(str::to_string);
    let fail = |status: &str, summary: String| Run {
        job_id: job.id.clone(), started_at, ended_at: Utc::now(), status: status.into(),
        session_id: session.clone(), summary, result: None,
    };
    let limit = Duration::from_secs(job.timeout_secs.max(1).saturating_add(15));
    if let Some(sid) = session.as_ref().filter(|_| !job.worktree) {
        match tokio::time::timeout(limit, live_run(sid, job)).await {
            Ok(Ok(Some(r))) => return r,
            Ok(Ok(None)) => {}
            Ok(Err(e)) => return fail("error", e.to_string()),
            Err(_) => return fail("timeout", "live session did not return a result".into()),
        }
    }
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("bp"));
    let mut cmd = tokio::process::Command::new(exe);
    cmd.arg(format!("--print={}", message_for(job))).arg("--json").arg(format!("--cwd={}", job.cwd.display()))
        .arg(format!("--timeout={}", job.timeout_secs.max(1))).arg(format!("--origin=cron:{}", job.id));
    if let Some(sid) = &session { cmd.arg("--resume").arg(sid); }
    if let Some(m) = &job.model { cmd.arg("--model").arg(m); }
    if job.worktree {
        let slug = format!("cron-{}-{}", job.id, bp_core::session::new_session_id());
        cmd.arg(format!("--worktree={slug}"));
    }
    if let Some(cap) = job.max_cost { cmd.arg(format!("--max-cost={cap}")); }
    cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).kill_on_drop(true);
    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return fail("error", format!("could not start bp: {e}")),
    };
    let (status, out, stderr) = match tokio::time::timeout(limit, capture(child)).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => return fail("error", e.to_string()),
        Err(_) => return fail("timeout", format!("worker unresponsive after {}s", limit.as_secs())),
    };
    if let Some(result) = out.result {
        if status.code().is_some_and(|code| result["exit_code"] == code) {
            return from_report(&job.id, started_at, result, &out.last);
        }
    }
    let mut r = fail("error", if stderr.is_empty() { format!("worker exited {status} without a matching task result") } else { stderr });
    if out.session.is_some() { r.session_id = out.session; }
    r
}

/// The daemon loop: run what is due, sleep until the next or 15 s.
pub async fn daemon() -> Result<()> {
    let running: Arc<Mutex<HashSet<String>>> = Default::default();
    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT));
    tracing::info!("scheduler started");
    loop {
        let now = Utc::now();
        let active = running.lock().unwrap().clone();
        let due = jobs::update(|js| Ok(take_due(js, now, &active)))?;
        for (mut job, skipped) in due {
            continue_target(&mut job);
            if skipped {
                let _ = jobs::append_run(&Run { job_id: job.id.clone(), started_at: now, ended_at: now, status: "skipped".into(), session_id: None, summary: "previous run still going".into(), result: None });
                continue;
            }
            running.lock().unwrap().insert(job.id.clone());
            let running = running.clone();
            let slots = slots.clone();
            tokio::spawn(async move {
                let _permit = slots.acquire_owned().await;
                let r = run_job(&job).await;
                tracing::info!("job {} {}", job.id, r.status);
                let _ = jobs::append_run(&r);
                running.lock().unwrap().remove(&job.id);
            });
        }
        let next = jobs::load().unwrap_or_default().iter().filter(|j| j.enabled).filter_map(|j| j.next_run_at).min();
        let wait = next.map(|n| (n - Utc::now()).num_milliseconds().max(200) as u64).unwrap_or(2_000).min(2_000);
        tokio::time::sleep(Duration::from_millis(wait)).await;
    }
}

fn take_due(jobs: &mut [Job], now: chrono::DateTime<Utc>, active: &HashSet<String>) -> Vec<(Job, bool)> {
    let mut due = Vec::new();
    for job in jobs.iter_mut().filter(|j| j.enabled) {
        let Some(at) = job.next_run_at else {
            job.next_run_at = job.next_after(now);
            continue;
        };
        if at > now {
            continue;
        }
        let skipped = active.contains(&job.id);
        if !skipped {
            if job.max_runs.is_some_and(|max| job.runs >= max) {
                job.enabled = false;
                job.next_run_at = None;
                continue;
            }
            job.runs += 1;
        }
        // Missed while asleep: run once, then schedule from now. Incrementing
        // first makes max_runs the number of executions, not one less.
        job.next_run_at = job.next_after(now);
        if job.next_run_at.is_none() {
            job.enabled = false;
        }
        due.push((job.clone(), skipped));
    }
    due
}

#[cfg(target_os = "macos")]
fn login_path() -> String {
    std::process::Command::new("/bin/zsh")
        .args(["-lc", "echo $PATH"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| std::env::var("PATH").unwrap_or_default())
}

#[cfg(target_os = "macos")]
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

#[cfg(target_os = "macos")]
pub fn plist(exe: &Path, path_env: &str, log: &Path) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{LABEL}</string>
  <key>ProgramArguments</key>
  <array><string>{}</string><string>scheduler</string><string>run</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>EnvironmentVariables</key>
  <dict><key>PATH</key><string>{}</string></dict>
  <key>StandardOutPath</key><string>{}</string>
  <key>StandardErrorPath</key><string>{}</string>
</dict>
</plist>
"#,
        xml_escape(&exe.display().to_string()),
        xml_escape(path_env),
        xml_escape(&log.display().to_string()),
        xml_escape(&log.display().to_string())
    )
}

#[cfg(target_os = "macos")]
fn launchctl(args: &[&str]) -> std::process::Output {
    std::process::Command::new("launchctl").args(args).output().unwrap_or_else(|e| std::process::Output {
        status: std::os::unix::process::ExitStatusExt::from_raw(127 << 8),
        stdout: Vec::new(),
        stderr: format!("launchctl: {e} (the scheduler needs macOS)").into_bytes(),
    })
}

#[cfg(target_os = "macos")]
fn uid() -> u32 {
    unsafe { libc::getuid() }
}

pub fn install(refresh_env_only: bool) -> Result<()> {
    let (p, log) = install_quietly()?;
    println!("{} {} (log: {})", if refresh_env_only { "refreshed" } else { "installed" }, p.display(), log.display());
    Ok(())
}

/// Writes the launchd agent and starts it; (plist, log) on success.
#[cfg(target_os = "macos")]
fn install_quietly() -> Result<(PathBuf, PathBuf)> {
    let exe = std::env::current_exe()?.canonicalize()?;
    let log = bp_core::config::state_dir().join("logs/scheduler.log");
    std::fs::create_dir_all(log.parent().unwrap())?;
    let p = plist_path();
    std::fs::create_dir_all(p.parent().unwrap())?;
    std::fs::write(&p, plist(&exe, &login_path(), &log))?;
    let target = format!("gui/{}", uid());
    let _ = launchctl(&["bootout", &format!("{target}/{LABEL}")]);
    let o = launchctl(&["bootstrap", &target, &p.display().to_string()]);
    if !o.status.success() {
        bail!("launchctl bootstrap failed: {}", String::from_utf8_lossy(&o.stderr).trim());
    }
    Ok((p, log))
}

#[cfg(not(target_os = "macos"))]
fn install_quietly() -> Result<(PathBuf, PathBuf)> {
    bail!("scheduler daemon installation is currently macOS launchd only; on Linux run `bp scheduler run` via systemd or system cron")
}

/// Whether launchd has the scheduler.
#[cfg(target_os = "macos")]
pub fn running() -> bool {
    launchctl(&["print", &format!("gui/{}/{LABEL}", uid())]).status.success()
}

#[cfg(not(target_os = "macos"))]
pub fn running() -> bool {
    false
}

/// The scheduler, started if it is not: jobs added without it would never
/// run, and nobody would be told. "running" or "installed".
pub fn ensure() -> std::result::Result<String, String> {
    if !cfg!(target_os = "macos") {
        return Err("scheduler daemon is currently macOS launchd only; use systemd/cron on Linux".into());
    }
    if running() {
        return Ok("running".into());
    }
    install_quietly().map(|_| "installed".into()).map_err(|e| format!("{e:#}"))
}

#[cfg(target_os = "macos")]
pub fn uninstall() -> Result<()> {
    let _ = launchctl(&["bootout", &format!("gui/{}/{LABEL}", uid())]);
    let p = plist_path();
    if p.exists() {
        std::fs::remove_file(&p)?;
    }
    println!("uninstalled");
    Ok(())
}

#[cfg(not(target_os = "macos"))]
pub fn uninstall() -> Result<()> {
    bail!("scheduler daemon uninstall is currently macOS launchd only")
}

pub fn status() -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        let o = launchctl(&["print", &format!("gui/{}/{LABEL}", uid())]);
        if o.status.success() {
            let t = String::from_utf8_lossy(&o.stdout);
            let state = t.lines().find(|l| l.trim_start().starts_with("state =")).map(str::trim).unwrap_or("state = ?");
            let pid = t.lines().find(|l| l.trim_start().starts_with("pid =")).map(str::trim).unwrap_or("");
            println!("scheduler: {state} {pid}");
        } else {
            println!("scheduler: not installed (bp scheduler install)");
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        println!("scheduler: macOS launchd only (on Linux run `bp scheduler run` via systemd/cron)");
    }
    let js = jobs::load().unwrap_or_default();
    println!("{} job(s), {} enabled", js.len(), js.iter().filter(|j| j.enabled).count());
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn add(
    expr: &str,
    cwd: &Path,
    prompt: &str,
    name: Option<String>,
    model: Option<String>,
    continue_session: bool,
    worktree: bool,
    max_cost: Option<f64>,
    max_runs: Option<u32>,
    timeout_secs: u64,
) -> Result<()> {
    let schedule = jobs::parse_every(expr)?;
    let cwd = cwd.canonicalize().with_context(|| format!("cwd {}", cwd.display()))?;
    if let Some(c) = max_cost {
        if !c.is_finite() || c <= 0.0 {
            bail!("--max-cost must be a positive number");
        }
    }
    if max_runs == Some(0) {
        bail!("--max-runs must be at least 1");
    }
    let now = Utc::now();
    let mut job = Job {
        id: jobs::new_job_id(),
        name: name.unwrap_or_else(|| prompt.chars().take(40).collect()),
        schedule,
        cwd,
        prompt: prompt.to_string(),
        model,
        target: "new".into(),
        created_by: "user".into(),
        enabled: true,
        expires_at: None,
        max_runs,
        runs: 0,
        timeout_secs,
        next_run_at: None,
        created_at: now,
        worktree,
        max_cost,
    };
    job.next_run_at = job.next_after(now);
    if continue_session {
        // Every run continues one session, created by the first.
        job.target = "continue".into();
    }
    let j = job.clone();
    jobs::update(move |js| {
        js.push(job);
        Ok(())
    })?;
    match ensure() {
        Ok(s) if s == "installed" => println!("started the scheduler (it was not running)"),
        Ok(_) => {}
        Err(e) => eprintln!("warning: the scheduler is not running and could not be started ({e}); this job will not run until `bp scheduler install` works"),
    }
    println!("added {}: {} — next {}", j.id, j.describe(), j.next_run_at.map(|t| t.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string()).unwrap_or_else(|| "-".into()));
    Ok(())
}

pub fn list() -> Result<()> {
    println!("scheduler: {}", if running() { "running" } else { "NOT running — jobs will not run (bp scheduler install)" });
    let js = jobs::load()?;
    if js.is_empty() {
        println!("no jobs");
    }
    for j in js {
        let next = j.next_run_at.map(|t| t.with_timezone(&Local).format("%m-%d %H:%M").to_string()).unwrap_or_else(|| "-".into());
        let exp = j.expires_at.map(|t| format!(" expires {}", t.with_timezone(&Local).format("%m-%d"))).unwrap_or_default();
        let mut tags = String::new();
        if j.worktree {
            tags.push_str(" [worktree]");
        }
        if let Some(c) = j.max_cost {
            tags.push_str(&format!(" [max {}]", bp_llm::models::dollars(c)));
        }
        let runs = match j.max_runs {
            Some(m) => format!("{}/{m}", j.runs),
            None => j.runs.to_string(),
        };
        println!("{} {} {:<18} next {next}  by {}{exp}  runs {runs}{tags}  {}", j.id, if j.enabled { "on " } else { "off" }, j.describe(), j.created_by, j.name);
    }
    Ok(())
}

pub fn set_enabled(id: &str, on: bool) -> Result<()> {
    let id2 = id.to_string();
    let found = jobs::update(move |js| {
        let mut found = false;
        for j in js.iter_mut().filter(|j| j.id == id2) {
            j.enabled = on;
            if on && j.next_run_at.is_none() {
                j.next_run_at = j.next_after(Utc::now());
            }
            found = true;
        }
        Ok(found)
    })?;
    if !found {
        bail!("no job {id}");
    }
    println!("{id} {}", if on { "resumed" } else { "paused" });
    Ok(())
}

pub fn remove(id: &str) -> Result<()> {
    let id2 = id.to_string();
    let n = jobs::update(move |js| {
        let b = js.len();
        js.retain(|j| j.id != id2);
        Ok(b - js.len())
    })?;
    if n == 0 {
        bail!("no job {id}");
    }
    println!("removed {id}");
    Ok(())
}

/// A model's job made permanent.
pub fn keep(id: &str) -> Result<()> {
    let id2 = id.to_string();
    let found = jobs::update(move |js| {
        let mut found = false;
        for j in js.iter_mut().filter(|j| j.id == id2) {
            j.expires_at = None;
            j.created_by = "user".into();
            found = true;
        }
        Ok(found)
    })?;
    if !found {
        bail!("no job {id}");
    }
    println!("{id} kept");
    Ok(())
}

pub async fn run_now(id: &str, json: bool) -> Result<i32> {
    let mut job = jobs::load()?.into_iter().find(|j| j.id == id).with_context(|| format!("no job {id}"))?;
    continue_target(&mut job);
    let r = run_job(&job).await;
    jobs::append_run(&r)?;
    if json { println!("{}", serde_json::to_string(&r)?); } else { print_run(&r); }
    Ok(r.result.as_ref().and_then(|v| v["exit_code"].as_i64()).unwrap_or(if r.status == "timeout" { 124 } else { 1 }) as i32)
}

fn print_run(r: &Run) {
    let ms = (r.ended_at - r.started_at).num_milliseconds();
    println!(
        "{} {} {:<9} {:>6.1}s  session {}  {}",
        r.started_at.with_timezone(&Local).format("%m-%d %H:%M"),
        r.job_id,
        r.status,
        ms as f64 / 1000.0,
        r.session_id.as_deref().map(|s| &s[..8.min(s.len())]).unwrap_or("-"),
        r.summary.lines().next().unwrap_or("")
    );
}

pub fn log(id: Option<&str>, n: usize, json: bool) -> Result<()> {
    let rs = jobs::runs(id, n);
    if json {
        for r in rs { println!("{}", serde_json::to_string(&r)?); }
        return Ok(());
    }
    if rs.is_empty() {
        println!("no runs");
    }
    for r in rs {
        print_run(&r);
    }
    Ok(())
}

/// Resolve the `continue` target: the session the first run created.
pub fn continue_target(job: &mut Job) {
    if job.target != "continue" {
        return;
    }
    if let Some(sid) = jobs::runs(Some(&job.id), 1000).into_iter().rev().find_map(|r| r.session_id) {
        job.target = format!("session:{sid}");
    } else {
        job.target = "new".into();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bp_core::jobs::Schedule;

    #[test]
    #[cfg(target_os = "macos")]
    fn plist_has_the_daemon_and_path() {
        let p = plist(Path::new("/usr/local/bin/bp"), "/opt/homebrew/bin:/usr/bin", Path::new("/tmp/s.log"));
        assert!(p.contains("<string>/usr/local/bin/bp</string><string>scheduler</string><string>run</string>"));
        assert!(p.contains("<key>PATH</key><string>/opt/homebrew/bin:/usr/bin</string>"));
        assert!(p.contains("<key>KeepAlive</key><true/>"));
    }

    #[test]
    fn model_wakeups_say_who_set_them() {
        let now = Utc::now();
        let j = Job {
            id: "j1".into(),
            name: "n".into(),
            schedule: Schedule::At { at: now },
            cwd: "/".into(),
            prompt: "check the deploy".into(),
            model: None,
            target: "session:s".into(),
            created_by: "model:s".into(),
            enabled: true,
            expires_at: None,
            max_runs: None,
            runs: 0,
            timeout_secs: 60,
            next_run_at: None,
            created_at: now,
            worktree: false,
            max_cost: None,
        };
        let m = message_for(&j);
        assert!(m.starts_with("[Scheduled wake-up, set by you at "));
        assert!(m.ends_with("check the deploy"));
    }

    #[test]
    fn max_runs_is_an_execution_cap() {
        let now = Utc::now();
        let mut jobs = vec![Job {
            id: "j1".into(), name: "n".into(), schedule: Schedule::Every { secs: 60 }, cwd: "/".into(), prompt: "p".into(), model: None,
            target: "new".into(), created_by: "user".into(), enabled: true, expires_at: None, max_runs: Some(1), runs: 0,
            timeout_secs: 60, next_run_at: Some(now), created_at: now, worktree: false, max_cost: None,
        }];
        let due = take_due(&mut jobs, now, &HashSet::new());
        assert_eq!(due.len(), 1);
        assert_eq!(jobs[0].runs, 1);
        assert!(!jobs[0].enabled && jobs[0].next_run_at.is_none());
        assert!(take_due(&mut jobs, now + chrono::Duration::minutes(2), &HashSet::new()).is_empty());
    }

    #[tokio::test]
    async fn live_job_waits_for_verification_and_restores_the_sessions_budget() {
        use bp_core::testkit;
        let tmp = tempfile::tempdir().unwrap();
        let _home = bp_core::session::tests_env::home(tmp.path());
        let m = testkit::Mock::default();
        m.push(testkit::text("done"));
        let mut agent = bp_core::Agent::new(bp_core::AgentSetup {
            model: testkit::model(&m.serve().await), cwd: tmp.path().to_path_buf(), system: "test".into(), thinking: None,
            tools: Default::default(), hooks: vec![], session: None, messages: vec![], env: Default::default(),
            instant_interrupt: true, retry: Default::default(), client: reqwest::Client::new(), compaction: Default::default(),
            small_model: None, message_ids: vec![], snapshots: None, title_prompt: None,
        });
        agent.env.budget.set_limit(Some(5.));
        let mut bg = crate::execution::Background::attach(&agent, bp_tools::fleet::Fleet::new());
        let goal = crate::execution::shared_goal(None);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let me = crate::socket::Me { session_id: agent.session_id.clone(), cwd: agent.cwd.clone(), summary: Default::default(), jobs: Some(tx) };
        let _listener = crate::socket::serve(me, agent.handle(), tokio::sync::mpsc::unbounded_channel().0).unwrap();
        let job = Job {
            id: "live".into(), name: "run".into(), schedule: Schedule::Every { secs: 60 }, cwd: agent.cwd.clone(),
            prompt: "/goal --verify true".into(), model: None, target: format!("session:{}", agent.session_id),
            created_by: "user".into(), enabled: true, expires_at: None, max_runs: None, runs: 0, timeout_secs: 10,
            next_run_at: None, created_at: Utc::now(), worktree: false, max_cost: Some(1.),
        };
        let started = tokio::spawn(async move { run_job(&job).await });
        let Some(crate::tui::Job::Scheduled(work)) = tokio::time::timeout(Duration::from_secs(3), rx.recv()).await.unwrap() else { panic!("expected a live job") };
        assert!(!started.is_finished());
        work.execute(&mut agent, &mut bg, &goal).await;
        let r = started.await.unwrap();
        assert_eq!(r.status, "verified");
        assert_eq!(r.result.unwrap()["verification"]["exit_code"], 0);
        assert_eq!(agent.env.budget.snapshot().limit_usd, Some(5.0));
        assert_eq!(m.requests().len(), 1);
    }
}

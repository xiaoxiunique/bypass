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

/// Run one job to completion; returns the run record.
pub async fn run_job(job: &Job) -> Run {
    let started_at = Utc::now();
    let msg = message_for(job);
    let finish = |status: &str, session_id: Option<String>, summary: String| Run {
        job_id: job.id.clone(),
        started_at,
        ended_at: Utc::now(),
        status: status.into(),
        session_id,
        summary,
    };
    let session = job.target.strip_prefix("session:").map(str::to_string);
    // A session open in a terminal takes it through its socket, queued.
    if let Some(sid) = &session {
        let cmd = json!({"id": 1, "type": "prompt", "message": msg});
        if let Some(resp) = crate::socket::send(sid, &cmd).await {
            if resp.get("success") == Some(&Value::Bool(true)) {
                return finish("delivered", Some(sid.clone()), String::new());
            }
        }
    }
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("bp"));
    let mut cmd = tokio::process::Command::new(exe);
    cmd.arg(format!("--print={msg}")).arg("--json").arg(format!("--cwd={}", job.cwd.display()));
    match &session {
        Some(sid) => {
            cmd.arg("--resume").arg(sid);
        }
        None => {
            cmd.arg("--origin").arg(format!("cron:{}", job.id));
        }
    }
    if let Some(m) = &job.model {
        cmd.arg("--model").arg(m);
    }
    if job.worktree {
        let slug = format!("cron-{}-{}", job.id, Utc::now().format("%Y%m%d-%H%M%S"));
        cmd.arg(format!("--worktree={slug}"));
    }
    if let Some(cap) = job.max_cost {
        cmd.arg(format!("--max-cost={cap}"));
    }
    cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).kill_on_drop(true);
    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return finish("error", session, format!("could not start bp: {e}")),
    };
    let out = match tokio::time::timeout(Duration::from_secs(job.timeout_secs.max(30)), child.wait_with_output()).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => return finish("error", session, e.to_string()),
        Err(_) => return finish("timeout", session, format!("killed after {}s", job.timeout_secs)),
    };
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut sid = session;
    let mut last = String::new();
    for l in stdout.lines() {
        let Ok(v) = serde_json::from_str::<Value>(l) else { continue };
        match v.get("type").and_then(Value::as_str) {
            Some("session_info") => sid = v.get("session_id").and_then(Value::as_str).map(str::to_string).or(sid),
            Some("message_end") => {
                let t = v.pointer("/message/parts").and_then(Value::as_array).into_iter().flatten().filter_map(|p| p.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n");
                if !t.trim().is_empty() {
                    last = t;
                }
            }
            _ => {}
        }
    }
    let summary: String = last.chars().take(500).collect();
    if out.status.success() {
        finish("ok", sid, summary)
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        finish("error", sid, if summary.is_empty() { err.chars().take(500).collect() } else { summary })
    }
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
                let _ = jobs::append_run(&Run { job_id: job.id.clone(), started_at: now, ended_at: now, status: "skipped".into(), session_id: None, summary: "previous run still going".into() });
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
        timeout_secs: 1800,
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

pub async fn run_now(id: &str) -> Result<()> {
    let mut job = jobs::load()?.into_iter().find(|j| j.id == id).with_context(|| format!("no job {id}"))?;
    continue_target(&mut job);
    let r = run_job(&job).await;
    jobs::append_run(&r)?;
    print_run(&r);
    Ok(())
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

pub fn log(id: Option<&str>, n: usize) -> Result<()> {
    let rs = jobs::runs(id, n);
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
}

//! Scheduled jobs: model wake-ups and cron jobs, in
//! `~/.bp/jobs.json`, with runs appended to `~/.bp/jobs.log`. One store
//! for the CLI, the `schedule` tool and the scheduler daemon.

use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Duration, Local, NaiveTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::str::FromStr;

/// At most this many live jobs a model may create per session.
pub const MAX_PER_SESSION: usize = 5;
/// Recurring jobs a model creates lapse after this long.
pub const MODEL_JOB_TTL_DAYS: i64 = 7;
pub const MIN_INTERVAL_SECS: i64 = 60;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Schedule {
    /// Once, at this instant.
    At { at: DateTime<Utc> },
    /// Every `secs`, starting at `next`.
    Every { secs: i64 },
    /// A 5-field cron expression (or @daily etc.), local time.
    Cron { expr: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub name: String,
    pub schedule: Schedule,
    pub cwd: PathBuf,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// `session:<id>` (continue that session) or `new`.
    pub target: String,
    /// `user` or `model:<session id>`.
    pub created_by: String,
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_runs: Option<u32>,
    #[serde(default)]
    pub runs: u32,
    pub timeout_secs: u64,
    pub next_run_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    /// Run each headless execution inside an isolated git worktree (`--worktree`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub worktree: bool,
    /// Hard USD budget cap per execution (`--max-cost`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cost: Option<f64>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Run {
    pub job_id: String,
    pub started_at: DateTime<Utc>,
    pub ended_at: DateTime<Utc>,
    /// Terminal run status. Older logs also contain ok and delivered.
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default)]
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
}

pub fn store_path() -> PathBuf {
    crate::config::state_dir().join("jobs.json")
}

pub fn log_path() -> PathBuf {
    crate::config::state_dir().join("jobs.log")
}

/// "90s", "10m", "2h", "1d", or compound like "1h30m" → seconds (strictly > 0).
pub fn parse_interval(s: &str) -> Option<i64> {
    let mut rest = s.trim();
    if rest.is_empty() {
        return None;
    }
    let mut total: i64 = 0;
    let mut parts = 0usize;
    while !rest.is_empty() {
        let num_end = rest.find(|c: char| !c.is_ascii_digit())?;
        if num_end == 0 {
            return None;
        }
        let n: i64 = rest[..num_end].parse().ok()?;
        let after_num = &rest[num_end..];
        let unit_end = after_num.find(|c: char| c.is_ascii_digit()).unwrap_or(after_num.len());
        let unit = after_num[..unit_end].trim();
        let mult: i64 = match unit {
            "s" | "sec" | "secs" => 1,
            "m" | "min" | "mins" => 60,
            "h" | "hr" | "hrs" => 3600,
            "d" | "day" | "days" => 86400,
            _ => return None,
        };
        let seg = n.checked_mul(mult)?;
        total = total.checked_add(seg)?;
        parts += 1;
        rest = after_num[unit_end..].trim_start();
    }
    (parts > 0 && total > 0).then_some(total)
}

/// "10m" (from now), "14:30" (today, else tomorrow, local), or RFC 3339.
pub fn parse_when(s: &str, now: DateTime<Local>) -> Result<DateTime<Utc>> {
    let s = s.trim();
    if let Some(secs) = parse_interval(s) {
        return Ok((now + Duration::seconds(secs)).with_timezone(&Utc));
    }
    if let Ok(t) = NaiveTime::parse_from_str(s, "%H:%M") {
        let today = now.date_naive().and_time(t);
        let mut at = Local.from_local_datetime(&today).single().ok_or_else(|| anyhow!("ambiguous local time {s}"))?;
        if at <= now {
            at += Duration::days(1);
        }
        return Ok(at.with_timezone(&Utc));
    }
    DateTime::parse_from_rfc3339(s).map(|d| d.with_timezone(&Utc)).map_err(|_| anyhow!("cannot read time {s:?}: use 10m, 2h, 14:30 or RFC 3339"))
}

/// Validate a 5-field cron expression or `@hourly`/`@daily`/`@weekly`/`@monthly`
/// and return its normalized 5-field form.
pub fn validate_cron(s: &str) -> Result<String> {
    let expr = normalize_cron(s);
    croner::Cron::from_str(&expr).map_err(|e| anyhow!("bad cron expression {s:?}: {e}"))?;
    Ok(expr)
}

/// Next local-time occurrence of a normalized cron expression strictly after `after`.
pub fn next_cron_after(expr: &str, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let c = croner::Cron::from_str(expr).ok()?;
    c.find_next_occurrence(&after.with_timezone(&Local), false)
        .ok()
        .map(|d| d.with_timezone(&Utc))
}

/// A cron expression or an interval ("5m") as a schedule.
pub fn parse_every(s: &str) -> Result<Schedule> {
    if let Some(secs) = parse_interval(s) {
        if secs < MIN_INTERVAL_SECS {
            bail!("interval must be at least a minute");
        }
        return Ok(Schedule::Every { secs });
    }
    let expr = validate_cron(s)?;
    Ok(Schedule::Cron { expr })
}

fn normalize_cron(s: &str) -> String {
    match s.trim() {
        "@hourly" => "0 * * * *".into(),
        "@daily" | "@midnight" => "0 0 * * *".into(),
        "@weekly" => "0 0 * * 0".into(),
        "@monthly" => "0 0 1 * *".into(),
        other => other.to_string(),
    }
}

impl Job {
    /// The next run strictly after `after`, or `None` when the job is done.
    pub fn next_after(&self, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let next = match &self.schedule {
            Schedule::At { at } => (*at > after).then_some(*at),
            Schedule::Every { secs } => Some(after + Duration::seconds(*secs)),
            Schedule::Cron { expr } => next_cron_after(expr, after),
        }?;
        if self.expires_at.is_some_and(|e| next > e) || self.max_runs.is_some_and(|m| self.runs >= m) {
            return None;
        }
        Some(next)
    }

    pub fn is_recurring(&self) -> bool {
        !matches!(self.schedule, Schedule::At { .. })
    }

    pub fn describe(&self) -> String {
        match &self.schedule {
            Schedule::At { at } => format!("once at {}", at.with_timezone(&Local).format("%Y-%m-%d %H:%M")),
            Schedule::Every { secs } => format!("every {}", human_secs(*secs)),
            Schedule::Cron { expr } => format!("cron {expr}"),
        }
    }
}

pub fn human_secs(s: i64) -> String {
    if s % 86400 == 0 {
        format!("{}d", s / 86400)
    } else if s % 3600 == 0 {
        format!("{}h", s / 3600)
    } else if s % 60 == 0 {
        format!("{}m", s / 60)
    } else {
        format!("{s}s")
    }
}

pub fn new_job_id() -> String {
    format!("j{:07x}", rand::random::<u32>() & 0x0fff_ffff)
}

/// Read-modify-write under an exclusive lock on the store file.
pub fn update<T>(f: impl FnOnce(&mut Vec<Job>) -> Result<T>) -> Result<T> {
    let path = store_path();
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(path.with_extension("lock"))?;
    lock.lock()?;
    let mut jobs = load_unlocked()?;
    let r = f(&mut jobs)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&jobs)?)?;
    std::fs::rename(&tmp, &path)?;
    Ok(r)
}

fn load_unlocked() -> Result<Vec<Job>> {
    match std::fs::read(store_path()) {
        Ok(b) => serde_json::from_slice(&b).context("reading jobs.json"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.into()),
    }
}

pub fn load() -> Result<Vec<Job>> {
    load_unlocked()
}

/// Cap `jobs.log` at ~2 MB by keeping the newest 1000 records on rotation.
const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;
const KEEP_LOG_LINES: usize = 1000;

pub fn append_run(r: &Run) -> Result<()> {
    use std::io::Write;
    let path = log_path();
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(path.with_extension("log.lock"))?;
    lock.lock()?;
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&path)?;
    writeln!(f, "{}", serde_json::to_string(r)?)?;
    drop(f);
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > MAX_LOG_BYTES) {
        if let Ok(text) = std::fs::read_to_string(&path) {
            let lines: Vec<&str> = text.lines().collect();
            let start = lines.len().saturating_sub(KEEP_LOG_LINES);
            let mut trimmed = lines[start..].join("\n");
            trimmed.push('\n');
            let tmp = path.with_extension("log.tmp");
            if std::fs::write(&tmp, trimmed).is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            }
        }
    }
    Ok(())
}

/// Atomically claim due jobs targeting `session:<session_id>` from `jobs.json`,
/// advancing `runs` and `next_run_at` under the store lock so neither the live
/// session nor an external daemon can double-fire the same occurrence.
pub fn take_due_for_session(session_id: &str, now: DateTime<Utc>) -> Result<Vec<Job>> {
    if !store_path().exists() {
        return Ok(Vec::new());
    }
    let target = format!("session:{session_id}");
    update(|jobs| {
        let mut due = Vec::new();
        // An isolated run must be started by the scheduler, even when the
        // target session happens to be open.
        for job in jobs.iter_mut().filter(|j| j.enabled && !j.worktree && j.target == target) {
            let Some(at) = job.next_run_at else {
                job.next_run_at = job.next_after(now);
                continue;
            };
            if at > now {
                continue;
            }
            if job.max_runs.is_some_and(|max| job.runs >= max) {
                job.enabled = false;
                job.next_run_at = None;
                continue;
            }
            job.runs += 1;
            job.next_run_at = job.next_after(now);
            if job.next_run_at.is_none() {
                job.enabled = false;
            }
            due.push(job.clone());
        }
        Ok(due)
    })
}

/// Active persistent jobs belonging to `session_id` (created by or targeting it).
pub fn list_session_jobs(session_id: &str) -> Vec<Job> {
    let mine = format!("model:{session_id}");
    let target = format!("session:{session_id}");
    load()
        .unwrap_or_default()
        .into_iter()
        .filter(|j| j.enabled && (j.created_by == mine || j.target == target))
        .collect()
}

/// Remove a job by id when it belongs to `session_id` (created by or targeting it).
pub fn cancel_session_job(session_id: &str, id: &str) -> Result<bool> {
    let mine = format!("model:{session_id}");
    let target = format!("session:{session_id}");
    let wanted = id.to_string();
    update(|js| {
        let before = js.len();
        js.retain(|j| !(j.id == wanted && (j.created_by == mine || j.target == target)));
        Ok(before != js.len())
    })
}

pub fn runs(job: Option<&str>, n: usize) -> Vec<Run> {
    let text = std::fs::read_to_string(log_path()).unwrap_or_default();
    let mut v: Vec<Run> = text.lines().filter_map(|l| serde_json::from_str(l).ok()).filter(|r: &Run| job.is_none_or(|j| r.job_id == j)).collect();
    let skip = v.len().saturating_sub(n);
    v.drain(..skip);
    v
}

/// Add a job a model asked for, enforcing the guards.
pub fn add_model_job(session: &str, cwd: PathBuf, prompt: String, when: DateTime<Utc>, every: Option<Schedule>, until: Option<DateTime<Utc>>, max_runs: Option<u32>) -> Result<Job> {
    update(|jobs| {
        let mine = jobs.iter().filter(|j| j.enabled && j.created_by == format!("model:{session}")).count();
        if mine >= MAX_PER_SESSION {
            bail!("this session already has {MAX_PER_SESSION} scheduled jobs; cancel one first (schedule_cancel)");
        }
        let now = Utc::now();
        let (schedule, expires) = match every {
            Some(s) => (s, Some(until.unwrap_or(now + Duration::days(MODEL_JOB_TTL_DAYS)).min(now + Duration::days(MODEL_JOB_TTL_DAYS)))),
            None => (Schedule::At { at: when }, None),
        };
        let job = Job {
            id: new_job_id(),
            name: prompt.chars().take(40).collect(),
            schedule,
            cwd,
            prompt,
            model: None,
            target: format!("session:{session}"),
            created_by: format!("model:{session}"),
            enabled: true,
            expires_at: expires,
            max_runs,
            runs: 0,
            timeout_secs: 1800,
            next_run_at: Some(when),
            created_at: now,
            worktree: false,
            max_cost: None,
        };
        jobs.push(job.clone());
        Ok(job)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_times_and_intervals() {
        let now = Local.with_ymd_and_hms(2026, 10, 11, 12, 0, 0).unwrap();
        assert_eq!(parse_when("10m", now).unwrap(), (now + Duration::minutes(10)).with_timezone(&Utc));
        let t = parse_when("09:30", now).unwrap().with_timezone(&Local);
        assert_eq!((t.format("%d %H:%M").to_string()), "12 09:30", "past time today means tomorrow");
        assert!(parse_when("whenever", now).is_err());
        assert_eq!(parse_interval("2h"), Some(7200));
        assert_eq!(parse_interval("1h30m"), Some(5400));
        assert_eq!(parse_interval("0m"), None);
        assert!(parse_every("30s").is_err());
        assert_eq!(parse_every("@daily").unwrap(), Schedule::Cron { expr: "0 0 * * *".into() });
        assert!(parse_every("61 * * * *").is_err());
    }

    #[test]
    fn next_runs_respect_limits() {
        let now = Utc::now();
        let mut j = Job {
            id: "j1".into(),
            name: "n".into(),
            schedule: Schedule::Every { secs: 300 },
            cwd: "/".into(),
            prompt: "p".into(),
            model: None,
            target: "new".into(),
            created_by: "user".into(),
            enabled: true,
            expires_at: Some(now + Duration::minutes(7)),
            max_runs: None,
            runs: 0,
            timeout_secs: 60,
            next_run_at: None,
            created_at: now,
            worktree: false,
            max_cost: None,
        };
        assert_eq!(j.next_after(now), Some(now + Duration::minutes(5)));
        assert_eq!(j.next_after(now + Duration::minutes(5)), None, "past expiry");
        j.expires_at = None;
        j.max_runs = Some(2);
        j.runs = 2;
        assert_eq!(j.next_after(now), None);
        j.schedule = Schedule::Cron { expr: "0 9 * * 1-5".into() };
        j.max_runs = None;
        let n = j.next_after(now).unwrap().with_timezone(&Local);
        assert_eq!(n.format("%H:%M").to_string(), "09:00");
    }

    #[test]
    fn model_jobs_are_capped_per_session() {
        let home = tempfile::tempdir().unwrap();
        let _g = crate::session::tests_env::home(home.path());
        let at = Utc::now() + Duration::minutes(10);
        for _ in 0..MAX_PER_SESSION {
            add_model_job("s1", "/".into(), "check".into(), at, None, None, None).unwrap();
        }
        assert!(add_model_job("s1", "/".into(), "one more".into(), at, None, None, None).is_err());
        add_model_job("s2", "/".into(), "other session".into(), at, None, None, None).unwrap();
        let rec = add_model_job("s3", "/".into(), "loop".into(), at, Some(Schedule::Every { secs: 300 }), None, None).unwrap();
        assert!(rec.expires_at.unwrap() <= Utc::now() + Duration::days(MODEL_JOB_TTL_DAYS));
        assert_eq!(load().unwrap().len(), MAX_PER_SESSION + 2);

        // Claim due jobs for s3 atomically without touching other sessions.
        let due_early = take_due_for_session("s3", at - Duration::seconds(5)).unwrap();
        assert!(due_early.is_empty());
        let due_now = take_due_for_session("s3", at + Duration::seconds(1)).unwrap();
        assert_eq!(due_now.len(), 1);
        assert_eq!(due_now[0].id, rec.id);
        assert_eq!(due_now[0].runs, 1);
        // Second call at the same instant must not double-fire.
        assert!(take_due_for_session("s3", at + Duration::seconds(2)).unwrap().is_empty());
    }
}

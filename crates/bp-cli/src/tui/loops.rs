//! `/loop`: session-scoped & persistent recurring prompts.
//!
//! Supports fixed intervals (`5m`, `1h30m`), 5-field cron expressions
//! (`"*/5 * * * *"`, `@hourly`), self-paced loops (agent ends with `NEXT: <delay>`
//! or `NEXT: stop`), `--quiet` isolated checks (runs in a clean side context and
//! stays silent on `NO_CHANGE` / `NO_REPLY`), `--max <n>`, `--after <delay>`,
//! `--persist` (promote to `~/.bp/jobs.json`), and `pause` / `resume` / `run` / `stop`.
//!
//! Active loops are checkpointed into the session file so `--resume` restores
//! them (paused for safety until `/loop resume`), never losing work on restart.

use bp_core::session::{Entry, EntryBody};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

/// A loop runs for at most a week before expiring automatically.
pub const MAX_AGE_SECS: i64 = 7 * 24 * 3600;
/// Shortest interval, and the bounds a self-paced run may pick.
pub const MIN_EVERY: Duration = Duration::from_secs(60);
pub const MAX_PACE: Duration = Duration::from_secs(3600);
/// Default fallback delay when a self-paced run omits `NEXT:`.
pub const PACE_DEFAULT: Duration = Duration::from_secs(600);
/// Consecutive errors before a loop auto-pauses (circuit breaker).
pub const MAX_CONSECUTIVE_FAILURES: u32 = 3;
/// Grace window while a sent loop job waits to start its turn.
pub const START_GRACE: Duration = Duration::from_secs(600);

/// Appended to self-paced loop prompts.
pub const PACE_NOTE: &str = "[/loop, self-paced: this prompt repeats. When this run is done, end your reply with one line `NEXT: <delay>` — when to run it again, from 1m to 1h (sooner while something is changing, later when nothing is) — or `NEXT: stop` when it no longer needs repeating.]";

/// Appended to `--quiet` isolated loop prompts.
pub const QUIET_NOTE: &str = "[/loop --quiet: you are running an isolated background check. Do not modify files unless the prompt asks. If everything is normal / unchanged / nothing needs the user's attention, reply with ONLY `NO_CHANGE`. Only write a concise summary if something failed, changed, completed, or needs the user's attention.]";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LoopSchedule {
    Every { secs: u64 },
    Cron { expr: String },
    SelfPaced,
}

impl LoopSchedule {
    pub fn describe(&self) -> String {
        match self {
            Self::Every { secs } => format!("every {}", crate::tui::duration(*secs)),
            Self::Cron { expr } => format!("cron {expr}"),
            Self::SelfPaced => "self-paced".into(),
        }
    }

    pub fn next_after(&self, now: DateTime<Utc>) -> DateTime<Utc> {
        match self {
            Self::Every { secs } => now + chrono::Duration::seconds(*secs as i64),
            Self::Cron { expr } => bp_core::jobs::next_cron_after(expr, now)
                .unwrap_or_else(|| now + chrono::Duration::seconds(60)),
            Self::SelfPaced => now + chrono::Duration::seconds(PACE_DEFAULT.as_secs() as i64),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Loop {
    pub id: u32,
    /// What the user typed, for lists and alerts.
    pub label: String,
    /// Expanded message sent each run (slash commands expanded, notes attached).
    pub message: String,
    pub schedule: LoopSchedule,
    /// Run in an isolated lightweight agent; stay silent on `NO_CHANGE`.
    #[serde(default)]
    pub quiet: bool,
    #[serde(default)]
    pub paused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause_reason: Option<String>,
    pub next_at: DateTime<Utc>,
    pub started_at: DateTime<Utc>,
    #[serde(default)]
    pub runs: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_runs: Option<u32>,
    #[serde(default)]
    pub consecutive_failures: u32,
    /// True while a run of this loop is currently in flight (main or isolated).
    #[serde(skip)]
    pub running: bool,
    #[serde(skip)]
    pub running_since: Option<Instant>,
}

impl Loop {
    pub fn expired(&self, now: DateTime<Utc>) -> bool {
        if (now - self.started_at).num_seconds() >= MAX_AGE_SECS {
            return true;
        }
        self.max_runs.is_some_and(|m| self.runs >= m && !self.running)
    }

    pub fn describe(&self, now: DateTime<Utc>) -> String {
        let mode = if self.quiet { " [quiet]" } else { "" };
        let runs = match self.max_runs {
            Some(m) => format!("{}/{m} runs", self.runs),
            None => format!("{} run(s)", self.runs),
        };
        let state = if self.running {
            "running".to_string()
        } else if self.paused {
            match &self.pause_reason {
                Some(r) => format!("paused ({r})"),
                None => "paused".into(),
            }
        } else {
            let secs = (self.next_at - now).num_seconds().max(0) as u64;
            if secs == 0 {
                "due now".into()
            } else {
                format!("next in {}", crate::tui::duration(secs))
            }
        };
        format!(
            "⟲ #{}{mode} · {} · {runs} · {state} · {}",
            self.id,
            self.schedule.describe(),
            self.label
        )
    }
}

/// Compact status-bar indicator for active loops (empty when there are none).
pub fn status_badge(loops: &[Loop], now: DateTime<Utc>) -> String {
    if loops.is_empty() {
        return String::new();
    }
    if let Some(r) = loops.iter().find(|l| l.running) {
        let extra = if loops.len() > 1 {
            format!(" ({} loops)", loops.len())
        } else {
            String::new()
        };
        return format!(" · ⟲ running #{}{extra}", r.id);
    }
    let active: Vec<&Loop> = loops.iter().filter(|l| !l.paused).collect();
    if active.is_empty() {
        let n = loops.len();
        return format!(" · ⟲ {n} loop{} (paused)", if n == 1 { "" } else { "s" });
    }
    let soonest = active
        .iter()
        .map(|l| (l.next_at - now).num_seconds().max(0) as u64)
        .min()
        .unwrap_or(0);
    let n = loops.len();
    let countdown = if soonest == 0 {
        "due".into()
    } else {
        crate::tui::duration(soonest)
    };
    format!(
        " · ⟲ {n} loop{} · next {countdown}",
        if n == 1 { "" } else { "s" }
    )
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LoopSnapshot {
    next_id: u32,
    loops: Vec<Loop>,
}

/// Persist the session's current loops into the session JSONL log.
pub fn save_snapshot(handle: &bp_core::Handle, next_id: u32, loops: &[Loop]) {
    let snap = LoopSnapshot {
        next_id,
        loops: loops.to_vec(),
    };
    if let Ok(data) = serde_json::to_value(snap) {
        handle.append_custom("loops", data);
    }
}

/// Restore the latest loop snapshot from a resumed session branch.
/// Restored loops start paused so reopening an old session never fires
/// unexpected prompts until the user runs `/loop resume`.
pub fn restore_snapshot(path: &[&Entry]) -> Option<(u32, Vec<Loop>)> {
    let data = path.iter().rev().find_map(|e| match &e.body {
        EntryBody::Custom { kind, data } if kind == "loops" => Some(data),
        _ => None,
    })?;
    let snap: LoopSnapshot = serde_json::from_value(data.clone()).ok()?;
    let now = Utc::now();
    let mut restored = Vec::new();
    for mut l in snap.loops {
        if l.expired(now) {
            continue;
        }
        l.running = false;
        l.running_since = None;
        if !l.paused {
            l.paused = true;
            l.pause_reason = Some("resumed".into());
        }
        restored.push(l);
    }
    if restored.is_empty() {
        return None;
    }
    Some((snap.next_id, restored))
}

#[derive(Debug, PartialEq)]
pub struct CreateSpec {
    pub schedule: LoopSchedule,
    pub prompt: String,
    pub quiet: bool,
    pub persist: bool,
    pub max_runs: Option<u32>,
    pub after: Option<Duration>,
}

#[derive(Debug, PartialEq)]
pub enum LoopAction {
    List,
    Stop(Option<String>),
    Pause(Option<u32>),
    Resume(Option<u32>),
    RunNow(u32),
    Create(CreateSpec),
}

/// Parse an interval like "30s", "5m", "2h", "1h30m", "1d".
pub fn parse_interval(s: &str) -> Option<Duration> {
    let secs = bp_core::jobs::parse_interval(s)?;
    Some(Duration::from_secs(secs as u64))
}

/// Parse `/loop ...` arguments into a structured [`LoopAction`].
pub fn parse_action(arg: &str) -> Result<LoopAction, String> {
    let arg = arg.trim();
    if arg.is_empty() || arg.eq_ignore_ascii_case("list") {
        return Ok(LoopAction::List);
    }
    let (head, tail) = split_first_token(arg);
    match head {
        "stop" | "rm" | "cancel" => {
            let t = tail.trim();
            if t.is_empty() || t.eq_ignore_ascii_case("all") {
                return Ok(LoopAction::Stop(None));
            }
            return Ok(LoopAction::Stop(Some(t.trim_start_matches('#').to_string())));
        }
        "pause" => {
            let t = tail.trim();
            if t.is_empty() || t.eq_ignore_ascii_case("all") {
                return Ok(LoopAction::Pause(None));
            }
            let id = parse_loop_id(t)?;
            return Ok(LoopAction::Pause(Some(id)));
        }
        "resume" => {
            let t = tail.trim();
            if t.is_empty() || t.eq_ignore_ascii_case("all") {
                return Ok(LoopAction::Resume(None));
            }
            let id = parse_loop_id(t)?;
            return Ok(LoopAction::Resume(Some(id)));
        }
        "run" => {
            let t = tail.trim();
            if t.is_empty() {
                return Err("`/loop run <id>`: specify a loop number (see `/loop`).".into());
            }
            let id = parse_loop_id(t)?;
            return Ok(LoopAction::RunNow(id));
        }
        _ => {}
    }

    // Parse leading flags and optional schedule, preserving the prompt verbatim.
    let mut quiet = false;
    let mut persist = false;
    let mut max_runs: Option<u32> = None;
    let mut after: Option<Duration> = None;
    let mut schedule: Option<LoopSchedule> = None;
    let mut rest = arg;

    loop {
        rest = rest.trim_start();
        if rest.is_empty() {
            break;
        }
        if let Some(r) = take_flag(rest, "--quiet").or_else(|| take_flag(rest, "-q")).or_else(|| take_flag(rest, "--isolated")) {
            quiet = true;
            rest = r;
            continue;
        }
        if let Some(r) = take_flag(rest, "--persist") {
            persist = true;
            rest = r;
            continue;
        }
        if let Some((val, r)) = take_kv_flag(rest, "--max").or_else(|| take_kv_flag(rest, "--max-runs")) {
            let n: u32 = val
                .parse()
                .ok()
                .filter(|&n| n > 0)
                .ok_or_else(|| format!("invalid `--max` value {val:?}: expected a positive integer"))?;
            max_runs = Some(n);
            rest = r;
            continue;
        }
        if let Some((val, r)) = take_kv_flag(rest, "--after") {
            let d = parse_interval(val)
                .ok_or_else(|| format!("invalid `--after` delay {val:?}: use e.g. 5m, 1h, 1h30m"))?;
            after = Some(d);
            rest = r;
            continue;
        }
        if schedule.is_none() {
            // Quoted cron expression: "*/5 * * * *" or '0 9 * * 1-5'
            if rest.starts_with('"') || rest.starts_with('\'') {
                if let Some((quoted, r)) = take_quoted(rest) {
                    if let Ok(expr) = bp_core::jobs::validate_cron(&quoted) {
                        schedule = Some(LoopSchedule::Cron { expr });
                        rest = r;
                        continue;
                    }
                }
            }
            let (tok, r) = split_first_token(rest);
            if let Some(d) = parse_interval(tok) {
                if d < MIN_EVERY {
                    return Err("A loop runs at most once a minute (minimum interval: 1m).".into());
                }
                schedule = Some(LoopSchedule::Every { secs: d.as_secs() });
                rest = r;
                continue;
            }
            if tok.starts_with('@') {
                if let Ok(expr) = bp_core::jobs::validate_cron(tok) {
                    schedule = Some(LoopSchedule::Cron { expr });
                    rest = r;
                    continue;
                }
            }
        }
        break;
    }

    let prompt = rest.trim().to_string();
    if prompt.is_empty() {
        return Err(
            "/loop [--quiet] [--persist] [--max N] [--after 5m] [interval|\"cron\"] <prompt>: the prompt is missing."
                .into(),
        );
    }
    let schedule = schedule.unwrap_or(LoopSchedule::SelfPaced);
    if persist && matches!(schedule, LoopSchedule::SelfPaced) {
        return Err(
            "`--persist` requires an explicit interval or cron expression (e.g. `/loop --persist 10m check CI`)."
                .into(),
        );
    }
    Ok(LoopAction::Create(CreateSpec {
        schedule,
        prompt,
        quiet,
        persist,
        max_runs,
        after,
    }))
}

fn parse_loop_id(s: &str) -> Result<u32, String> {
    let s = s.trim().trim_start_matches('#');
    s.parse::<u32>()
        .map_err(|_| format!("invalid loop id {s:?}: expected a number (see `/loop`)"))
}

fn split_first_token(s: &str) -> (&str, &str) {
    match s.find(char::is_whitespace) {
        Some(i) => (&s[..i], s[i..].trim_start()),
        None => (s, ""),
    }
}

fn take_flag<'a>(s: &'a str, flag: &str) -> Option<&'a str> {
    let after = s.strip_prefix(flag)?;
    (after.is_empty() || after.starts_with(char::is_whitespace)).then(|| after.trim_start())
}

fn take_kv_flag<'a>(s: &'a str, flag: &str) -> Option<(&'a str, &'a str)> {
    let after = s.strip_prefix(flag)?;
    if let Some(eq) = after.strip_prefix('=') {
        let (val, rest) = split_first_token(eq);
        return (!val.is_empty()).then_some((val, rest));
    }
    if after.starts_with(char::is_whitespace) {
        let after = after.trim_start();
        let (val, rest) = split_first_token(after);
        return (!val.is_empty()).then_some((val, rest));
    }
    None
}

fn take_quoted(s: &str) -> Option<(String, &str)> {
    let q = s.chars().next()?;
    if q != '"' && q != '\'' {
        return None;
    }
    let mut out = String::new();
    for (i, ch) in s[1..].char_indices() {
        if ch == q {
            return Some((out, s[1 + i + ch.len_utf8()..].trim_start()));
        }
        out.push(ch);
    }
    None
}

/// Normalize a candidate `NEXT:` line by stripping markdown wrappers and list markers.
fn strip_next_directive(line: &str) -> Option<&str> {
    let mut s = line.trim();
    s = s.trim_start_matches(['-', '*', '>', '•', ' ']);
    s = s.trim_matches(|c| matches!(c, '`' | '*' | '_' | ' '));
    let prefix = s.get(..5)?;
    if !prefix.eq_ignore_ascii_case("next:") {
        return None;
    }
    let val = s[5..].trim().trim_matches(|c| matches!(c, '`' | '*' | '_'));
    Some(val)
}

/// The `NEXT:` line a self-paced run ended with: `Some(None)` for stop,
/// `Some(Some(delay))` (clamped within 1m–1h), `None` when absent.
/// Scans the last 3 non-empty lines and tolerates Markdown formatting or
/// trailing notes (e.g. `**NEXT: 15m** (still building)`).
pub fn parse_next(reply: &str) -> Option<Option<Duration>> {
    for line in reply.lines().rev().map(str::trim).filter(|l| !l.is_empty()).take(3) {
        let Some(val) = strip_next_directive(line) else {
            continue;
        };
        let first = val
            .split(|c: char| c.is_whitespace() || matches!(c, '(' | '[' | ',' | ';' | '—' | '–'))
            .next()
            .unwrap_or("")
            .trim_end_matches(['.', '!', ')', ']', '`', '*']);
        if first.eq_ignore_ascii_case("stop") || first.eq_ignore_ascii_case("done") {
            return Some(None);
        }
        if let Some(d) = parse_interval(first) {
            return Some(Some(d.clamp(MIN_EVERY, MAX_PACE)));
        }
    }
    None
}

/// Remove trailing `NEXT: ...` protocol line(s) from a reply before showing it to the user.
pub fn strip_next_line(reply: &str) -> String {
    let mut lines: Vec<&str> = reply.lines().collect();
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    if lines.last().is_some_and(|l| strip_next_directive(l).is_some()) {
        lines.pop();
    }
    lines.join("\n").trim().to_string()
}

/// True when a `--quiet` isolated check reported nothing noteworthy (`NO_CHANGE` / `NO_REPLY`).
pub fn is_quiet_ok(reply: &str) -> bool {
    let cleaned = strip_next_line(reply);
    let token = cleaned
        .trim()
        .trim_matches(|c: char| matches!(c, '`' | '*' | '_' | '.' | '!' | '"' | '\''));
    token.is_empty()
        || token.eq_ignore_ascii_case("NO_CHANGE")
        || token.eq_ignore_ascii_case("NO_REPLY")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_actions_flags_intervals_and_cron() {
        assert_eq!(parse_action(""), Ok(LoopAction::List));
        assert_eq!(parse_action("stop"), Ok(LoopAction::Stop(None)));
        assert_eq!(parse_action("stop #2"), Ok(LoopAction::Stop(Some("2".into()))));
        assert_eq!(parse_action("stop j1234abc"), Ok(LoopAction::Stop(Some("j1234abc".into()))));
        assert_eq!(parse_action("pause 1"), Ok(LoopAction::Pause(Some(1))));
        assert_eq!(parse_action("resume"), Ok(LoopAction::Resume(None)));
        assert_eq!(parse_action("run #3"), Ok(LoopAction::RunNow(3)));

        let c = match parse_action("5m check the CI").unwrap() {
            LoopAction::Create(c) => c,
            other => panic!("{other:?}"),
        };
        assert_eq!(c.schedule, LoopSchedule::Every { secs: 300 });
        assert_eq!(c.prompt, "check the CI");
        assert!(!c.quiet && !c.persist);

        let q = match parse_action("--quiet --max 10 --after 2m 1h30m watch deploy").unwrap() {
            LoopAction::Create(c) => c,
            other => panic!("{other:?}"),
        };
        assert!(q.quiet);
        assert_eq!(q.max_runs, Some(10));
        assert_eq!(q.after, Some(Duration::from_secs(120)));
        assert_eq!(q.schedule, LoopSchedule::Every { secs: 5400 });
        assert_eq!(q.prompt, "watch deploy");

        let cr = match parse_action(r#""*/5 * * * *" --quiet check PRs"#).unwrap() {
            LoopAction::Create(c) => c,
            other => panic!("{other:?}"),
        };
        assert_eq!(cr.schedule, LoopSchedule::Cron { expr: "*/5 * * * *".into() });
        assert!(cr.quiet);
        assert_eq!(cr.prompt, "check PRs");

        let self_paced = match parse_action("check the deploy").unwrap() {
            LoopAction::Create(c) => c,
            other => panic!("{other:?}"),
        };
        assert_eq!(self_paced.schedule, LoopSchedule::SelfPaced);
        assert_eq!(self_paced.prompt, "check the deploy");

        assert!(parse_action("30s too fast").is_err());
        assert!(parse_action("--persist self paced not allowed").is_err());
        assert!(parse_action("--quiet 5m").is_err());
    }

    #[test]
    fn parse_next_is_resilient_to_markdown_case_and_notes() {
        assert_eq!(parse_next("All green.\n\nNEXT: 15m"), Some(Some(Duration::from_secs(900))));
        assert_eq!(parse_next("done\n`NEXT: stop`\n"), Some(None));
        assert_eq!(parse_next("still building\n**next: 5m.** (waiting on CI)"), Some(Some(Duration::from_secs(300))));
        assert_eq!(parse_next("NEXT: 10s"), Some(Some(MIN_EVERY)));
        assert_eq!(parse_next("NEXT: 3h"), Some(Some(MAX_PACE)));
        assert_eq!(parse_next("complete!\n- NEXT: done"), Some(None));
        assert_eq!(parse_next("no directive at all"), None);
    }

    #[test]
    fn quiet_contract_recognizes_no_change_and_strips_next_line() {
        assert!(is_quiet_ok("NO_CHANGE"));
        assert!(is_quiet_ok("`no_reply`.\nNEXT: 10m"));
        assert!(!is_quiet_ok("CI failed on test_auth\nNEXT: 2m"));
        assert_eq!(strip_next_line("CI failed on test_auth\nNEXT: 2m"), "CI failed on test_auth");
    }
}

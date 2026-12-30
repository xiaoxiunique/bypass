//! `/summary`: one or two lines above the input saying what the agent is
//! doing now and what comes next, kept current while it works.
//!
//! Each summary repeats the agent's last request as it was sent — same
//! model, system prompt, tools, thinking and messages — and appends one
//! question. The whole prefix is then the one the provider just cached, so
//! a summary of a long session is billed mostly at the cache-read price.
//! The answer stays out of the conversation.

use bp_core::Handle;
use bp_llm::Request;
use bp_types::{Message, Usage};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// While a turn runs, at most one summary this often.
const EVERY: Duration = Duration::from_secs(20);
/// Summaries kept for the history view.
const KEEP: usize = 200;

const ASK: &str = "[status request from bp, not from the user; your answer is shown to the user as a status line and is not added to the conversation]
Do not call any tool. In the language the user writes in, answer with at most two short lines, no preamble, no markdown:
line 1: what you are doing right now (or just finished);
line 2: what comes next (or that the work is done, or what you wait on from the user).";

#[derive(Default)]
pub struct Summary {
    pub on: bool,
    pub text: Option<String>,
    pub busy: bool,
    /// Every summary of this session: (when, text), oldest first.
    pub history: Vec<(chrono::DateTime<chrono::Local>, String)>,
    /// Raised with every new text, for redraws.
    pub gen: u64,
    pub calls: u32,
    pub usage: Usage,
    /// What the calls cost at list price (0 when the model has none).
    pub usd: f64,
    last_seq: u64,
    last_start: Option<Instant>,
    cancel: CancellationToken,
}

pub type Shared = Arc<Mutex<Summary>>;

impl Summary {
    pub fn set(&mut self, on: bool) {
        self.on = on;
        if !on {
            self.cancel.cancel();
            self.cancel = CancellationToken::new();
            self.text = None;
            self.busy = false;
            self.last_seq = 0;
            self.gen += 1;
        }
    }

    /// For `/status`: calls and how much of their input the cache served.
    pub fn report(&self) -> Option<String> {
        if self.calls == 0 {
            return None;
        }
        let u = &self.usage;
        let total = u.input + u.cache_read + u.cache_write;
        let hit = (u.cache_read * 100).checked_div(total).unwrap_or(0);
        let usd = if self.usd > 0.0 { format!(" · ~{}", bp_llm::models::dollars(self.usd)) } else { String::new() };
        Some(format!(
            "summary {} calls · input {} cached ({}%) + {} new · output {}{usd}",
            self.calls,
            crate::tui::short_count(u.cache_read),
            hit,
            crate::tui::short_count(u.input + u.cache_write),
            crate::tui::short_count(u.output)
        ))
    }
}

/// Watches the agent's requests and summarizes when one is new: at once
/// when a turn has ended, else at most every `EVERY`.
pub fn spawn(handle: Handle, state: Shared) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(500));
        loop {
            tick.tick().await;
            let Some(sent) = handle.sent.lock().unwrap().clone() else { continue };
            // Nothing said yet: nothing to summarize.
            if !sent.context.iter().any(|m| m.role == bp_types::Role::User) {
                continue;
            }
            let cancel = {
                let mut s = state.lock().unwrap();
                let waiting = handle.is_running() && s.last_start.is_some_and(|t| t.elapsed() < EVERY);
                if !s.on || s.busy || sent.seq == s.last_seq || waiting {
                    continue;
                }
                s.busy = true;
                s.last_seq = sent.seq;
                s.last_start = Some(Instant::now());
                s.cancel.clone()
            };
            let mut msgs = sent.context.to_vec();
            msgs.push(Message::user(ASK));
            let req = Request { system: &sent.system, messages: &msgs, tools: &sent.tools, thinking: sent.thinking, session_id: Some(&sent.session_id), max_tokens: Some(4000) };
            let mut on = |_d: bp_types::Delta| {};
            let r = sent.budget.stream(&sent.client, &sent.model, &req, &cancel, None, &mut on).await;
            let mut s = state.lock().unwrap();
            if cancel.is_cancelled() {
                continue;
            }
            s.busy = false;
            if let Ok(r) = r {
                s.calls += 1;
                s.usage.add(&r.usage);
                s.usd += sent.model.info.price.as_ref().map_or(0.0, |p| p.cost(&r.usage));
                if let Some(t) = clean(&r.message.text()) {
                    if s.history.last().is_none_or(|(_, last)| *last != t) {
                        let now = chrono::Local::now();
                        handle.append_custom(KIND, serde_json::json!({"at": now.to_rfc3339(), "text": t}));
                        s.history.push((now, t.clone()));
                        if s.history.len() > KEEP {
                            s.history.remove(0);
                        }
                    }
                    s.text = Some(t);
                    s.gen += 1;
                }
            }
        }
    })
}

/// The session file's entry kind for a summary.
const KIND: &str = "summary";

/// A resumed session's summaries, oldest first: only the summary lines of
/// the file are parsed. Today's show their time, older ones their date too.
pub fn load(path: &std::path::Path) -> Vec<(chrono::DateTime<chrono::Local>, String)> {
    use std::io::BufRead;
    let Ok(f) = std::fs::File::open(path) else { return Vec::new() };
    let mut out: Vec<(chrono::DateTime<chrono::Local>, String)> = std::io::BufReader::new(f)
        .lines()
        .map_while(Result::ok)
        .filter(|l| l.contains("\"kind\":\"summary\""))
        .filter_map(|l| {
            let v: serde_json::Value = serde_json::from_str(&l).ok()?;
            let text = v["data"]["text"].as_str()?.to_string();
            let at = chrono::DateTime::parse_from_rfc3339(v["data"]["at"].as_str()?).ok()?.with_timezone(&chrono::Local);
            Some((at, text))
        })
        .collect();
    if out.len() > KEEP {
        out.drain(..out.len() - KEEP);
    }
    out
}

/// The first two lines of the answer, list marks and labels dropped.
fn clean(answer: &str) -> Option<String> {
    let lines: Vec<String> = answer
        .lines()
        .map(|l| l.trim().trim_start_matches(['-', '*', '•', '#', '>']).trim())
        .map(|l| l.strip_prefix("line 1:").or_else(|| l.strip_prefix("line 2:")).unwrap_or(l).trim())
        .filter(|l| !l.is_empty())
        .take(2)
        .map(|l| l.chars().take(240).collect())
        .collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summaries_come_back_from_the_session_file() {
        use bp_core::session::{Entry, EntryBody};
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("s.jsonl");
        let entry = |kind: &str, data: serde_json::Value| serde_json::to_string(&Entry { id: "1".into(), parent_id: None, timestamp: "t".into(), body: EntryBody::Custom { kind: kind.into(), data } }).unwrap();
        let now = chrono::Local::now().to_rfc3339();
        let lines = [
            "{\"type\":\"session\"}".to_string(),
            entry("summary", serde_json::json!({"at": "2026-01-02T03:04:05+08:00", "text": "old one"})),
            entry("undo", serde_json::json!({"files": []})),
            entry("summary", serde_json::json!({"at": now, "text": "在改 X\n下一步 Y"})),
        ];
        std::fs::write(&p, lines.join("\n")).unwrap();
        let h = load(&p);
        assert_eq!(h.len(), 2);
        assert_eq!(h[0].1, "old one");
        assert_eq!(h[0].0.to_rfc3339(), chrono::DateTime::parse_from_rfc3339("2026-01-02T03:04:05+08:00").unwrap().with_timezone(&chrono::Local).to_rfc3339());
        assert_eq!(h[1].1, "在改 X\n下一步 Y");
    }

    #[test]
    fn answers_are_cut_to_two_clean_lines() {
        assert_eq!(clean("- 在改 parser\n\n- 下一步跑测试\n- 多余的一行").as_deref(), Some("在改 parser\n下一步跑测试"));
        assert_eq!(clean("line 1: fixing X\nline 2: then Y").as_deref(), Some("fixing X\nthen Y"));
        assert_eq!(clean("  \n"), None);
    }
}

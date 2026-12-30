//! Session titles that follow the conversation. A new session is titled from
//! its first message (`Agent::spawn_title`); after that, every `EVERY` turns
//! while idle, the title is asked for again on the session's last request as
//! sent (the cached prefix plus one question), so it says what the session is
//! about now. A title the user gave (`/rename <title>`) is never replaced.

use bp_core::Handle;
use bp_llm::Request;
use bp_types::{Message, Role};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// User turns between two automatic titles.
const EVERY: usize = 5;

const ASK: &str = "[title request from bp, not from the user; your answer names this conversation in the session list and is not added to it]
Do not call any tool. Give this whole conversation a title that would help find it later: what it is mostly about now, not only how it began. One line, at most 50 characters, in the language the user writes in, no quotes, no preamble.";

#[derive(Default)]
pub struct Titles {
    /// The user named it: never replaced automatically.
    pub by_user: bool,
    /// User turns in the context when it was last titled.
    titled_at: usize,
    busy: bool,
}

pub type Shared = Arc<Mutex<Titles>>;

/// The title state of a resumed session: whether its newest title is the
/// user's, and (so it is not retitled at once) its turns so far.
pub fn load(path: Option<&std::path::Path>, turns: usize) -> Titles {
    let by_user = path
        .and_then(|p| bp_core::session::read(p).ok())
        .and_then(|(_, entries)| {
            entries.iter().rev().find_map(|e| match &e.body {
                bp_core::session::EntryBody::Title { source, .. } => Some(source == "user"),
                _ => None,
            })
        })
        .unwrap_or(false);
    Titles {
        by_user,
        titled_at: turns,
        busy: false,
    }
}

fn user_turns(context: &[Message]) -> usize {
    context
        .iter()
        .filter(|m| m.role == Role::User && !m.synthetic)
        .count()
}

/// The first line of an answer, cut to a title.
fn clean(answer: &str) -> Option<String> {
    let t: String = answer
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())?
        .trim_matches(['"', '“', '”', '「', '」', '#', '*'])
        .trim()
        .chars()
        .take(80)
        .collect();
    (!t.is_empty()).then_some(t)
}

/// Asks the model for a title of the conversation so far, on its cached
/// prefix. `None` when there is nothing to title yet or the call fails.
pub async fn ask(handle: &Handle, cancel: &CancellationToken) -> Option<String> {
    let sent = handle.sent.lock().unwrap().clone()?;
    if user_turns(&sent.context) == 0 {
        return None;
    }
    let mut msgs = sent.context.to_vec();
    msgs.push(Message::user(ASK));
    let req = Request {
        system: &sent.system,
        messages: &msgs,
        tools: &sent.tools,
        thinking: sent.thinking,
        session_id: Some(&sent.session_id),
        max_tokens: Some(2000),
    };
    let mut on = |_d: bp_types::Delta| {};
    let r = sent.budget.stream(&sent.client, &sent.model, &req, cancel, None, &mut on)
        .await
        .ok()?;
    clean(&r.message.text())
}

/// Retitles the session every `EVERY` user turns, once it is idle, unless
/// the user named it.
pub fn spawn(handle: Handle, state: Shared) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        let cancel = CancellationToken::new();
        loop {
            tick.tick().await;
            if handle.is_running() {
                continue;
            }
            let turns = match handle.sent.lock().unwrap().as_ref() {
                Some(s) => user_turns(&s.context),
                None => continue,
            };
            {
                let mut s = state.lock().unwrap();
                // A compaction shortens the context: count from there.
                if turns < s.titled_at {
                    s.titled_at = turns;
                }
                if s.by_user || s.busy || turns < s.titled_at + EVERY {
                    continue;
                }
                s.busy = true;
            }
            let title = ask(&handle, &cancel).await;
            let mut s = state.lock().unwrap();
            s.busy = false;
            s.titled_at = turns;
            if let Some(t) = title.filter(|_| !s.by_user) {
                handle.set_title(&t, "auto");
            }
        }
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn answers_are_cut_to_one_clean_line() {
        assert_eq!(
            super::clean("\n\"amux 里 bp 的快捷键与会话标题\"\nmore").as_deref(),
            Some("amux 里 bp 的快捷键与会话标题")
        );
        assert_eq!(
            super::clean("# Feature index"),
            Some("Feature index".into())
        );
        assert_eq!(super::clean("  \n"), None);
    }

    #[test]
    fn a_resumed_session_knows_whether_the_user_named_it() {
        use bp_core::session::{EntryBody, SessionFile};
        let d = tempfile::tempdir().unwrap();
        let _env = bp_core::session::tests_env::home(d.path());
        let mut f = SessionFile::create(d.path(), None).unwrap();
        f.append(EntryBody::Title {
            title: "auto one".into(),
            source: "auto".into(),
        })
        .unwrap();
        assert!(!super::load(Some(&f.path), 3).by_user);
        f.append(EntryBody::Title {
            title: "mine".into(),
            source: "user".into(),
        })
        .unwrap();
        let t = super::load(Some(&f.path), 3);
        assert!(t.by_user && t.titled_at == 3);
    }
}

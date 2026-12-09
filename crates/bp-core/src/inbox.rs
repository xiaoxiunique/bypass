//! Pending messages: input that arrives while a turn runs (Codex's model).
//!
//! * steer: enters the running turn before its next sampling request, and
//!   preempts a model stream in flight.
//! * queued: runs as its own turn after the current one ends, one at a time.
//! * rejected: steers refused because the turn cannot take them (manual
//!   compaction); sent first when the turn ends.

use bp_types::PendingItem;
use std::collections::VecDeque;
use std::sync::Mutex;
use tokio::sync::watch;

#[derive(Debug, Clone, PartialEq)]
pub struct PendingInput {
    pub client_id: String,
    pub text: String,
    pub images: Vec<(String, String)>,
    /// Extra `client_id`s folded into this input by [`merge`], so every one of
    /// them gets its own `PendingDone` entry in the session file.
    pub merged_ids: Vec<String>,
}

impl PendingInput {
    pub fn new(text: impl Into<String>) -> Self {
        PendingInput {
            client_id: new_client_id(),
            text: text.into(),
            images: Vec::new(),
            merged_ids: Vec::new(),
        }
    }

    fn item(&self) -> PendingItem {
        PendingItem { client_id: self.client_id.clone(), text: self.text.clone() }
    }
}

pub fn new_client_id() -> String {
    format!("{:016x}", rand::random::<u64>())
}

#[derive(Default)]
struct State {
    steers: VecDeque<PendingInput>,
    rejected: VecDeque<PendingInput>,
    queued: VecDeque<PendingInput>,
    accepting_steers: bool,
    running: bool,
}

pub struct Inbox {
    state: Mutex<State>,
    /// Bumped whenever a steer is pushed; the loop watches it to preempt.
    steer_seq: watch::Sender<u64>,
    /// Bumped on every change, for UIs.
    changed: watch::Sender<u64>,
}

impl Default for Inbox {
    fn default() -> Self {
        Inbox {
            state: Mutex::new(State { accepting_steers: true, ..Default::default() }),
            steer_seq: watch::channel(0).0,
            changed: watch::channel(0).0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Snapshot {
    pub steers: Vec<PendingItem>,
    pub rejected: Vec<PendingItem>,
    pub queued: Vec<PendingItem>,
}

impl Inbox {
    fn bump(&self) {
        self.changed.send_modify(|n| *n += 1);
    }

    /// Returns false when the turn cannot take steers right now; the input
    /// then waits in `rejected`.
    pub fn steer(&self, p: PendingInput) -> bool {
        let accepted = {
            let mut s = self.state.lock().unwrap();
            if s.accepting_steers {
                s.steers.push_back(p);
                true
            } else {
                s.rejected.push_back(p);
                false
            }
        };
        if accepted {
            self.steer_seq.send_modify(|n| *n += 1);
        }
        self.bump();
        accepted
    }

    pub fn queue(&self, p: PendingInput) {
        self.state.lock().unwrap().queued.push_back(p);
        self.bump();
    }

    pub fn is_running(&self) -> bool {
        self.state.lock().unwrap().running
    }

    pub fn set_running(&self, on: bool) {
        self.state.lock().unwrap().running = on;
    }

    /// Atomically steer into a running turn. If no turn is running, returns
    /// `Err(p)` without enqueueing so the caller can start a new turn.
    pub fn try_steer(&self, p: PendingInput) -> Result<bool, PendingInput> {
        let accepted = {
            let mut s = self.state.lock().unwrap();
            if !s.running {
                return Err(p);
            }
            if s.accepting_steers {
                s.steers.push_back(p);
                true
            } else {
                s.rejected.push_back(p);
                false
            }
        };
        if accepted {
            self.steer_seq.send_modify(|n| *n += 1);
        }
        self.bump();
        Ok(accepted)
    }

    /// Atomically queue for the next turn while one is running. If idle,
    /// returns `Err(p)` without enqueueing so the caller can start a turn.
    pub fn try_queue(&self, p: PendingInput) -> Result<(), PendingInput> {
        {
            let mut s = self.state.lock().unwrap();
            if !s.running {
                return Err(p);
            }
            s.queued.push_back(p);
        }
        self.bump();
        Ok(())
    }

    /// Atomically take the next turn's input or mark the agent idle (`running = false`).
    pub fn next_turn_input_or_idle(&self) -> Option<PendingInput> {
        let out = {
            let mut s = self.state.lock().unwrap();
            let next = if !s.rejected.is_empty() || !s.steers.is_empty() {
                let mut items: Vec<_> = s.rejected.drain(..).collect();
                items.extend(s.steers.drain(..));
                Some(merge(items))
            } else {
                s.queued.pop_front()
            };
            if next.is_none() {
                s.running = false;
            }
            next
        };
        if out.is_some() {
            self.bump();
        }
        out
    }

    pub fn set_accepting_steers(&self, on: bool) {
        self.state.lock().unwrap().accepting_steers = on;
    }

    pub fn has_steers(&self) -> bool {
        !self.state.lock().unwrap().steers.is_empty()
    }

    pub fn drain_steers(&self) -> Vec<PendingInput> {
        let out: Vec<_> = self.state.lock().unwrap().steers.drain(..).collect();
        if !out.is_empty() {
            self.bump();
        }
        out
    }

    /// Next input to run as its own turn: rejected steers, then steers that
    /// arrived after the turn had already decided to end (both merged into
    /// one message), then queued items one at a time.
    pub fn next_turn_input(&self) -> Option<PendingInput> {
        let out = {
            let mut s = self.state.lock().unwrap();
            if !s.rejected.is_empty() || !s.steers.is_empty() {
                let mut items: Vec<_> = s.rejected.drain(..).collect();
                items.extend(s.steers.drain(..));
                Some(merge(items))
            } else {
                s.queued.pop_front()
            }
        };
        if out.is_some() {
            self.bump();
        }
        out
    }

    /// Pull the newest queued (else rejected) item back for editing.
    pub fn pop_last(&self) -> Option<PendingInput> {
        let out = {
            let mut s = self.state.lock().unwrap();
            s.queued.pop_back().or_else(|| s.rejected.pop_back())
        };
        if out.is_some() {
            self.bump();
        }
        out
    }

    pub fn remove(&self, client_id: &str) -> Option<PendingInput> {
        let out = {
            let mut guard = self.state.lock().unwrap();
            let s = &mut *guard;
            let mut found = None;
            for q in [&mut s.steers, &mut s.rejected, &mut s.queued] {
                if let Some(i) = q.iter().position(|p| p.client_id == client_id) {
                    found = q.remove(i);
                    break;
                }
            }
            found
        };
        if out.is_some() {
            self.bump();
        }
        out
    }

    /// Everything pending, in delivery order, emptied: rejected, steers,
    /// queued. Used when a turn is interrupted.
    pub fn take_all(&self) -> Vec<PendingInput> {
        let out: Vec<_> = {
            let mut s = self.state.lock().unwrap();
            let mut v: Vec<_> = s.rejected.drain(..).collect();
            v.extend(s.steers.drain(..));
            v.extend(s.queued.drain(..));
            v
        };
        if !out.is_empty() {
            self.bump();
        }
        out
    }

    /// Only the steers, emptied (Esc with pending steers: send them now).
    pub fn take_steers(&self) -> Vec<PendingInput> {
        self.drain_steers()
    }

    pub fn snapshot(&self) -> Snapshot {
        let s = self.state.lock().unwrap();
        Snapshot {
            steers: s.steers.iter().map(PendingInput::item).collect(),
            rejected: s.rejected.iter().map(PendingInput::item).collect(),
            queued: s.queued.iter().map(PendingInput::item).collect(),
        }
    }

    pub fn subscribe_steers(&self) -> watch::Receiver<u64> {
        self.steer_seq.subscribe()
    }

    pub fn subscribe_changes(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }
}

/// Several inputs as one message, in order, separated by blank lines.
pub fn merge(items: Vec<PendingInput>) -> PendingInput {
    let mut it = items.into_iter();
    let mut first = it.next().unwrap_or_else(|| PendingInput::new(""));
    for mut p in it {
        let offset = first.images.len();
        for n in (1..=p.images.len()).rev() {
            p.text = p.text.replace(&format!("[Image #{n}]"), &format!("[Image #{}]", offset + n));
        }
        if !first.text.is_empty() && !p.text.is_empty() {
            first.text.push_str("\n\n");
        }
        first.text.push_str(&p.text);
        first.images.extend(p.images);
        first.merged_ids.push(p.client_id);
        first.merged_ids.extend(p.merged_ids);
    }
    first
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steer_rejected_when_not_accepting_then_merged_first() {
        let ib = Inbox::default();
        ib.queue(PendingInput::new("q1"));
        ib.set_accepting_steers(false);
        assert!(!ib.steer(PendingInput::new("r1")));
        assert!(!ib.steer(PendingInput::new("r2")));
        assert_eq!(ib.next_turn_input().unwrap().text, "r1\n\nr2");
        assert_eq!(ib.next_turn_input().unwrap().text, "q1");
        assert!(ib.next_turn_input().is_none());
    }

    #[test]
    fn a_steer_left_after_the_turn_ends_starts_the_next_one() {
        let ib = Inbox::default();
        ib.queue(PendingInput::new("q"));
        ib.steer(PendingInput::new("late"));
        assert_eq!(ib.next_turn_input().unwrap().text, "late");
        assert_eq!(ib.next_turn_input().unwrap().text, "q");
    }

    #[test]
    fn steer_bumps_the_watch() {
        let ib = Inbox::default();
        let rx = ib.subscribe_steers();
        ib.steer(PendingInput::new("s"));
        assert!(rx.has_changed().unwrap());
        assert!(ib.has_steers());
        assert_eq!(ib.drain_steers().len(), 1);
        assert!(!ib.has_steers());
    }

    #[test]
    fn pop_last_is_lifo_over_queued_then_rejected() {
        let ib = Inbox::default();
        ib.set_accepting_steers(false);
        ib.steer(PendingInput::new("r"));
        ib.queue(PendingInput::new("a"));
        ib.queue(PendingInput::new("b"));
        assert_eq!(ib.pop_last().unwrap().text, "b");
        assert_eq!(ib.pop_last().unwrap().text, "a");
        assert_eq!(ib.pop_last().unwrap().text, "r");
    }

    #[test]
    fn merging_inputs_renumbers_their_images() {
        let mut a = PendingInput::new("first [Image #1]");
        a.images.push(("a.png".into(), "image/png".into()));
        let mut b = PendingInput::new("second [Image #1] [Image #2]");
        b.images.push(("b.png".into(), "image/png".into()));
        b.images.push(("c.png".into(), "image/png".into()));
        let merged = merge(vec![a, b]);
        assert_eq!(merged.text, "first [Image #1]\n\nsecond [Image #2] [Image #3]");
        assert_eq!(merged.images.len(), 3);
    }

    #[test]
    fn take_all_keeps_delivery_order() {
        let ib = Inbox::default();
        ib.queue(PendingInput::new("q"));
        ib.steer(PendingInput::new("s"));
        ib.set_accepting_steers(false);
        ib.steer(PendingInput::new("r"));
        let v: Vec<_> = ib.take_all().into_iter().map(|p| p.text).collect();
        assert_eq!(v, ["r", "s", "q"]);
    }
}

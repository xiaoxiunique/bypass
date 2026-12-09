//! `/side` (or `/btw`): a side conversation, as Codex's `/side` has it. A
//! fork of the session as its last request left it, past a boundary that
//! makes that history reference only, with the session's tools (bar the
//! main conversation's own: subagents, the task list, questions, schedules); it has its own transcript
//! the screen switches to (Cmd+;, or Ctrl+; off macOS), while the main
//! conversation goes on.
//! Several questions can follow one another; nothing is kept, and Ctrl+C
//! closes it.

use super::app::{side_key_label, summarize, Entry, Item, ToolStatus};
use bp_core::{Agent, PendingInput};
use bp_types::{AgentEvent, Delta, Usage};
use serde_json::Value;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

pub struct SideChat {
    pub items: Vec<Entry>,
    pub handle: bp_core::Handle,
    /// The screen shows this conversation, not the main one.
    pub viewing: bool,
    /// A question is being answered.
    pub busy: bool,
    questions: mpsc::UnboundedSender<String>,
    events: Arc<Mutex<Vec<AgentEvent>>>,
    /// What the current answer used, for the note under it.
    used: Usage,
    usd: Option<f64>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl SideChat {
    /// Starts the side conversation's agent; `next_id` numbers its items.
    pub fn start(mut agent: Agent, next_id: &mut u64) -> Self {
        let handle = agent.handle();
        let events: Arc<Mutex<Vec<AgentEvent>>> = Arc::default();
        let mut sub = handle.subscribe();
        let sink = events.clone();
        let forward = tokio::spawn(async move {
            loop {
                match sub.recv().await {
                    Ok(ev) => sink.lock().unwrap().push(ev),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => return,
                }
            }
        });
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let run = tokio::spawn(async move {
            while let Some(q) = rx.recv().await {
                agent.run_until_idle(PendingInput::new(q)).await;
            }
        });
        let mut s = SideChat {
            items: Vec::new(),
            handle,
            viewing: true,
            busy: false,
            questions: tx,
            events,
            used: Usage::default(),
            usd: None,
            tasks: vec![forward, run],
        };
        s.push(
            next_id,
            Item::Notice(
                format!("Side conversation: questions about this session, answered on its context with its tools (it changes files only when asked to here). The main conversation goes on meanwhile; nothing here is kept.\nEsc or {} goes back to the main one (side returns here) · Esc stops an answer · Ctrl+C closes it", side_key_label()),
            ),
        );
        s
    }

    pub fn ask(&mut self, question: String) {
        self.busy = true;
        self.used = Usage::default();
        self.usd = None;
        let _ = self.questions.send(question);
    }

    fn push(&mut self, next_id: &mut u64, item: Item) {
        *next_id += 1;
        self.items.push(Entry {
            id: *next_id,
            item,
            version: 0,
        });
    }

    fn open(&mut self) -> Option<&mut Entry> {
        self.items
            .iter_mut()
            .rev()
            .find(|e| matches!(e.item, Item::Assistant { done: false, .. }))
    }

    /// Folds in what the side agent did since the last call; true when the
    /// transcript changed.
    pub fn drain(&mut self, next_id: &mut u64, cwd: &str, prices: &bp_llm::Registry) -> bool {
        let events: Vec<AgentEvent> = std::mem::take(&mut *self.events.lock().unwrap());
        let changed = !events.is_empty();
        for ev in events {
            match ev {
                AgentEvent::UserMessage { text, images, .. } => {
                    self.push(next_id, Item::User { text, images })
                }
                AgentEvent::MessageStart { .. } => {
                    // A retried request starts over.
                    if let Some(pos) = self
                        .items
                        .iter()
                        .rposition(|e| matches!(e.item, Item::Assistant { done: false, .. }))
                    {
                        self.items.remove(pos);
                    }
                    self.push(
                        next_id,
                        Item::Assistant {
                            text: String::new(),
                            thinking: String::new(),
                            done: false,
                        },
                    );
                }
                AgentEvent::MessageUpdate { delta } => {
                    if let Some(e) = self.open() {
                        if let Item::Assistant { text, thinking, .. } = &mut e.item {
                            match delta {
                                Delta::Text { text: t } => text.push_str(&t),
                                Delta::Thinking { text: t } => thinking.push_str(&t),
                                Delta::ToolCall { .. } => {}
                            }
                        }
                        e.version += 1;
                    }
                }
                AgentEvent::MessageEnd { message } => {
                    if let Some(u) = &message.meta.usage {
                        self.used.add(u);
                        if let Some(p) = message
                            .meta
                            .model
                            .as_deref()
                            .and_then(|m| prices.resolve(m).0.price)
                        {
                            *self.usd.get_or_insert(0.0) += p.cost(u);
                        }
                    }
                    let final_text = message.text();
                    let final_thinking: String = message
                        .parts
                        .iter()
                        .filter_map(|p| {
                            if let bp_types::Part::Thinking { text, .. } = p {
                                Some(text.as_str())
                            } else {
                                None
                            }
                        })
                        .collect::<Vec<_>>()
                        .join("\n\n");
                    if let Some(pos) = self
                        .items
                        .iter()
                        .rposition(|e| matches!(e.item, Item::Assistant { done: false, .. }))
                    {
                        if final_text.trim().is_empty() && final_thinking.trim().is_empty() {
                            self.items.remove(pos);
                        } else if let Item::Assistant {
                            text,
                            thinking,
                            done,
                        } = &mut self.items[pos].item
                        {
                            *text = final_text;
                            if !final_thinking.trim().is_empty() {
                                *thinking = final_thinking;
                            }
                            *done = true;
                            self.items[pos].version += 1;
                        }
                    }
                }
                AgentEvent::ToolExecutionStart { id, name, args } => {
                    let summary = summarize(&name, &args).replace(&format!("{cwd}/"), "");
                    let command = args
                        .get("command")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    self.push(
                        next_id,
                        Item::Tool {
                            id,
                            name,
                            summary,
                            command,
                            path: String::new(),
                            status: ToolStatus::Running,
                            output: String::new(),
                            diff: Value::Null,
                        },
                    );
                }
                AgentEvent::ToolExecutionEnd {
                    id,
                    output,
                    is_error,
                    ..
                } => {
                    if let Some(e) = self
                        .items
                        .iter_mut()
                        .rev()
                        .find(|e| matches!(&e.item, Item::Tool { id: i, .. } if *i == id))
                    {
                        if let Item::Tool {
                            status, output: o, ..
                        } = &mut e.item
                        {
                            *status = if is_error {
                                ToolStatus::Error
                            } else {
                                ToolStatus::Ok
                            };
                            *o = output;
                        }
                        e.version += 1;
                    }
                }
                AgentEvent::Error { message } => self.push(next_id, Item::Error(message)),
                AgentEvent::TurnEnd { .. } => {
                    self.busy = false;
                    let u = self.used;
                    let note =
                        crate::side::cost_note(u.input + u.cache_write, u.cache_read, self.usd);
                    if !note.is_empty() {
                        self.push(next_id, Item::Notice(format!("(side: {note})")));
                    }
                }
                _ => {}
            }
        }
        changed
    }
}

impl Drop for SideChat {
    fn drop(&mut self) {
        self.handle.abort();
        for t in &self.tasks {
            t.abort();
        }
    }
}

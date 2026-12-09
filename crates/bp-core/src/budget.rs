//! Hard USD budget guardrail (`--max-cost` / `/budget`). Plugs into the
//! agent loop via [`Hooks`] so no new model request fires once spend reaches
//! the configured cap.

use crate::agent::Handle;
use crate::hooks::{Hooks, LoopState, TurnDecision, TurnRequest};
use async_trait::async_trait;
use bp_llm::models::Price;
use bp_types::{AgentEvent, Message, Role};
use std::sync::{Mutex, OnceLock};

#[derive(Debug, Clone, Default)]
pub struct BudgetSnapshot {
    pub limit_usd: Option<f64>,
    pub spent_usd: f64,
    pub requests: u32,
    pub unpriced_requests: u32,
    pub exceeded: bool,
}

struct State {
    limit_usd: Option<f64>,
    spent_usd: f64,
    requests: u32,
    unpriced_requests: u32,
    current_price: Option<Price>,
    tripped: bool,
}

pub struct Budget {
    state: Mutex<State>,
    handle: OnceLock<Handle>,
}

impl Budget {
    pub fn new(limit_usd: Option<f64>) -> Self {
        let limit_usd = limit_usd.filter(|v| v.is_finite() && *v > 0.0);
        Budget {
            state: Mutex::new(State {
                limit_usd,
                spent_usd: 0.0,
                requests: 0,
                unpriced_requests: 0,
                current_price: None,
                tripped: false,
            }),
            handle: OnceLock::new(),
        }
    }

    pub fn attach(&self, handle: Handle) {
        let _ = self.handle.set(handle);
    }

    /// Update or clear the USD cap at runtime (`/budget <usd|off>`).
    pub fn set_limit(&self, limit_usd: Option<f64>) {
        let mut s = self.state.lock().unwrap();
        s.limit_usd = limit_usd.filter(|v| v.is_finite() && *v > 0.0);
        s.tripped = s.limit_usd.is_some_and(|cap| s.spent_usd >= cap);
    }

    pub fn snapshot(&self) -> BudgetSnapshot {
        let s = self.state.lock().unwrap();
        BudgetSnapshot {
            limit_usd: s.limit_usd,
            spent_usd: s.spent_usd,
            requests: s.requests,
            unpriced_requests: s.unpriced_requests,
            exceeded: s.limit_usd.is_some_and(|cap| s.spent_usd >= cap),
        }
    }

    pub fn exceeded(&self) -> bool {
        let s = self.state.lock().unwrap();
        s.limit_usd.is_some_and(|cap| s.spent_usd >= cap)
    }

    fn trip_if_exceeded(&self) -> bool {
        let notice = {
            let mut s = self.state.lock().unwrap();
            let Some(cap) = s.limit_usd else { return false };
            if s.spent_usd < cap {
                return false;
            }
            if s.tripped {
                None
            } else {
                s.tripped = true;
                Some(format!(
                    "Budget cap reached: spent ${:.4} of ${:.2} limit. Stopping further model requests (raise with `/budget <usd>` or `/budget off`).",
                    s.spent_usd, cap
                ))
            }
        };
        if let Some(h) = self.handle.get() {
            if let Some(message) = notice {
                let _ = h.events.send(AgentEvent::Notice { message });
            }
            // Always abort even when already tripped, so subsequent turns
            // (new cancel token) cannot bypass the budget cap.
            h.abort();
        }
        true
    }
}

#[async_trait]
impl Hooks for Budget {
    async fn prepare_request(&self, req: &mut TurnRequest, _history: &[Message]) {
        {
            let mut s = self.state.lock().unwrap();
            s.current_price = req.model.info.price.clone();
        }
        if self.trip_if_exceeded() {
            // Abort was triggered; clear tools as extra belt-and-suspenders.
            req.tools.clear();
        }
    }

    async fn finish_step(&self, _st: &LoopState<'_>) -> TurnDecision {
        if self.trip_if_exceeded() {
            TurnDecision::End
        } else {
            TurnDecision::Default
        }
    }

    fn on_event(&self, ev: &AgentEvent) {
        if let AgentEvent::MessageEnd { message } = ev {
            if message.role != Role::Assistant {
                return;
            }
            let Some(u) = message.meta.usage else { return };
            let should_trip = {
                let mut s = self.state.lock().unwrap();
                s.requests += 1;
                if let Some(p) = &s.current_price {
                    s.spent_usd += p.cost(&u);
                } else {
                    s.unpriced_requests += 1;
                }
                s.limit_usd.is_some_and(|cap| s.spent_usd >= cap)
            };
            if should_trip {
                self.trip_if_exceeded();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bp_llm::models::Price;
    use bp_types::Usage;

    fn assistant_with_usage(input: u64, output: u64) -> Message {
        let mut m = Message::assistant(vec![bp_types::Part::Text { text: "ok".into() }]);
        m.meta.usage = Some(Usage { input, output, cache_read: 0, cache_write: 0, reasoning: 0 });
        m
    }

    #[test]
    fn budget_tracks_spend_and_trips_at_cap() {
        let b = Budget::new(Some(0.05));
        let h = Handle::detached();
        let mut rx = h.subscribe();
        b.attach(h);
        b.state.lock().unwrap().current_price = Some(Price {
            input: 10.0,
            output: 30.0,
            cache_read: Some(1.0),
            cache_write: None,
            above: None,
            long: None,
        });
        // 1,000 input ($0.01) + 1,000 output ($0.03) = $0.04 < $0.05
        b.on_event(&AgentEvent::MessageEnd { message: assistant_with_usage(1_000, 1_000) });
        assert!(!b.exceeded());
        assert!((b.snapshot().spent_usd - 0.04).abs() < 1e-9);

        // Another 1,000 output ($0.03) → $0.07 >= $0.05
        b.on_event(&AgentEvent::MessageEnd { message: assistant_with_usage(0, 1_000) });
        assert!(b.exceeded());
        let ev = rx.try_recv().expect("notice emitted");
        assert!(matches!(ev, AgentEvent::Notice { message } if message.contains("Budget cap reached")));

        // Raising the cap clears exceeded.
        b.set_limit(Some(1.0));
        assert!(!b.exceeded());
    }

    #[test]
    fn budget_ignores_non_positive_or_nan_limits() {
        assert_eq!(Budget::new(Some(0.0)).snapshot().limit_usd, None);
        assert_eq!(Budget::new(Some(-2.0)).snapshot().limit_usd, None);
        assert_eq!(Budget::new(Some(f64::NAN)).snapshot().limit_usd, None);
    }
}

//! One ledger per run, shared by the parent, side calls and children.
//! Charge at the model boundary, not on MessageEnd: one hook can serve
//! concurrent models with different prices, and side calls emit no such event.

use crate::hooks::{Hooks, ToolCallView, ToolGate};
use async_trait::async_trait;
use bp_llm::{models::Price, LlmError, Model, Request, Response};
use bp_types::Usage;
use serde::{Deserialize, Serialize};
use std::sync::{Mutex, OnceLock};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BudgetSnapshot {
    pub limit_usd: Option<f64>,
    pub spent_usd: f64,
    pub requests: u32,
    pub unpriced_requests: u32,
    pub exceeded: bool,
    pub usage: Usage,
}

#[derive(Default)]
struct State {
    totals: BudgetSnapshot,
    stop: CancellationToken,
}

#[derive(Default)]
pub struct Budget {
    state: Mutex<State>,
    on_limit: OnceLock<Box<dyn Fn(String) + Send + Sync>>,
}

impl std::fmt::Debug for Budget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.snapshot().fmt(f)
    }
}

impl State {
    /// Only the first crossing sends a notice and cancels in-flight peers.
    fn update_limit(&mut self) -> Option<String> {
        let s = &mut self.totals;
        let reached = s.limit_usd.is_some_and(|cap| s.spent_usd >= cap || s.unpriced_requests > 0);
        if reached == s.exceeded { return None; }
        s.exceeded = reached;
        if !reached {
            self.stop = CancellationToken::new();
            return None;
        }
        self.stop.cancel();
        Some(if s.unpriced_requests > 0 {
            "Budget cannot be enforced: missing price or usage. Check models.toml or use `/budget off`.".into()
        } else {
            format!("Budget cap reached: spent ${:.4} of ${:.2} limit. Stopping model requests (raise with `/budget <usd>` or `/budget off`).", s.spent_usd, s.limit_usd.unwrap())
        })
    }
}

impl Budget {
    pub fn new(limit_usd: Option<f64>) -> Self {
        let budget = Self::default();
        budget.set_limit(limit_usd);
        budget
    }

    pub fn on_limit(&self, f: impl Fn(String) + Send + Sync + 'static) {
        let _ = self.on_limit.set(Box::new(f));
    }

    fn notify(&self, notice: Option<String>) {
        if let (Some(message), Some(f)) = (notice, self.on_limit.get()) { f(message); }
    }

    pub fn set_limit(&self, limit: Option<f64>) {
        let mut state = self.state.lock().unwrap();
        state.totals.limit_usd = limit.filter(|v| v.is_finite() && *v > 0.0);
        let notice = state.update_limit();
        drop(state);
        self.notify(notice);
    }

    pub fn snapshot(&self) -> BudgetSnapshot {
        self.state.lock().unwrap().totals.clone()
    }

    pub fn exceeded(&self) -> bool {
        self.state.lock().unwrap().totals.exceeded
    }

    pub fn stop_token(&self) -> CancellationToken {
        self.state.lock().unwrap().stop.clone()
    }

    pub fn charge(&self, price: Option<&Price>, usage: Usage) {
        self.charge_estimate(price.map(|p| p.cost(&usage)), usage);
    }

    /// A peer can use a different provider and price catalog. Account
    /// for its estimate when an ask_session result reaches the caller.
    pub fn charge_estimate(&self, usd: Option<f64>, usage: Usage) {
        let mut state = self.state.lock().unwrap();
        let s = &mut state.totals;
        s.requests += 1;
        s.usage.add(&usage);
        match usd {
            Some(usd) if usd.is_finite() && usd >= 0.0 && usage != Usage::default() => s.spent_usd += usd,
            _ => s.unpriced_requests += 1,
        }
        let notice = state.update_limit();
        drop(state);
        self.notify(notice);
    }

    /// Cap-aware streaming for all three protocols. The provider's request
    /// is unchanged. Charges are estimates, not reservations for peers.
    pub async fn stream(
        &self,
        client: &reqwest::Client,
        model: &Model,
        req: &Request<'_>,
        cancel: &CancellationToken,
        preempt: Option<&CancellationToken>,
        on: &mut (dyn FnMut(bp_types::Delta) + Send),
    ) -> Result<Response, LlmError> {
        let stop = self.stop_token();
        let response = tokio::select! {
            biased;
            _ = stop.cancelled() => return Err(LlmError::Aborted),
            r = bp_llm::stream(client, model, req, cancel, preempt, on) => r?,
        };
        self.charge(model.info.price.as_ref(), response.usage);
        Ok(response)
    }
}

#[async_trait]
impl Hooks for Budget {
    async fn before_tool(&self, _: &ToolCallView<'_>) -> ToolGate {
        if self.exceeded() { ToolGate::Block("Budget exhausted".into()) } else { ToolGate::Allow }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn price(input: f64) -> Price {
        Price { input, output: 30.0, cache_read: Some(1.0), cache_write: None, above: None, long: None }
    }

    #[test]
    fn budget_tracks_spend_and_trips_at_cap() {
        let b = Budget::new(Some(0.05));
        let (tx, rx) = std::sync::mpsc::channel();
        b.on_limit(move |m| tx.send(m).unwrap());
        let stop = b.stop_token();
        b.charge(Some(&price(10.)), Usage { input: 1000, output: 1000, ..Default::default() });
        assert!(!b.exceeded());
        assert!((b.snapshot().spent_usd - 0.04).abs() < 1e-9);
        b.charge(Some(&price(30.)), Usage { input: 1000, ..Default::default() });
        assert!(b.exceeded() && stop.is_cancelled());
        assert!(rx.try_recv().unwrap().contains("Budget cap reached"));
        assert!((b.snapshot().spent_usd - 0.07).abs() < 1e-9);
        assert_eq!(b.snapshot().usage.input, 2000);
        b.set_limit(Some(1.0));
        assert!(!b.exceeded() && !b.stop_token().is_cancelled());
        b.set_limit(Some(0.01));
        assert!(b.exceeded());
        assert!(rx.try_recv().is_ok());
    }

    #[test]
    fn missing_prices_only_block_capped_runs() {
        let b = Budget::default();
        b.charge(None, Usage { input: 1, ..Default::default() });
        assert_eq!(b.snapshot().unpriced_requests, 1);
        assert!(!b.exceeded());
        b.set_limit(Some(2.0));
        assert!(b.exceeded());
        b.set_limit(None);
        assert!(!b.exceeded());
    }

    #[test]
    fn budget_ignores_non_positive_or_nan_limits() {
        assert_eq!(Budget::new(Some(0.0)).snapshot().limit_usd, None);
        assert_eq!(Budget::new(Some(-2.0)).snapshot().limit_usd, None);
        assert_eq!(Budget::new(Some(f64::NAN)).snapshot().limit_usd, None);
    }
}

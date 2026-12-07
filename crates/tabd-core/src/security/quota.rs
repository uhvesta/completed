//! Per-backend sliding 1-hour request quota, UTC-day token cap, and billing multiplier tracking.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::clock::Clock;
use crate::config::PricingConfig;
use crate::types::TokenUsage;

const ONE_HOUR_MS: u64 = 3_600_000;
const ONE_DAY_MS: u64 = 86_400_000;

/// Configured per-backend quota limits (`None` means unlimited for that dimension).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaLimits {
    pub requests_per_hour: Option<u32>,
    pub tokens_per_day: Option<u64>,
}

/// Current quota consumption snapshot for a backend.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaSnapshot {
    pub backend_id: String,
    pub requests_last_hour: u32,
    pub requests_per_hour_limit: Option<u32>,
    pub tokens_today: u64,
    pub tokens_per_day_limit: Option<u64>,
    pub billing_units_today: f64,
    pub provider_cost_units_today: f64,
    #[serde(default)]
    pub session_cost_usd: f64,
    #[serde(default)]
    pub session_cache_savings_usd: f64,
    #[serde(default)]
    pub daily_cost_usd: f64,
    #[serde(default)]
    pub session_input_tokens: u64,
    #[serde(default)]
    pub session_cached_input_tokens: u64,
    #[serde(default)]
    pub session_cache_write_tokens: u64,
    #[serde(default)]
    pub session_output_tokens: u64,
    pub utc_day_index: u64,
    pub cache_only: bool,
}

/// Which quota limit was exhausted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum QuotaLimitKind {
    RequestsPerHour,
    TokensPerDay,
}

/// Error returned when a backend exceeds its configured request or token cap.
#[derive(Debug, Error, Clone, PartialEq)]
#[error("quota exceeded for backend '{backend_id}' ({kind:?})")]
pub struct QuotaExceeded {
    pub backend_id: String,
    pub kind: QuotaLimitKind,
    pub snapshot: QuotaSnapshot,
}

#[derive(Debug, Default)]
struct BackendQuotaState {
    limits: QuotaLimits,
    request_timestamps_ms: VecDeque<u64>,
    utc_day_index: u64,
    tokens_today: u64,
    billing_units_today: f64,
    provider_cost_units_today: f64,
    session_cost_usd: f64,
    session_cache_savings_usd: f64,
    daily_cost_usd: f64,
    session_input_tokens: u64,
    session_cached_input_tokens: u64,
    session_cache_write_tokens: u64,
    session_output_tokens: u64,
}

impl BackendQuotaState {
    fn refresh_windows(&mut self, now_ms: u64) {
        let cutoff = now_ms.saturating_sub(ONE_HOUR_MS);
        while let Some(&ts) = self.request_timestamps_ms.front() {
            if ts <= cutoff {
                self.request_timestamps_ms.pop_front();
            } else {
                break;
            }
        }

        let current_day = now_ms / ONE_DAY_MS;
        if self.utc_day_index != current_day {
            self.utc_day_index = current_day;
            self.tokens_today = 0;
            self.billing_units_today = 0.0;
            self.provider_cost_units_today = 0.0;
            self.daily_cost_usd = 0.0;
        }
    }

    fn to_snapshot(&self, backend_id: &str) -> QuotaSnapshot {
        let requests_last_hour = self.request_timestamps_ms.len() as u32;
        let hit_req = self
            .limits
            .requests_per_hour
            .is_some_and(|limit| requests_last_hour >= limit);
        let hit_tok = self
            .limits
            .tokens_per_day
            .is_some_and(|limit| self.tokens_today >= limit);

        QuotaSnapshot {
            backend_id: backend_id.to_owned(),
            requests_last_hour,
            requests_per_hour_limit: self.limits.requests_per_hour,
            tokens_today: self.tokens_today,
            tokens_per_day_limit: self.limits.tokens_per_day,
            billing_units_today: self.billing_units_today,
            provider_cost_units_today: self.provider_cost_units_today,
            session_cost_usd: self.session_cost_usd,
            session_cache_savings_usd: self.session_cache_savings_usd,
            daily_cost_usd: self.daily_cost_usd,
            session_input_tokens: self.session_input_tokens,
            session_cached_input_tokens: self.session_cached_input_tokens,
            session_cache_write_tokens: self.session_cache_write_tokens,
            session_output_tokens: self.session_output_tokens,
            utc_day_index: self.utc_day_index,
            cache_only: hit_req || hit_tok,
        }
    }
}

/// Thread-safe per-backend quota tracker enforcing sliding 1h requests and UTC-day token limits.
pub struct QuotaTracker {
    clock: Arc<dyn Clock>,
    backends: Mutex<HashMap<String, BackendQuotaState>>,
}

impl QuotaTracker {
    /// Creates a new `QuotaTracker` driven by `clock`.
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            clock,
            backends: Mutex::new(HashMap::new()),
        }
    }

    /// Registers or updates quota limits for `backend_id`.
    pub fn configure_backend(&self, backend_id: &str, limits: QuotaLimits) {
        let now_ms = self.clock.now_ms();
        let mut guard = self.backends.lock().expect("quota mutex poisoned");
        let state = guard.entry(backend_id.to_owned()).or_insert_with(|| {
            BackendQuotaState {
                utc_day_index: now_ms / ONE_DAY_MS,
                ..Default::default()
            }
        });
        state.limits = limits;
    }

    /// Checks whether `backend_id` has remaining request and token budget.
    #[allow(clippy::result_large_err)]
    pub fn check_budget(&self, backend_id: &str) -> Result<QuotaSnapshot, QuotaExceeded> {
        let now_ms = self.clock.now_ms();
        let mut guard = self.backends.lock().expect("quota mutex poisoned");
        let state = guard.entry(backend_id.to_owned()).or_insert_with(|| {
            BackendQuotaState {
                utc_day_index: now_ms / ONE_DAY_MS,
                ..Default::default()
            }
        });
        state.refresh_windows(now_ms);
        let snapshot = state.to_snapshot(backend_id);

        if let Some(limit) = state.limits.requests_per_hour {
            if snapshot.requests_last_hour >= limit {
                return Err(QuotaExceeded {
                    backend_id: backend_id.to_owned(),
                    kind: QuotaLimitKind::RequestsPerHour,
                    snapshot,
                });
            }
        }
        if let Some(limit) = state.limits.tokens_per_day {
            if snapshot.tokens_today >= limit {
                return Err(QuotaExceeded {
                    backend_id: backend_id.to_owned(),
                    kind: QuotaLimitKind::TokensPerDay,
                    snapshot,
                });
            }
        }

        Ok(snapshot)
    }

    /// Records a completed or attempted backend request and its token/billing usage.
    pub fn record_usage(&self, backend_id: &str, usage: &TokenUsage) {
        self.record_usage_with_pricing(backend_id, usage, &PricingConfig::default());
    }

    /// Records a completed or attempted backend request along with USD cost calculated from `pricing`.
    pub fn record_usage_with_pricing(
        &self,
        backend_id: &str,
        usage: &TokenUsage,
        pricing: &PricingConfig,
    ) {
        let now_ms = self.clock.now_ms();
        let breakdown = pricing.compute_cost(usage);
        let mut guard = self.backends.lock().expect("quota mutex poisoned");
        let state = guard.entry(backend_id.to_owned()).or_insert_with(|| {
            BackendQuotaState {
                utc_day_index: now_ms / ONE_DAY_MS,
                ..Default::default()
            }
        });
        state.refresh_windows(now_ms);
        state.request_timestamps_ms.push_back(now_ms);
        state.tokens_today = state
            .tokens_today
            .saturating_add(usage.input_tokens)
            .saturating_add(usage.output_tokens);
        state.session_input_tokens = state
            .session_input_tokens
            .saturating_add(usage.input_tokens);
        state.session_cached_input_tokens = state
            .session_cached_input_tokens
            .saturating_add(usage.cached_input_tokens);
        state.session_cache_write_tokens = state
            .session_cache_write_tokens
            .saturating_add(usage.cache_write_tokens);
        state.session_output_tokens = state
            .session_output_tokens
            .saturating_add(usage.output_tokens);
        state.session_cost_usd += breakdown.total_usd;
        state.session_cache_savings_usd += breakdown.cache_savings_usd;
        state.daily_cost_usd += breakdown.total_usd;
        if let Some(mult) = usage.billing_multiplier {
            state.billing_units_today += mult;
        }
        if let Some(cost) = usage.provider_cost_units {
            state.provider_cost_units_today += cost;
        }
    }

    /// Returns the current [`QuotaSnapshot`] for `backend_id` after pruning expired windows.
    pub fn snapshot(&self, backend_id: &str) -> QuotaSnapshot {
        let now_ms = self.clock.now_ms();
        let mut guard = self.backends.lock().expect("quota mutex poisoned");
        let state = guard.entry(backend_id.to_owned()).or_insert_with(|| {
            BackendQuotaState {
                utc_day_index: now_ms / ONE_DAY_MS,
                ..Default::default()
            }
        });
        state.refresh_windows(now_ms);
        state.to_snapshot(backend_id)
    }

    /// Returns [`QuotaSnapshot`]s for all backends recorded by this tracker.
    pub fn all_snapshots(&self) -> Vec<QuotaSnapshot> {
        let now_ms = self.clock.now_ms();
        let mut guard = self.backends.lock().expect("quota mutex poisoned");
        guard
            .iter_mut()
            .map(|(backend_id, state)| {
                state.refresh_windows(now_ms);
                state.to_snapshot(backend_id)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::VirtualClock;

    #[test]
    fn sliding_hour_window_and_utc_day_rollover_and_billing_multiplier() {
        let clock = Arc::new(VirtualClock::new(10 * ONE_DAY_MS + 1_000));
        let tracker = QuotaTracker::new(clock.clone());
        tracker.configure_backend(
            "copilot",
            QuotaLimits {
                requests_per_hour: Some(2),
                tokens_per_day: Some(1_000),
            },
        );

        let snap0 = tracker.check_budget("copilot").unwrap();
        assert!(!snap0.cache_only);
        assert_eq!(snap0.requests_last_hour, 0);

        let usage1 = TokenUsage {
            input_tokens: 300,
            cached_input_tokens: 100,
            cache_write_tokens: 0,
            output_tokens: 100,
            billing_multiplier: Some(1.0),
            provider_cost_units: Some(0.02),
        };
        tracker.record_usage("copilot", &usage1);

        clock.advance_ms(60_000); // +1 min
        let usage2 = TokenUsage {
            input_tokens: 200,
            cached_input_tokens: 0,
            cache_write_tokens: 0,
            output_tokens: 50,
            billing_multiplier: Some(0.33),
            provider_cost_units: Some(0.01),
        };
        tracker.record_usage("copilot", &usage2);

        // 2 requests in last hour -> exceeds requests_per_hour=2
        let err = tracker.check_budget("copilot").unwrap_err();
        assert_eq!(err.kind, QuotaLimitKind::RequestsPerHour);
        assert!(err.snapshot.cache_only);
        assert!((err.snapshot.billing_units_today - 1.33).abs() < 1e-9);

        // Advance 59m01s so first request expires from 1h window
        clock.advance_ms(3_540_001);
        let snap_after_hour = tracker.check_budget("copilot").unwrap();
        assert_eq!(snap_after_hour.requests_last_hour, 1);
        assert_eq!(snap_after_hour.tokens_today, 650);

        // Increase hourly cap so we can isolate daily token cap enforcement
        tracker.configure_backend(
            "copilot",
            QuotaLimits {
                requests_per_hour: Some(10),
                tokens_per_day: Some(1_000),
            },
        );

        // Consume remaining daily tokens
        tracker.record_usage(
            "copilot",
            &TokenUsage {
                input_tokens: 300,
                output_tokens: 50,
                ..Default::default()
            },
        );
        let err_tok = tracker.check_budget("copilot").unwrap_err();
        assert_eq!(err_tok.kind, QuotaLimitKind::TokensPerDay);

        // Advance to next UTC day -> daily token & billing counters reset
        clock.set_ms(11 * ONE_DAY_MS);
        let snap_next_day = tracker.check_budget("copilot").unwrap();
        assert_eq!(snap_next_day.tokens_today, 0);
        assert_eq!(snap_next_day.billing_units_today, 0.0);
        assert!(!snap_next_day.cache_only);
    }

    #[test]
    fn record_usage_with_pricing_tracks_session_and_daily_usd() {
        let clock = Arc::new(VirtualClock::new(5 * ONE_DAY_MS + 100));
        let tracker = QuotaTracker::new(clock.clone());
        let pricing = PricingConfig::default_for_model("claude-haiku-5-5", false);

        tracker.record_usage_with_pricing(
            "anthropic",
            &TokenUsage {
                input_tokens: 1_000_000,
                cached_input_tokens: 600_000,
                cache_write_tokens: 200_000,
                output_tokens: 100_000,
                ..Default::default()
            },
            &pricing,
        );

        let snap = tracker.snapshot("anthropic");
        assert!((snap.session_cost_usd - 1.01).abs() < 1e-12);
        assert!((snap.daily_cost_usd - 1.01).abs() < 1e-12);
        assert!((snap.session_cache_savings_usd - 0.54).abs() < 1e-12);
        assert_eq!(snap.session_input_tokens, 1_000_000);
        assert_eq!(snap.session_cached_input_tokens, 600_000);
        assert_eq!(snap.session_cache_write_tokens, 200_000);
        assert_eq!(snap.session_output_tokens, 100_000);

        // Next UTC day resets daily_cost_usd but keeps session counters
        clock.set_ms(6 * ONE_DAY_MS);
        let snap2 = tracker.snapshot("anthropic");
        assert_eq!(snap2.daily_cost_usd, 0.0);
        assert!((snap2.session_cost_usd - 1.01).abs() < 1e-12);
        assert_eq!(snap2.session_input_tokens, 1_000_000);
    }
}

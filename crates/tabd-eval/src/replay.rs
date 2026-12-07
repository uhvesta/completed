//! Trace replay harness driving `TabdEngine` under `VirtualClock` and computing
//! all 8 evaluation metrics from the Tabd specification.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use tabd_backends::{BackendAdapter, MockBackend, MockProfile, MockScriptedResponse};
use tabd_core::{
    AppliedDelta, ByteOffset, Clock, Config, Document, DocumentUri, EditSource, LineRange,
    Outcome, PositionEncoding, Suggestion, SuggestionOrigin, TraceEventKind, TraceRecord,
    TraceSink, VirtualClock,
};
use tabd_engine::{DocumentStore, EngineEvent, PlanActionKind, PropagationPlanner, TabdEngine};

use crate::error::EvalError;

/// Configuration knobs for [`run_replay_with_config`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayConfig {
    /// Virtual-clock step interval when polling the adaptive pause timer during idle gaps.
    pub poll_interval_ms: u64,
    /// Retention evaluation horizon (spec default: 5 minutes = 300,000 ms).
    pub retained_window_ms: u64,
    /// Number of matching user prefix keystrokes to let pass through `SuggestionCache`
    /// (exercising `TypeThrough`) before simulating `Tab` accept.
    pub type_through_prefix_chars: usize,
}

impl Default for ReplayConfig {
    fn default() -> Self {
        Self {
            poll_interval_ms: 50,
            retained_window_ms: 300_000,
            type_through_prefix_chars: 2,
        }
    }
}

/// Complete replay evaluation report containing all 8 specification metrics and raw counts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReplayReport {
    // 1. Retained characters per hour (5-minute retention check)
    pub retained_chars_per_hour: f64,
    // 2. Accept rate and explicit reject rate per shown suggestion
    pub accept_rate: f64,
    pub explicit_reject_rate: f64,
    // 3. Suggestions shown per minute
    pub suggestions_shown_per_minute: f64,
    // 4. Perceived latency p50/p90 (overall + split by cache hit vs fresh) & trigger wait p50
    pub perceived_latency_p50_ms: f64,
    pub perceived_latency_p90_ms: f64,
    pub cache_hit_p50_ms: f64,
    pub cache_hit_p90_ms: f64,
    pub fresh_p50_ms: f64,
    pub fresh_p90_ms: f64,
    pub trigger_wait_p50_ms: f64,
    // 5. No-model share: (type_through + speculative + plan_step) / total_shown
    pub no_model_share: f64,
    // 6. Plan completion rate: plan_steps_accepted / plan_steps_offered
    pub plan_completion_rate: f64,
    // 7. Next-location hit@1 and hit@3
    pub next_location_hit_at_1: f64,
    pub next_location_hit_at_3: f64,
    // 8. Input and output tokens per retained character
    pub input_tokens_per_retained_char: f64,
    pub output_tokens_per_retained_char: f64,

    // Raw counters for diagnostics
    pub total_shown: usize,
    pub total_accepted: usize,
    pub total_partially_accepted: usize,
    pub total_rejected: usize,
    pub total_ignored: usize,
    pub total_undone: usize,
    pub fresh_shown: usize,
    pub type_through_shown: usize,
    pub speculative_shown: usize,
    pub plan_step_shown: usize,
    pub plan_steps_offered: usize,
    pub plan_steps_accepted: usize,
    pub total_accepted_chars: usize,
    pub total_retained_chars: usize,
    pub total_input_tokens: u64,
    pub total_cached_input_tokens: u64,
    pub total_output_tokens: u64,
    pub session_duration_ms: u64,
    pub model_requests: usize,
    pub next_location_checks: usize,
    pub next_location_hits_at_1: usize,
    pub next_location_hits_at_3: usize,
}

#[derive(Default)]
struct CaptureSink {
    records: Mutex<Vec<TraceRecord>>,
}

impl CaptureSink {
    fn drain(&self) -> Vec<TraceRecord> {
        let mut guard = self.records.lock().expect("capture sink poisoned");
        std::mem::take(&mut *guard)
    }
}

impl TraceSink for CaptureSink {
    fn record(&self, rec: TraceRecord) {
        self.records
            .lock()
            .expect("capture sink poisoned")
            .push(rec);
    }
}

#[derive(Debug, Clone)]
struct GroundTruthStep {
    record_idx: usize,
    uri: DocumentUri,
    line_span: LineRange,
    source: EditSource,
    doc_after_text: String,
}

#[derive(Debug, Clone)]
struct PendingRetention {
    uri: DocumentUri,
    accepted_fragments: Vec<(usize, String)>,
    accepted_chars: usize,
    due_ts_ms: u64,
    evaluated: bool,
}

#[derive(Debug, Clone)]
struct ActiveShown {
    suggestion: Suggestion,
    #[allow(dead_code)]
    shown_ts_ms: u64,
    /// If `Some((match_idx, remaining_prefix_steps))`, the suggestion matches the trace up to
    /// `match_idx`, and we'll let `remaining_prefix_steps` user keystrokes type through first.
    planned_accept: Option<(usize, usize)>,
}

/// Replays a `TraceRecord` stream through [`TabdEngine`] under [`VirtualClock`] and computes
/// all 8 specification metrics.
pub async fn run_replay(
    records: &[TraceRecord],
    config: &Config,
    backend: Arc<dyn BackendAdapter>,
    clock: Arc<VirtualClock>,
) -> Result<ReplayReport, EvalError> {
    run_replay_with_config(records, &ReplayConfig::default(), config, backend, clock).await
}

/// Replays a `TraceRecord` stream with explicit [`ReplayConfig`] settings.
pub async fn run_replay_with_config(
    records: &[TraceRecord],
    replay_cfg: &ReplayConfig,
    config: &Config,
    backend: Arc<dyn BackendAdapter>,
    clock: Arc<VirtualClock>,
) -> Result<ReplayReport, EvalError> {
    if records.is_empty() {
        return Ok(empty_report());
    }

    let first_ts = records.first().map(|r| r.ts_ms).unwrap_or(0);
    let last_ts = records.last().map(|r| r.ts_ms).unwrap_or(first_ts);
    clock.set_ms(first_ts);

    let capture_sink = Arc::new(CaptureSink::default());
    let mut engine_cfg = config.clone();
    engine_cfg.trace.enabled = true;
    // Allow MockBackend (local) or configured backend without interactive consent stall in replay.
    let deep_backend = Some(backend.clone());
    let mut engine = TabdEngine::new(
        engine_cfg,
        clock.clone(),
        Some(backend),
        deep_backend,
        capture_sink.clone(),
        None,
    )?;
    engine.set_position_encoding(PositionEncoding::Utf8);

    // Precompute ground-truth document snapshots for every DocChange in `records`.
    let gt_steps = build_ground_truth_timeline(records);
    let mut gt_by_record_idx: HashMap<usize, usize> = HashMap::new();
    for (gt_i, step) in gt_steps.iter().enumerate() {
        gt_by_record_idx.insert(step.record_idx, gt_i);
    }

    let mut engine_versions: HashMap<DocumentUri, i64> = HashMap::new();
    let mut skipped_record_indices: HashSet<usize> = HashSet::new();
    let mut active_shown: Option<ActiveShown> = None;
    let mut last_user_edit_ts: Option<u64> = None;
    let mut pending_retentions: Vec<PendingRetention> = Vec::new();
    let mut offered_plan_ids: HashSet<u64> = HashSet::new();

    // Metric accumulators
    let total_shown = 0usize;
    let mut total_shown = total_shown;
    let mut total_accepted = 0usize;
    let total_partially_accepted = 0usize;
    let mut total_rejected = 0usize;
    let mut total_ignored = 0usize;
    let mut total_undone = 0usize;
    let mut fresh_shown = 0usize;
    let mut type_through_shown = 0usize;
    let mut speculative_shown = 0usize;
    let mut plan_step_shown = 0usize;
    let mut plan_steps_offered = 0usize;
    let mut plan_steps_accepted = 0usize;
    let mut total_accepted_chars = 0usize;
    let mut cache_latencies_ms: Vec<u64> = Vec::new();
    let mut fresh_latencies_ms: Vec<u64> = Vec::new();
    let mut all_latencies_ms: Vec<u64> = Vec::new();
    let mut trigger_waits_ms: Vec<u64> = Vec::new();
    let mut total_input_tokens = 0u64;
    let mut total_cached_input_tokens = 0u64;
    let mut total_output_tokens = 0u64;
    let mut model_requests = 0usize;
    let mut next_loc_checks = 0usize;
    let mut next_loc_hits_at_1 = 0usize;
    let mut next_loc_hits_at_3 = 0usize;

    let mut state = ReplayState {
        engine: &mut engine,
        clock: &clock,
        capture_sink: &capture_sink,
        gt_steps: &gt_steps,
        gt_by_record_idx: &gt_by_record_idx,
        replay_cfg,
        engine_versions: &mut engine_versions,
        skipped_record_indices: &mut skipped_record_indices,
        active_shown: &mut active_shown,
        last_user_edit_ts: &mut last_user_edit_ts,
        pending_retentions: &mut pending_retentions,
        offered_plan_ids: &mut offered_plan_ids,
        total_shown: &mut total_shown,
        total_accepted: &mut total_accepted,
        total_rejected: &mut total_rejected,
        total_ignored: &mut total_ignored,
        total_undone: &mut total_undone,
        fresh_shown: &mut fresh_shown,
        type_through_shown: &mut type_through_shown,
        speculative_shown: &mut speculative_shown,
        plan_step_shown: &mut plan_step_shown,
        plan_steps_offered: &mut plan_steps_offered,
        plan_steps_accepted: &mut plan_steps_accepted,
        total_accepted_chars: &mut total_accepted_chars,
        cache_latencies_ms: &mut cache_latencies_ms,
        fresh_latencies_ms: &mut fresh_latencies_ms,
        all_latencies_ms: &mut all_latencies_ms,
        trigger_waits_ms: &mut trigger_waits_ms,
        total_input_tokens: &mut total_input_tokens,
        total_cached_input_tokens: &mut total_cached_input_tokens,
        total_output_tokens: &mut total_output_tokens,
        model_requests: &mut model_requests,
        next_loc_checks: &mut next_loc_checks,
        next_loc_hits_at_1: &mut next_loc_hits_at_1,
        next_loc_hits_at_3: &mut next_loc_hits_at_3,
    };

    for (rec_idx, rec) in records.iter().enumerate() {
        if state.skipped_record_indices.contains(&rec_idx) {
            continue;
        }

        // Advance virtual clock smoothly to `rec.ts_ms`, polling pause timer along the way.
        state.advance_and_poll_until(rec.ts_ms, rec_idx).await?;

        // Check if any pending retention checks have reached their 5-minute horizon.
        state.evaluate_due_retentions(false);

        match &rec.kind {
            TraceEventKind::DocOpen {
                uri,
                language_id,
                version,
                ..
            } => {
                state.engine_versions.insert(uri.clone(), *version);
                let trigger_start = state.clock.now_ms();
                let events = state
                    .engine
                    .did_open(uri.clone(), None, language_id.clone(), *version, "")
                    .await?;
                state
                    .process_engine_events(events, rec_idx, trigger_start, true)
                    .await?;
            }
            TraceEventKind::DocChange {
                uri,
                version,
                delta,
                source,
            } => {
                // If an active suggestion is already scheduled to be accepted after N type-through
                // chars and reaches 0, accept it before applying redundant edits.
                if let Some(shown) = state.active_shown.clone() {
                    if let Some((match_rec_idx, rem_prefix)) = shown.planned_accept {
                        if rem_prefix == 0 {
                            state.accept_active_suggestion(shown.suggestion, match_rec_idx).await?;
                            if state.skipped_record_indices.contains(&rec_idx) {
                                continue;
                            }
                        } else if rec_idx <= match_rec_idx && *source == EditSource::User {
                            // Allow this keystroke to type-through, decrementing remaining prefix.
                            if let Some(cur) = state.active_shown.as_mut() {
                                if let Some((_, ref mut rem)) = cur.planned_accept {
                                    *rem = rem.saturating_sub(1);
                                }
                            }
                        }
                    }
                }

                // Ensure document is open and padded if external trace started mid-file.
                ensure_doc_ready_for_delta(
                    state.engine,
                    state.engine_versions,
                    uri,
                    *version,
                    delta,
                )
                .await?;

                let next_ver = {
                    let entry = state.engine_versions.entry(uri.clone()).or_insert(*version);
                    *entry = (*entry + 1).max(*version);
                    *entry
                };

                let range = {
                    let doc = state
                        .engine
                        .session()
                        .get(uri)
                        .ok_or_else(|| EvalError::InvalidData(format!("missing doc {uri}")))?;
                    let s = doc.from_byte_offset(delta.byte_range.start, PositionEncoding::Utf8);
                    let e = doc.from_byte_offset(delta.byte_range.end, PositionEncoding::Utf8);
                    Some((s, e))
                };

                if *source == EditSource::User {
                    *state.last_user_edit_ts = Some(state.clock.now_ms());
                }

                let trigger_start = state.clock.now_ms();
                let prev_closed_id = state.engine.coalescer().last_closed().map(|e| e.id);
                let events = state
                    .engine
                    .did_change(
                        uri.clone(),
                        next_ver,
                        range,
                        &delta.inserted_text,
                        Some(*source),
                    )
                    .await?;

                let new_closed_id = state.engine.coalescer().last_closed().map(|e| e.id);
                if new_closed_id != prev_closed_id {
                    state.check_next_location_prediction(rec_idx);
                }

                let zero_wait = delta.inserted_text.contains('\n');
                state
                    .process_engine_events(events, rec_idx, trigger_start, zero_wait)
                    .await?;

                // If `accept` was deferred and just hit 0 remaining prefix chars after this keystroke
                // (e.g., via TypeThrough emission), accept immediately!
                if let Some(shown) = state.active_shown.clone() {
                    if let Some((match_rec_idx, 0)) = shown.planned_accept {
                        state.accept_active_suggestion(shown.suggestion, match_rec_idx).await?;
                    }
                }
            }
            TraceEventKind::CursorMove { uri, offset, .. } => {
                if let Some(doc) = state.engine.session().get(uri).cloned() {
                    let pos = doc.from_byte_offset(*offset, PositionEncoding::Utf8);
                    let trigger_start = state.clock.now_ms();
                    let prev_closed_id = state.engine.coalescer().last_closed().map(|e| e.id);
                    let events = state
                        .engine
                        .update_context(uri.clone(), Some(pos), None, None, 1, false, true, None)
                        .await?;
                    let new_closed_id = state.engine.coalescer().last_closed().map(|e| e.id);
                    if new_closed_id != prev_closed_id {
                        state.check_next_location_prediction(rec_idx);
                    }
                    state
                        .process_engine_events(events, rec_idx, trigger_start, true)
                        .await?;
                }
            }
            TraceEventKind::Diagnostic { uri, diagnostics } => {
                let trigger_start = state.clock.now_ms();
                let events = state
                    .engine
                    .publish_diagnostics(uri.clone(), diagnostics.clone())
                    .await?;
                state
                    .process_engine_events(events, rec_idx, trigger_start, true)
                    .await?;
            }
            TraceEventKind::Request { .. }
            | TraceEventKind::SuggestionShown { .. }
            | TraceEventKind::Outcome(_)
            | TraceEventKind::RetainedCheck { .. }
            | TraceEventKind::PlanEvent { .. }
            | TraceEventKind::QuotaUsage { .. } => {
                // Historical telemetry records from the original trace are observed for alignment
                // only; live metrics are collected from `TabdEngine` during replay.
            }
        }
    }

    // Final pause poll at end of trace & evaluate all remaining retention checks.
    let end_target = last_ts.max(state.clock.now_ms()) + 600;
    state
        .advance_and_poll_until(end_target, records.len().saturating_sub(1))
        .await?;
    if let Some(shown) = state.active_shown.take() {
        if let Some((match_rec_idx, _)) = shown.planned_accept {
            state.accept_active_suggestion(shown.suggestion, match_rec_idx).await?;
        } else {
            let _ = state
                .engine
                .report_outcome(Outcome::Ignored {
                    suggestion_id: shown.suggestion.id,
                    ts_ms: state.clock.now_ms(),
                })
                .await?;
            *state.total_ignored += 1;
        }
    }
    state.evaluate_due_retentions(true);
    state.drain_captured_telemetry();

    // Compute exact retained count from the evaluated retention checks:
    let retained_sum = compute_final_retained_chars(&pending_retentions, &engine);
    let session_duration_ms = last_ts.saturating_sub(first_ts).max(1);
    let hours = session_duration_ms as f64 / 3_600_000.0;
    let minutes = session_duration_ms as f64 / 60_000.0;

    let retained_chars_per_hour = retained_sum as f64 / hours;
    let suggestions_shown_per_minute = total_shown as f64 / minutes;

    let accept_rate = if total_shown == 0 {
        0.0
    } else {
        (total_accepted + total_partially_accepted) as f64 / total_shown as f64
    };
    let explicit_reject_rate = if total_shown == 0 {
        0.0
    } else {
        (total_rejected + total_undone) as f64 / total_shown as f64
    };

    let no_model_shown = type_through_shown + speculative_shown + plan_step_shown;
    let no_model_share = if total_shown == 0 {
        0.0
    } else {
        no_model_shown as f64 / total_shown as f64
    };

    let plan_completion_rate = if plan_steps_offered == 0 {
        0.0
    } else {
        plan_steps_accepted as f64 / plan_steps_offered as f64
    };

    let next_location_hit_at_1 = if next_loc_checks == 0 {
        0.0
    } else {
        next_loc_hits_at_1 as f64 / next_loc_checks as f64
    };
    let next_location_hit_at_3 = if next_loc_checks == 0 {
        0.0
    } else {
        next_loc_hits_at_3 as f64 / next_loc_checks as f64
    };

    let input_tokens_per_retained_char = if retained_sum == 0 {
        0.0
    } else {
        total_input_tokens as f64 / retained_sum as f64
    };
    let output_tokens_per_retained_char = if retained_sum == 0 {
        0.0
    } else {
        total_output_tokens as f64 / retained_sum as f64
    };

    Ok(ReplayReport {
        retained_chars_per_hour,
        accept_rate,
        explicit_reject_rate,
        suggestions_shown_per_minute,
        perceived_latency_p50_ms: percentile_ms(&all_latencies_ms, 0.50),
        perceived_latency_p90_ms: percentile_ms(&all_latencies_ms, 0.90),
        cache_hit_p50_ms: percentile_ms(&cache_latencies_ms, 0.50),
        cache_hit_p90_ms: percentile_ms(&cache_latencies_ms, 0.90),
        fresh_p50_ms: percentile_ms(&fresh_latencies_ms, 0.50),
        fresh_p90_ms: percentile_ms(&fresh_latencies_ms, 0.90),
        trigger_wait_p50_ms: percentile_ms(&trigger_waits_ms, 0.50),
        no_model_share,
        plan_completion_rate,
        next_location_hit_at_1,
        next_location_hit_at_3,
        input_tokens_per_retained_char,
        output_tokens_per_retained_char,
        total_shown,
        total_accepted,
        total_partially_accepted,
        total_rejected,
        total_ignored,
        total_undone,
        fresh_shown,
        type_through_shown,
        speculative_shown,
        plan_step_shown,
        plan_steps_offered,
        plan_steps_accepted,
        total_accepted_chars,
        total_retained_chars: retained_sum,
        total_input_tokens,
        total_cached_input_tokens,
        total_output_tokens,
        session_duration_ms,
        model_requests,
        next_location_checks: next_loc_checks,
        next_location_hits_at_1: next_loc_hits_at_1,
        next_location_hits_at_3: next_loc_hits_at_3,
    })
}

struct ReplayState<'a> {
    engine: &'a mut TabdEngine,
    clock: &'a Arc<VirtualClock>,
    capture_sink: &'a Arc<CaptureSink>,
    gt_steps: &'a [GroundTruthStep],
    gt_by_record_idx: &'a HashMap<usize, usize>,
    replay_cfg: &'a ReplayConfig,
    engine_versions: &'a mut HashMap<DocumentUri, i64>,
    skipped_record_indices: &'a mut HashSet<usize>,
    active_shown: &'a mut Option<ActiveShown>,
    last_user_edit_ts: &'a mut Option<u64>,
    pending_retentions: &'a mut Vec<PendingRetention>,
    offered_plan_ids: &'a mut HashSet<u64>,
    total_shown: &'a mut usize,
    total_accepted: &'a mut usize,
    total_rejected: &'a mut usize,
    total_ignored: &'a mut usize,
    total_undone: &'a mut usize,
    fresh_shown: &'a mut usize,
    type_through_shown: &'a mut usize,
    speculative_shown: &'a mut usize,
    plan_step_shown: &'a mut usize,
    plan_steps_offered: &'a mut usize,
    plan_steps_accepted: &'a mut usize,
    total_accepted_chars: &'a mut usize,
    cache_latencies_ms: &'a mut Vec<u64>,
    fresh_latencies_ms: &'a mut Vec<u64>,
    all_latencies_ms: &'a mut Vec<u64>,
    trigger_waits_ms: &'a mut Vec<u64>,
    total_input_tokens: &'a mut u64,
    total_cached_input_tokens: &'a mut u64,
    total_output_tokens: &'a mut u64,
    model_requests: &'a mut usize,
    next_loc_checks: &'a mut usize,
    next_loc_hits_at_1: &'a mut usize,
    next_loc_hits_at_3: &'a mut usize,
}

impl<'a> ReplayState<'a> {
    async fn advance_and_poll_until(
        &mut self,
        target_ts_ms: u64,
        rec_idx: usize,
    ) -> Result<(), EvalError> {
        let step = self.replay_cfg.poll_interval_ms.max(10);
        while self.clock.now_ms() < target_ts_ms {
            let next_t = (self.clock.now_ms() + step).min(target_ts_ms);
            self.clock.set_ms(next_t);
            let prev_closed_id = self.engine.coalescer().last_closed().map(|e| e.id);
            let trigger_start = self.clock.now_ms();
            let events = self.engine.poll_pause_timer().await?;
            let new_closed_id = self.engine.coalescer().last_closed().map(|e| e.id);
            if new_closed_id != prev_closed_id {
                self.check_next_location_prediction(rec_idx);
            }
            self.process_engine_events(events, rec_idx, trigger_start, false)
                .await?;
            if let Some(shown) = self.active_shown.clone() {
                if let Some((match_rec_idx, 0)) = shown.planned_accept {
                    self.accept_active_suggestion(shown.suggestion, match_rec_idx)
                        .await?;
                }
            }
        }
        Ok(())
    }

    async fn process_engine_events(
        &mut self,
        events: Vec<EngineEvent>,
        rec_idx: usize,
        trigger_start_ms: u64,
        zero_wait: bool,
    ) -> Result<(), EvalError> {
        for ev in events {
            match ev {
                EngineEvent::Suggestion(s) => {
                    let now_ms = self.clock.now_ms();
                    let is_cache_hit = matches!(
                        s.origin,
                        SuggestionOrigin::TypeThrough
                            | SuggestionOrigin::Speculative
                            | SuggestionOrigin::PlanStep
                    );
                    let perceived_ms = if is_cache_hit {
                        0
                    } else {
                        now_ms.saturating_sub(trigger_start_ms)
                    };
                    let trigger_wait_ms = if is_cache_hit || zero_wait {
                        0
                    } else {
                        self.last_user_edit_ts
                            .map(|t| trigger_start_ms.saturating_sub(t))
                            .unwrap_or(0)
                    };

                    *self.total_shown += 1;
                    match s.origin {
                        SuggestionOrigin::Fresh => *self.fresh_shown += 1,
                        SuggestionOrigin::TypeThrough => *self.type_through_shown += 1,
                        SuggestionOrigin::Speculative => *self.speculative_shown += 1,
                        SuggestionOrigin::PlanStep => *self.plan_step_shown += 1,
                    }
                    self.all_latencies_ms.push(perceived_ms);
                    if is_cache_hit {
                        self.cache_latencies_ms.push(perceived_ms);
                    } else {
                        self.fresh_latencies_ms.push(perceived_ms);
                    }
                    self.trigger_waits_ms.push(trigger_wait_ms);

                    let outcome_events = self
                        .engine
                        .report_outcome(Outcome::Shown {
                            suggestion_id: s.id,
                            ts_ms: now_ms,
                        })
                        .await?;
                    let _ = outcome_events;

                    let planned_accept = self.plan_accept_for_suggestion(&s, rec_idx);
                    *self.active_shown = Some(ActiveShown {
                        suggestion: s,
                        shown_ts_ms: now_ms,
                        planned_accept,
                    });
                }
                EngineEvent::ClearSuggestion { .. } => {
                    if let Some(prev) = self.active_shown.take() {
                        *self.total_rejected += 1;
                        let _ = self
                            .engine
                            .report_outcome(Outcome::Rejected {
                                suggestion_id: prev.suggestion.id,
                                ts_ms: self.clock.now_ms(),
                            })
                            .await;
                    }
                }
                EngineEvent::Plan(plan) => {
                    if self.offered_plan_ids.insert(plan.id.0) {
                        *self.plan_steps_offered += plan.steps.len();
                    }
                    self.execute_matching_plan_steps(&plan, rec_idx).await?;
                }
                EngineEvent::ConsentRequired { .. }
                | EngineEvent::StatusUpdate(_)
                | EngineEvent::NoEdit { .. } => {}
            }
        }
        self.drain_captured_telemetry();
        Ok(())
    }

    fn drain_captured_telemetry(&mut self) {
        let captured = self.capture_sink.drain();
        for c in captured {
            match c.kind {
                TraceEventKind::Outcome(Outcome::UndoneAfterAccept { .. }) => {
                    *self.total_undone += 1;
                }
                TraceEventKind::Request { .. } => {
                    *self.model_requests += 1;
                }
                TraceEventKind::QuotaUsage { usage, .. } => {
                    *self.total_input_tokens =
                        self.total_input_tokens.saturating_add(usage.input_tokens);
                    *self.total_cached_input_tokens = self
                        .total_cached_input_tokens
                        .saturating_add(usage.cached_input_tokens);
                    *self.total_output_tokens =
                        self.total_output_tokens.saturating_add(usage.output_tokens);
                }
                _ => {}
            }
        }
    }

    fn plan_accept_for_suggestion(
        &self,
        s: &Suggestion,
        rec_idx: usize,
    ) -> Option<(usize, usize)> {
        let doc_now = self.engine.session().get(&s.uri)?;
        let expected_after_text = apply_patches_to_string(&doc_now.text(), s)?;
        let added_text: String = s.patches.iter().map(|p| p.new_text.as_str()).collect();
        if added_text.trim().is_empty() && s.patches.iter().all(|p| p.old_text.is_empty()) {
            return None;
        }

        // Look ahead in ground truth steps for `s.uri`.
        let mut user_steps_seen = 0usize;
        for step in self.gt_steps.iter().filter(|st| st.uri == s.uri && st.record_idx >= rec_idx)
        {
            if step.source == EditSource::User {
                user_steps_seen += 1;
            }
            if step.doc_after_text == expected_after_text {
                let prefix_steps = if matches!(s.origin, SuggestionOrigin::Fresh)
                    && user_steps_seen > self.replay_cfg.type_through_prefix_chars
                {
                    self.replay_cfg.type_through_prefix_chars
                } else {
                    0
                };
                return Some((step.record_idx, prefix_steps));
            }
            if user_steps_seen > 40 {
                break;
            }
        }

        // Also check partial match where the future ground-truth already contains the exact new_text
        // at the same prefix context (e.g., user continued typing after accepting).
        let mut user_steps_seen = 0usize;
        for step in self.gt_steps.iter().filter(|st| st.uri == s.uri && st.record_idx >= rec_idx)
        {
            if step.source == EditSource::User {
                user_steps_seen += 1;
            }
            if !added_text.is_empty()
                && step.doc_after_text.contains(&added_text)
                && !doc_now.text().contains(&added_text)
                && user_steps_seen > 0
                && user_steps_seen <= 30
            {
                let prefix_steps = if matches!(s.origin, SuggestionOrigin::Fresh)
                    && user_steps_seen > self.replay_cfg.type_through_prefix_chars
                {
                    self.replay_cfg.type_through_prefix_chars
                } else {
                    0
                };
                return Some((step.record_idx, prefix_steps));
            }
            if user_steps_seen > 30 {
                break;
            }
        }
        None
    }

    async fn accept_active_suggestion(
        &mut self,
        s: Suggestion,
        match_rec_idx: usize,
    ) -> Result<(), EvalError> {
        *self.active_shown = None;
        let now_ms = self.clock.now_ms();
        *self.total_accepted += 1;
        let accepted_chars: usize = s.patches.iter().map(|p| p.new_text.chars().count()).sum();
        *self.total_accepted_chars += accepted_chars;

        let accepted_fragments: Vec<(usize, String)> = s
            .patches
            .iter()
            .map(|p| (p.byte_range.start.0, p.new_text.clone()))
            .collect();
        self.pending_retentions.push(PendingRetention {
            uri: s.uri.clone(),
            accepted_fragments,
            accepted_chars,
            due_ts_ms: now_ms.saturating_add(self.replay_cfg.retained_window_ms),
            evaluated: false,
        });

        let follow_events = self
            .engine
            .report_outcome(Outcome::Accepted {
                suggestion_id: s.id,
                ts_ms: now_ms,
            })
            .await?;

        // Apply accepted suggestion patches onto `engine` so document state matches `match_rec_idx`.
        apply_suggestion_via_did_change(
            self.engine,
            self.engine_versions,
            &s,
            EditSource::AcceptedSuggestion(s.id),
        )
        .await?;

        // Mark all trace DocChanges on `s.uri` up to `match_rec_idx` as already fulfilled.
        for step in self.gt_steps {
            if step.uri == s.uri && step.record_idx <= match_rec_idx {
                self.skipped_record_indices.insert(step.record_idx);
            }
        }

        // Handle any promoted speculative suggestion emitted on accept!
        self.process_engine_events(follow_events, match_rec_idx, now_ms, true)
            .await?;
        Ok(())
    }

    async fn execute_matching_plan_steps(
        &mut self,
        plan: &tabd_core::Plan,
        rec_idx: usize,
    ) -> Result<(), EvalError> {
        for step in &plan.steps {
            let matches_future = self.gt_steps.iter().any(|gt| {
                gt.record_idx >= rec_idx
                    && gt.uri == step.uri
                    && gt.line_span.start_line.abs_diff(step.anchor.approx_line) <= 3
            });
            if matches_future {
                let jump_events = self
                    .engine
                    .handle_plan_action(plan.id, PlanActionKind::JumpToStep)
                    .await?;
                let now_ms = self.clock.now_ms();
                for ev in jump_events {
                    if let EngineEvent::Suggestion(s) = ev {
                        *self.total_shown += 1;
                        *self.plan_step_shown += 1;
                        self.all_latencies_ms.push(0);
                        self.cache_latencies_ms.push(0);
                        self.trigger_waits_ms.push(0);
                        let _ = self
                            .engine
                            .report_outcome(Outcome::Shown {
                                suggestion_id: s.id,
                                ts_ms: now_ms,
                            })
                            .await?;
                        *self.active_shown = Some(ActiveShown {
                            suggestion: s,
                            shown_ts_ms: now_ms,
                            planned_accept: None,
                        });
                    }
                }
                let _ = self
                    .engine
                    .handle_plan_action(plan.id, PlanActionKind::AcceptStep)
                    .await?;
                *self.plan_steps_accepted += 1;
                if let Some(shown) = self.active_shown.take() {
                    if shown.suggestion.id == step.suggestion.id {
                        *self.total_accepted += 1;
                        let chars: usize = shown
                            .suggestion
                            .patches
                            .iter()
                            .map(|p| p.new_text.chars().count())
                            .sum();
                        *self.total_accepted_chars += chars;
                        self.pending_retentions.push(PendingRetention {
                            uri: shown.suggestion.uri.clone(),
                            accepted_fragments: shown
                                .suggestion
                                .patches
                                .iter()
                                .map(|p| (p.byte_range.start.0, p.new_text.clone()))
                                .collect(),
                            accepted_chars: chars,
                            due_ts_ms: now_ms.saturating_add(self.replay_cfg.retained_window_ms),
                            evaluated: false,
                        });
                        let _ = apply_suggestion_via_did_change(
                            self.engine,
                            self.engine_versions,
                            &shown.suggestion,
                            EditSource::AcceptedSuggestion(shown.suggestion.id),
                        )
                        .await;
                    }
                }
            } else {
                let _ = self
                    .engine
                    .handle_plan_action(plan.id, PlanActionKind::RejectStep)
                    .await;
                break;
            }
        }
        Ok(())
    }

    fn evaluate_due_retentions(&mut self, force_all: bool) {
        let now = self.clock.now_ms();
        for p in self.pending_retentions.iter_mut() {
            if p.evaluated || (!force_all && now < p.due_ts_ms) {
                continue;
            }
            p.evaluated = true;
            p.accepted_chars = retained_chars_in_doc(
                self.engine.session().get(&p.uri),
                &p.accepted_fragments,
            );
        }
    }

    fn check_next_location_prediction(&mut self, rec_idx: usize) {
        let Some(closed) = self.engine.coalescer().last_closed() else {
            return;
        };
        let Some(&gt_idx) = self.gt_by_record_idx.get(&rec_idx) else {
            return;
        };
        // Find next user edit that is NOT on the exact same line span (i.e. next jump/hunk).
        let Some(next_gt) = self.gt_steps[gt_idx + 1..].iter().find(|st| {
            st.source == EditSource::User
                && (st.uri != closed.uri
                    || st.line_span.start_line.abs_diff(closed.line_span.start_line) > 2)
        }) else {
            return;
        };

        let ignore = match tabd_core::IgnorePolicy::new(None, &[], tabd_core::DEFAULT_MAX_FILE_BYTES) {
            Ok(ig) => ig,
            Err(_) => return,
        };
        let sites = PropagationPlanner::new().generate_sites(
            closed,
            self.engine.session(),
            &tabd_engine::IndentBraceScopeResolver::new(),
            self.engine.context_engine().workspace_index(),
            &ignore,
            8,
        );
        if sites.is_empty() {
            return;
        }
        *self.next_loc_checks += 1;
        let is_hit = |site: &tabd_engine::CandidateSite| {
            site.uri == next_gt.uri
                && (site.line_range.start_line <= next_gt.line_span.end_line_excl + 2
                    && next_gt.line_span.start_line <= site.line_range.end_line_excl + 2)
        };
        if sites.first().is_some_and(is_hit) {
            *self.next_loc_hits_at_1 += 1;
        }
        if sites.iter().take(3).any(is_hit) {
            *self.next_loc_hits_at_3 += 1;
        }
    }
}

fn build_ground_truth_timeline(records: &[TraceRecord]) -> Vec<GroundTruthStep> {
    let mut docs: HashMap<DocumentUri, Document> = HashMap::new();
    let mut steps = Vec::new();
    for (idx, rec) in records.iter().enumerate() {
        match &rec.kind {
            TraceEventKind::DocOpen {
                uri,
                language_id,
                version,
                ..
            } => {
                docs.insert(
                    uri.clone(),
                    Document::new(uri.clone(), None, language_id.clone(), *version, ""),
                );
            }
            TraceEventKind::DocChange {
                uri,
                version,
                delta,
                source,
            } => {
                let doc = docs.entry(uri.clone()).or_insert_with(|| {
                    Document::new(uri.clone(), None, "rust", *version - 1, "")
                });
                pad_doc_for_delta(doc, delta);
                let s = doc.from_byte_offset(delta.byte_range.start, PositionEncoding::Utf8);
                let e = doc.from_byte_offset(delta.byte_range.end, PositionEncoding::Utf8);
                if doc
                    .apply_change(Some((s, e)), &delta.inserted_text, *version, PositionEncoding::Utf8)
                    .is_ok()
                {
                    steps.push(GroundTruthStep {
                        record_idx: idx,
                        uri: uri.clone(),
                        line_span: delta.new_line_range,
                        source: *source,
                        doc_after_text: doc.text(),
                    });
                }
            }
            _ => {}
        }
    }
    steps
}

fn pad_doc_for_delta(doc: &mut Document, delta: &AppliedDelta) {
    let needed = delta.byte_range.end.0;
    let cur = doc.len_bytes();
    if needed > cur {
        let mut pad = " ".repeat(needed - cur);
        if !delta.removed_text.is_empty() && delta.removed_text.len() <= needed - delta.byte_range.start.0 {
            let prefix_len = delta.byte_range.start.0.saturating_sub(cur);
            pad = format!("{}{}", " ".repeat(prefix_len), delta.removed_text);
            if cur + pad.len() < needed {
                pad.push_str(&" ".repeat(needed - (cur + pad.len())));
            }
        }
        let end_pos = doc.from_byte_offset(ByteOffset(cur), PositionEncoding::Utf8);
        let _ = doc.apply_change(
            Some((end_pos, end_pos)),
            &pad,
            doc.version,
            PositionEncoding::Utf8,
        );
    }
}

async fn ensure_doc_ready_for_delta(
    engine: &mut TabdEngine,
    versions: &mut HashMap<DocumentUri, i64>,
    uri: &DocumentUri,
    version: i64,
    delta: &AppliedDelta,
) -> Result<(), EvalError> {
    if engine.session().get(uri).is_none() {
        versions.insert(uri.clone(), version - 1);
        let _ = engine
            .did_open(uri.clone(), None, "rust", version - 1, "")
            .await?;
    }
    if let Some(doc) = engine.session().get(uri).cloned() {
        if delta.byte_range.end.0 > doc.len_bytes() {
            let cur = doc.len_bytes();
            let missing = delta.byte_range.end.0 - cur;
            let pad = " ".repeat(missing);
            let end_pos = doc.from_byte_offset(ByteOffset(cur), PositionEncoding::Utf8);
            let next_v = {
                let e = versions.entry(uri.clone()).or_insert(version - 1);
                *e += 1;
                *e
            };
            let _ = engine
                .did_change(
                    uri.clone(),
                    next_v,
                    Some((end_pos, end_pos)),
                    &pad,
                    Some(EditSource::External),
                )
                .await?;
        }
    }
    Ok(())
}

async fn apply_suggestion_via_did_change(
    engine: &mut TabdEngine,
    versions: &mut HashMap<DocumentUri, i64>,
    s: &Suggestion,
    source: EditSource,
) -> Result<(), EvalError> {
    // Apply patches in reverse byte order so earlier byte offsets remain valid.
    let mut patches = s.patches.clone();
    patches.sort_by_key(|p| std::cmp::Reverse(p.byte_range.start.0));
    for patch in patches {
        let Some(doc) = engine.session().get(&s.uri).cloned() else {
            break;
        };
        let start = ByteOffset(patch.byte_range.start.0.min(doc.len_bytes()));
        let end = ByteOffset(patch.byte_range.end.0.min(doc.len_bytes()).max(start.0));
        let start_lc = doc.from_byte_offset(start, PositionEncoding::Utf8);
        let end_lc = doc.from_byte_offset(end, PositionEncoding::Utf8);
        let next_v = {
            let e = versions.entry(s.uri.clone()).or_insert(doc.version);
            *e += 1;
            *e
        };
        let _ = engine
            .did_change(
                s.uri.clone(),
                next_v,
                Some((start_lc, end_lc)),
                &patch.new_text,
                Some(source),
            )
            .await?;
    }
    Ok(())
}

fn apply_patches_to_string(text: &str, s: &Suggestion) -> Option<String> {
    let mut out = text.to_owned();
    let mut patches = s.patches.clone();
    patches.sort_by_key(|p| std::cmp::Reverse(p.byte_range.start.0));
    for p in patches {
        let start = p.byte_range.start.0;
        let end = p.byte_range.end.0;
        if start > end || end > out.len() || !out.is_char_boundary(start) || !out.is_char_boundary(end) {
            return None;
        }
        out.replace_range(start..end, &p.new_text);
    }
    Some(out)
}

fn retained_chars_in_doc(doc: Option<&Document>, fragments: &[(usize, String)]) -> usize {
    let Some(doc) = doc else {
        return 0;
    };
    let text = doc.text();
    let mut total = 0usize;
    for (offset, frag) in fragments {
        if frag.is_empty() {
            continue;
        }
        if text.contains(frag.as_str()) {
            total += frag.chars().count();
        } else {
            let win_start = offset.saturating_sub(64).min(text.len());
            let win_end = (offset + frag.len() + 64).min(text.len());
            let slice = &text[win_start..win_end];
            let diff = similar::TextDiff::from_chars(frag.as_str(), slice);
            let eq: usize = diff
                .iter_all_changes()
                .filter(|c| c.tag() == similar::ChangeTag::Equal)
                .map(|c| c.value().chars().count())
                .sum();
            total += eq.min(frag.chars().count());
        }
    }
    total
}

fn compute_final_retained_chars(pending: &[PendingRetention], engine: &TabdEngine) -> usize {
    pending
        .iter()
        .map(|p| {
            if p.evaluated {
                p.accepted_chars
            } else {
                retained_chars_in_doc(engine.session().get(&p.uri), &p.accepted_fragments)
            }
        })
        .sum()
}

fn percentile_ms(samples: &[u64], quantile: f64) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let idx = ((sorted.len() - 1) as f64 * quantile).round() as usize;
    sorted[idx.min(sorted.len() - 1)] as f64
}

fn empty_report() -> ReplayReport {
    ReplayReport {
        retained_chars_per_hour: 0.0,
        accept_rate: 0.0,
        explicit_reject_rate: 0.0,
        suggestions_shown_per_minute: 0.0,
        perceived_latency_p50_ms: 0.0,
        perceived_latency_p90_ms: 0.0,
        cache_hit_p50_ms: 0.0,
        cache_hit_p90_ms: 0.0,
        fresh_p50_ms: 0.0,
        fresh_p90_ms: 0.0,
        trigger_wait_p50_ms: 0.0,
        no_model_share: 0.0,
        plan_completion_rate: 0.0,
        next_location_hit_at_1: 0.0,
        next_location_hit_at_3: 0.0,
        input_tokens_per_retained_char: 0.0,
        output_tokens_per_retained_char: 0.0,
        total_shown: 0,
        total_accepted: 0,
        total_partially_accepted: 0,
        total_rejected: 0,
        total_ignored: 0,
        total_undone: 0,
        fresh_shown: 0,
        type_through_shown: 0,
        speculative_shown: 0,
        plan_step_shown: 0,
        plan_steps_offered: 0,
        plan_steps_accepted: 0,
        total_accepted_chars: 0,
        total_retained_chars: 0,
        total_input_tokens: 0,
        total_cached_input_tokens: 0,
        total_output_tokens: 0,
        session_duration_ms: 0,
        model_requests: 0,
        next_location_checks: 0,
        next_location_hits_at_1: 0,
        next_location_hits_at_3: 0,
    }
}

/// Generates 3 synthetic keystroke traces matching the specification's prototype traces:
/// 1. Rename (`user_id` -> `account_id`) with propagation call site
/// 2. Added parameter (`timeout_ms: u64`)
/// 3. New function body (`parse_duration_ms`)
///
/// Allows `tabd replay` to run out of the box before a user has recorded personal traces.
pub fn generate_synthetic_traces() -> Vec<TraceRecord> {
    let mut records = Vec::new();
    let session_id = "synthetic-proto-session".to_owned();
    let workspace_hash = "synth001".to_owned();
    let mut ts = 1_700_000_000_000u64;

    // -------------------------------------------------------------------------
    // Trace 1: Rename (`user_id` -> `account_id`) in `billing.rs`
    // -------------------------------------------------------------------------
    let billing_uri = DocumentUri::from("file:///workspace/src/billing.rs");
    let billing_init = concat!(
        "pub struct Invoice {\n",
        "    pub account_id: u64,\n",
        "    pub amount_cents: u64,\n",
        "}\n\n",
        "pub fn charge_user(user_id: u64, amount: u64) -> u64 {\n",
        "    let fee = amount / 50;\n",
        "    user_id + fee\n",
        "}\n\n",
        "pub fn audit_log(user_id: u64) -> String {\n",
        "    format!(\"user={}\", user_id)\n",
        "}\n",
    );
    let mut billing_doc = Document::new(billing_uri.clone(), None, "rust", 1, "");
    records.push(TraceRecord {
        ts_ms: ts,
        session_id: session_id.clone(),
        workspace_hash: workspace_hash.clone(),
        kind: TraceEventKind::DocOpen {
            uri: billing_uri.clone(),
            language_id: "rust".into(),
            version: 1,
            sha256_hex: billing_doc.sha256_hex(),
        },
    });
    ts += 50;
    push_doc_change(
        &mut records,
        &mut billing_doc,
        ts,
        &session_id,
        &workspace_hash,
        0,
        0,
        billing_init,
        2,
        EditSource::External,
    );

    // Delete `user_id` in `charge_user(user_id: u64, ...)` and type `account_id`
    ts += 400;
    let uid_pos = billing_doc.text().find("user_id: u64, amount").unwrap();
    push_doc_change(
        &mut records,
        &mut billing_doc,
        ts,
        &session_id,
        &workspace_hash,
        uid_pos,
        uid_pos + "user_id".len(),
        "",
        3,
        EditSource::User,
    );
    let mut cursor = uid_pos;
    for (idx, ch) in "account_id".chars().enumerate() {
        ts += if idx == 3 { 450 } else { 80 };
        let mut s = String::new();
        s.push(ch);
        let ver = 4 + idx as i64;
        push_doc_change(
            &mut records,
            &mut billing_doc,
            ts,
            &session_id,
            &workspace_hash,
            cursor,
            cursor,
            &s,
            ver,
            EditSource::User,
        );
        cursor += ch.len_utf8();
    }
    // Pause long enough to close coalesced event and trigger plan on `audit_log`
    ts += 1_500;
    let body_uid = billing_doc.text().find("user_id + fee").unwrap();
    records.push(TraceRecord {
        ts_ms: ts,
        session_id: session_id.clone(),
        workspace_hash: workspace_hash.clone(),
        kind: TraceEventKind::CursorMove {
            uri: billing_uri.clone(),
            offset: ByteOffset(body_uid),
            line: billing_doc.rope.byte_to_line(body_uid) as u32,
        },
    });
    ts += 400;
    push_doc_change(
        &mut records,
        &mut billing_doc,
        ts,
        &session_id,
        &workspace_hash,
        body_uid,
        body_uid + "user_id".len(),
        "account_id",
        20,
        EditSource::User,
    );

    // -------------------------------------------------------------------------
    // Trace 2: Added parameter (`timeout_ms: u64`) in `client.rs`
    // -------------------------------------------------------------------------
    ts += 5_000;
    let client_uri = DocumentUri::from("file:///workspace/src/client.rs");
    let client_init = concat!(
        "pub struct RequestOpts {\n",
        "    pub retries: u32,\n",
        "}\n\n",
        "pub fn fetch_data(url: &str) -> String {\n",
        "    format!(\"GET {}\", url)\n",
        "}\n",
    );
    let mut client_doc = Document::new(client_uri.clone(), None, "rust", 1, "");
    records.push(TraceRecord {
        ts_ms: ts,
        session_id: session_id.clone(),
        workspace_hash: workspace_hash.clone(),
        kind: TraceEventKind::DocOpen {
            uri: client_uri.clone(),
            language_id: "rust".into(),
            version: 1,
            sha256_hex: client_doc.sha256_hex(),
        },
    });
    ts += 50;
    push_doc_change(
        &mut records,
        &mut client_doc,
        ts,
        &session_id,
        &workspace_hash,
        0,
        0,
        client_init,
        2,
        EditSource::External,
    );
    ts += 500;
    let param_insert_pos = client_doc.text().find(") -> String").unwrap();
    let mut p_cur = param_insert_pos;
    for (idx, ch) in ", timeout_ms: u64".chars().enumerate() {
        ts += if idx == 4 { 450 } else { 75 };
        let mut s = String::new();
        s.push(ch);
        push_doc_change(
            &mut records,
            &mut client_doc,
            ts,
            &session_id,
            &workspace_hash,
            p_cur,
            p_cur,
            &s,
            3 + idx as i64,
            EditSource::User,
        );
        p_cur += ch.len_utf8();
    }

    // -------------------------------------------------------------------------
    // Trace 3: New function body (`parse_duration_ms`) in `time_util.rs`
    // -------------------------------------------------------------------------
    ts += 5_000;
    let time_uri = DocumentUri::from("file:///workspace/src/time_util.rs");
    let time_init = "pub fn parse_duration_ms(raw: &str) -> Option<u64> {\n}\n";
    let mut time_doc = Document::new(time_uri.clone(), None, "rust", 1, "");
    records.push(TraceRecord {
        ts_ms: ts,
        session_id: session_id.clone(),
        workspace_hash: workspace_hash.clone(),
        kind: TraceEventKind::DocOpen {
            uri: time_uri.clone(),
            language_id: "rust".into(),
            version: 1,
            sha256_hex: time_doc.sha256_hex(),
        },
    });
    ts += 50;
    push_doc_change(
        &mut records,
        &mut time_doc,
        ts,
        &session_id,
        &workspace_hash,
        0,
        0,
        time_init,
        2,
        EditSource::External,
    );
    ts += 400;
    let body_pos = time_doc.text().find("}\n").unwrap();
    // Insert newline first (triggers zero-wait NewLine), then type body char-by-char
    let body_text = "    raw.trim().strip_suffix(\"ms\")?.parse::<u64>().ok()\n";
    push_doc_change(
        &mut records,
        &mut time_doc,
        ts,
        &session_id,
        &workspace_hash,
        body_pos,
        body_pos,
        "\n",
        3,
        EditSource::User,
    );
    let mut b_cur = body_pos;
    for (idx, ch) in body_text.trim_end_matches('\n').chars().enumerate() {
        ts += if idx == 4 { 450 } else { 70 };
        let mut s = String::new();
        s.push(ch);
        push_doc_change(
            &mut records,
            &mut time_doc,
            ts,
            &session_id,
            &workspace_hash,
            b_cur,
            b_cur,
            &s,
            4 + idx as i64,
            EditSource::User,
        );
        b_cur += ch.len_utf8();
    }

    // Advance 5m10s later so the 5-minute retention check falls cleanly inside the trace window.
    ts += 310_000;
    records.push(TraceRecord {
        ts_ms: ts,
        session_id,
        workspace_hash,
        kind: TraceEventKind::CursorMove {
            uri: time_uri,
            offset: ByteOffset(0),
            line: 0,
        },
    });

    records
}

#[allow(clippy::too_many_arguments)]
fn push_doc_change(
    records: &mut Vec<TraceRecord>,
    doc: &mut Document,
    ts_ms: u64,
    session_id: &str,
    workspace_hash: &str,
    start_byte: usize,
    end_byte: usize,
    inserted: &str,
    version: i64,
    source: EditSource,
) {
    let s = doc.from_byte_offset(ByteOffset(start_byte), PositionEncoding::Utf8);
    let e = doc.from_byte_offset(ByteOffset(end_byte), PositionEncoding::Utf8);
    let delta = doc
        .apply_change(Some((s, e)), inserted, version, PositionEncoding::Utf8)
        .expect("synthetic delta valid");
    records.push(TraceRecord {
        ts_ms,
        session_id: session_id.to_owned(),
        workspace_hash: workspace_hash.to_owned(),
        kind: TraceEventKind::DocChange {
            uri: doc.uri.clone(),
            version,
            delta,
            source,
        },
    });
}

/// Scripts deterministic marker-span responses on `mock` matching the 3 synthetic traces
/// produced by [`generate_synthetic_traces`].
pub fn script_mock_for_synthetic_traces(mock: &MockBackend) {
    // 1) Rename `user_id` -> `account_id` in `charge_user`
    mock.script_by_substring(
        "pub fn charge_user(acc",
        MockScriptedResponse::text(concat!(
            "<span id=\"1\">\n",
            "pub struct Invoice {\n",
            "    pub account_id: u64,\n",
            "    pub amount_cents: u64,\n",
            "}\n\n",
            "pub fn charge_user(account_id: u64, amount: u64) -> u64 {\n",
            "</span>",
        )),
    );
    // Propagation plan site for `audit_log`
    mock.script_by_substring(
        "pub fn audit_log(user_id: u64)",
        MockScriptedResponse::text(concat!(
            "<span id=\"1\">\n",
            "pub fn audit_log(account_id: u64) -> String {\n",
            "    format!(\"user={}\", account_id)\n",
            "}\n",
            "</span>",
        )),
    );
    // 2) Added parameter `timeout_ms: u64` in `client.rs`
    mock.script_by_substring(
        "pub fn fetch_data(url: &str, tim",
        MockScriptedResponse::text(concat!(
            "<span id=\"1\">\n",
            "pub struct RequestOpts {\n",
            "    pub retries: u32,\n",
            "}\n\n",
            "pub fn fetch_data(url: &str, timeout_ms: u64) -> String {\n",
            "</span>",
        )),
    );
    // 3) New function body `parse_duration_ms` in `time_util.rs`
    mock.script_by_substring(
        "pub fn parse_duration_ms(raw: &str) -> Option<u64> {\n    ",
        MockScriptedResponse::text(concat!(
            "<span id=\"1\">\n",
            "pub fn parse_duration_ms(raw: &str) -> Option<u64> {\n",
            "    raw.trim().strip_suffix(\"ms\")?.parse::<u64>().ok()\n",
            "}\n",
            "</span>",
        )),
    );
}

/// Convenience constructor returning a [`MockBackend`] pre-scripted for [`generate_synthetic_traces`].
pub fn synthetic_mock_backend(
    profile: MockProfile,
    seed: u64,
    clock: Arc<VirtualClock>,
) -> Arc<MockBackend> {
    let mock = MockBackend::with_virtual_clock(profile, seed, clock);
    script_mock_for_synthetic_traces(&mock);
    Arc::new(mock)
}

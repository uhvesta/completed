//! Algorithms 9 & 10: Model cascade routing, consent & quota enforcement,
//! streaming execution with `CancellationToken`, and speculative depth-1 helper.

use std::collections::HashSet;
use std::sync::Arc;

use futures_util::StreamExt;
use tabd_backends::{BackendAdapter, BackendError, WarmRequest};
use tabd_core::{
    validate_local_only_url, BackendCapabilities, Clock, ConsentStore, Document, DocumentUri,
    ModelTier, PricingConfig, QuotaExceeded, QuotaSnapshot, QuotaTracker, RequestId, Suggestion,
    SuggestionOrigin, TokenUsage, TraceEventKind, TraceRecord, TraceSink,
};
use tokio_util::sync::CancellationToken;

use crate::prompt::BuiltPrompt;
use crate::stream_diff::{StreamProcessor, StreamUpdate};

/// Result of checking consent, local-only policy, and quota before calling a backend.
#[derive(Debug, Clone)]
pub enum DispatchGate {
    Allowed,
    ConsentRequired {
        backend_id: String,
        endpoint: String,
        summary: String,
    },
    QuotaCacheOnly {
        snapshot: QuotaSnapshot,
    },
    LocalOnlyBlocked {
        endpoint: String,
    },
}

/// Enforces `local_only`, `ConsentStore`, and `QuotaTracker` before any backend call.
pub fn check_dispatch_gate(
    backend: &dyn BackendAdapter,
    local_only: bool,
    require_egress_consent: bool,
    workspace_hash: &str,
    consent: &ConsentStore,
    quota: &QuotaTracker,
) -> DispatchGate {
    let endpoint = backend.endpoint_summary();
    if local_only && !backend.is_local() && validate_local_only_url(endpoint).is_err() {
        return DispatchGate::LocalOnlyBlocked {
            endpoint: endpoint.to_owned(),
        };
    }

    if require_egress_consent
        && !backend.is_local()
        && !consent.is_approved(workspace_hash, backend.id(), endpoint)
    {
        return DispatchGate::ConsentRequired {
            backend_id: backend.id().to_owned(),
            endpoint: endpoint.to_owned(),
            summary: format!(
                "Allow tabd to send code context for workspace {workspace_hash} to hosted backend '{}' ({endpoint})?",
                backend.id()
            ),
        };
    }

    match quota.check_budget(backend.id()) {
        Ok(_) => DispatchGate::Allowed,
        Err(QuotaExceeded { snapshot, .. }) => DispatchGate::QuotaCacheOnly { snapshot },
    }
}

/// Outcome of driving a streaming completion request to completion or cancellation.
#[derive(Debug, Clone)]
pub enum StreamExecutionResult {
    Completed {
        suggestions: Vec<Suggestion>,
        early_hunks: Vec<Suggestion>,
        usage: TokenUsage,
    },
    NoEdit {
        usage: TokenUsage,
    },
    Discarded(String),
    Cancelled,
    CancelledStale,
    BackendFailed(String),
}

/// Billing and telemetry metadata attached to a backend request for `QuotaUsage` tracing.
#[derive(Debug, Clone, Default)]
pub struct RequestBillingMeta {
    pub model: String,
    pub role: String,
    pub language: Option<String>,
    pub pricing: PricingConfig,
}

/// Executes a [`BuiltPrompt`] against `backend`, feeding [`StreamProcessor`] chunk-by-chunk
/// and honouring `cancel` within 1 event-loop turn.
#[allow(clippy::too_many_arguments)]
pub async fn execute_streaming_request(
    backend: &Arc<dyn BackendAdapter>,
    built: &BuiltPrompt,
    doc: &Document,
    cursor_byte: tabd_core::ByteOffset,
    cursor_line: u32,
    initial_modified_lines: HashSet<(DocumentUri, u32)>,
    starting_suggestion_id: u64,
    clock: &Arc<dyn Clock>,
    quota: &QuotaTracker,
    trace_sink: &Arc<dyn TraceSink>,
    session_id: &str,
    workspace_hash: &str,
    cancel: CancellationToken,
) -> StreamExecutionResult {
    let billing = RequestBillingMeta::default();
    execute_streaming_request_with_meta(
        backend,
        built,
        doc,
        cursor_byte,
        cursor_line,
        initial_modified_lines,
        starting_suggestion_id,
        &billing,
        clock,
        quota,
        trace_sink,
        session_id,
        workspace_hash,
        cancel,
    )
    .await
}

/// Executes a [`BuiltPrompt`] against `backend` with explicit [`RequestBillingMeta`] for cost
/// accounting and enriched `QuotaUsage` tracing.
#[allow(clippy::too_many_arguments)]
pub async fn execute_streaming_request_with_meta(
    backend: &Arc<dyn BackendAdapter>,
    built: &BuiltPrompt,
    doc: &Document,
    cursor_byte: tabd_core::ByteOffset,
    cursor_line: u32,
    initial_modified_lines: HashSet<(DocumentUri, u32)>,
    starting_suggestion_id: u64,
    billing: &RequestBillingMeta,
    clock: &Arc<dyn Clock>,
    quota: &QuotaTracker,
    trace_sink: &Arc<dyn TraceSink>,
    session_id: &str,
    workspace_hash: &str,
    cancel: CancellationToken,
) -> StreamExecutionResult {
    let start_ms = clock.now_ms();
    let caps: BackendCapabilities = backend.capabilities().clone();
    let stream_res = tokio::select! {
        biased;
        _ = cancel.cancelled() => return StreamExecutionResult::Cancelled,
        res = backend.stream_complete(built.request.clone(), cancel.clone()) => res,
    };

    let mut stream = match stream_res {
        Ok(s) => s,
        Err(BackendError::Cancelled) => return StreamExecutionResult::Cancelled,
        Err(e) => return StreamExecutionResult::BackendFailed(e.to_string()),
    };

    let mut proc = StreamProcessor::new(
        built,
        caps,
        doc.uri.clone(),
        doc.version,
        doc.sha256,
        cursor_byte,
        cursor_line,
        initial_modified_lines,
        clock.now_ms(),
        starting_suggestion_id,
    );

    let mut early_hunks = Vec::new();

    loop {
        let next_item = tokio::select! {
            biased;
            _ = cancel.cancelled() => return StreamExecutionResult::Cancelled,
            item = stream.next() => item,
        };

        let Some(event_res) = next_item else {
            return StreamExecutionResult::Discarded("stream ended without Completed event".to_owned());
        };

        let event = match event_res {
            Ok(ev) => ev,
            Err(BackendError::Cancelled) => return StreamExecutionResult::Cancelled,
            Err(e) => return StreamExecutionResult::BackendFailed(e.to_string()),
        };

        match proc.push_event(event) {
            StreamUpdate::Pending => {}
            StreamUpdate::EarlyHunk { suggestion } => {
                early_hunks.push(suggestion);
            }
            StreamUpdate::Completed { suggestions, usage } => {
                let latency_ms = Some(clock.now_ms().saturating_sub(start_ms));
                record_quota_and_trace(
                    backend.id(),
                    &usage,
                    billing,
                    latency_ms,
                    clock,
                    quota,
                    trace_sink,
                    session_id,
                    workspace_hash,
                );
                return StreamExecutionResult::Completed {
                    suggestions,
                    early_hunks,
                    usage,
                };
            }
            StreamUpdate::NoEdit { usage } => {
                let latency_ms = Some(clock.now_ms().saturating_sub(start_ms));
                record_quota_and_trace(
                    backend.id(),
                    &usage,
                    billing,
                    latency_ms,
                    clock,
                    quota,
                    trace_sink,
                    session_id,
                    workspace_hash,
                );
                return StreamExecutionResult::NoEdit { usage };
            }
            StreamUpdate::Discarded(reason) => {
                return StreamExecutionResult::Discarded(reason);
            }
            StreamUpdate::CancelledStale => {
                cancel.cancel();
                return StreamExecutionResult::CancelledStale;
            }
        }
    }
}

/// Sends a zero-output prefix-warming request when `backend.capabilities().warm` is true.
#[allow(clippy::too_many_arguments)]
pub async fn execute_warm_request(
    backend: &Arc<dyn BackendAdapter>,
    req: WarmRequest,
    clock: &Arc<dyn Clock>,
    quota: &QuotaTracker,
    trace_sink: &Arc<dyn TraceSink>,
    session_id: &str,
    workspace_hash: &str,
    cancel: CancellationToken,
) -> Result<Option<TokenUsage>, BackendError> {
    let billing = RequestBillingMeta {
        role: "warm".to_owned(),
        ..Default::default()
    };
    execute_warm_request_with_meta(
        backend,
        req,
        &billing,
        clock,
        quota,
        trace_sink,
        session_id,
        workspace_hash,
        cancel,
    )
    .await
}

/// Sends a zero-output prefix-warming request with explicit [`RequestBillingMeta`] for cost
/// accounting and enriched `QuotaUsage` tracing.
#[allow(clippy::too_many_arguments)]
pub async fn execute_warm_request_with_meta(
    backend: &Arc<dyn BackendAdapter>,
    req: WarmRequest,
    billing: &RequestBillingMeta,
    clock: &Arc<dyn Clock>,
    quota: &QuotaTracker,
    trace_sink: &Arc<dyn TraceSink>,
    session_id: &str,
    workspace_hash: &str,
    cancel: CancellationToken,
) -> Result<Option<TokenUsage>, BackendError> {
    if !backend.capabilities().warm {
        return Ok(None);
    }
    let start_ms = clock.now_ms();
    let usage_opt = backend.warm_cache(req, cancel).await?;
    if let Some(ref usage) = usage_opt {
        let latency_ms = Some(clock.now_ms().saturating_sub(start_ms));
        record_quota_and_trace(
            backend.id(),
            usage,
            billing,
            latency_ms,
            clock,
            quota,
            trace_sink,
            session_id,
            workspace_hash,
        );
    }
    Ok(usage_opt)
}

/// Enforces the display invariant: a deep-tier suggestion must NEVER replace an
/// already-visible fast-tier suggestion.
pub fn deep_allowed_to_display(active_suggestion: Option<&Suggestion>) -> bool {
    !active_suggestion.is_some_and(|s| s.tier == ModelTier::Fast)
}

/// Returns the token output cap for automatic fast requests vs deep/on-demand requests.
pub fn effective_max_tokens(
    tier: ModelTier,
    is_manual_or_widen: bool,
    caps: &BackendCapabilities,
) -> usize {
    if is_manual_or_widen || tier == ModelTier::Deep {
        caps.max_output_tokens.max(512)
    } else {
        caps.max_output_tokens.clamp(1, 320)
    }
}

/// Marks a newly completed suggestion's origin as `Speculative` if depth == 1.
pub fn finalize_speculative(mut s: Suggestion) -> Suggestion {
    s.origin = SuggestionOrigin::Speculative;
    s
}

/// Allocates a new `RequestId` from a monotonic counter.
pub fn next_request_id(counter: &mut u64) -> RequestId {
    let id = RequestId(*counter);
    *counter += 1;
    id
}

#[allow(clippy::too_many_arguments)]
fn record_quota_and_trace(
    backend_id: &str,
    usage: &TokenUsage,
    billing: &RequestBillingMeta,
    latency_ms: Option<u64>,
    clock: &Arc<dyn Clock>,
    quota: &QuotaTracker,
    trace_sink: &Arc<dyn TraceSink>,
    session_id: &str,
    workspace_hash: &str,
) {
    let breakdown = billing.pricing.compute_cost(usage);
    quota.record_usage_with_pricing(backend_id, usage, &billing.pricing);
    let snap = quota.snapshot(backend_id);
    trace_sink.record(TraceRecord {
        ts_ms: clock.now_ms(),
        session_id: session_id.to_owned(),
        workspace_hash: workspace_hash.to_owned(),
        kind: TraceEventKind::QuotaUsage {
            backend_id: backend_id.to_owned(),
            model: billing.model.clone(),
            role: billing.role.clone(),
            language: billing.language.clone(),
            usage: usage.clone(),
            cost_usd: breakdown.total_usd,
            cache_savings_usd: breakdown.cache_savings_usd,
            latency_ms,
            is_cache_hit: usage.cached_input_tokens > 0,
            requests_in_hour: snap.requests_last_hour,
            tokens_today: snap.tokens_today,
        },
    });
}

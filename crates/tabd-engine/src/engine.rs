//! Coordinator & actor-style state machine (`TabdEngine`) tying together session state,
//! coalescing, context/BM25 retrieval, prompt building, streaming diff, fail-closed cache,
//! propagation plans, 3-stage filter, trigger policy, quota, consent, and trace sink.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tabd_backends::{mock::canonical_prompt_text, BackendAdapter};
use tabd_core::{
    hash_bytes, BackendCapabilities, BackendConfig, ByteOffset, Clock, Config, ConfigError,
    ConsentError, ConsentStore, DefaultSecretGuard, DiagnosticItem, DiagnosticSeverity, Document,
    DocumentUri, EditEvent, EditSource, EffectiveConfig, IgnorePolicy, IgnorePolicyError, LineCol,
    LineRange, ModelTier, Outcome, Plan, PlanId, PositionEncoding, PricingConfig, PromptFormat,
    QuotaLimits, QuotaSnapshot, QuotaTracker, ReasoningEffort, SecretBlockedError, SecretGuard,
    Suggestion, TraceEventKind, TraceRecord, TraceSink, TriggerPreset,
};
use thiserror::Error;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::cache::{
    apply_suggestion_to_doc_clone, CacheDeltaOutcome, InFlightRequest, SuggestionCache,
};
use crate::cascade::{
    check_dispatch_gate, deep_allowed_to_display, effective_max_tokens,
    execute_streaming_request_with_meta, execute_warm_request_with_meta, finalize_speculative,
    next_request_id, DispatchGate, RequestBillingMeta, StreamExecutionResult,
};
use crate::coalescer::EditCoalescer;
use crate::context::{Bm25Index, ContextEngine};
use crate::filter::{FilterContext, FilterDecision, SuggestionFilter};
use crate::plan::{
    BulkAcceptError, BulkPlanPreview, PlanDeltaEffect, PlanQueue, PlanRejectOutcome,
    PropagationPlanner,
};
use crate::prompt::{PromptBuilder, PromptError};
use crate::scope::{IndentBraceScopeResolver, ScopeResolver};
use crate::session::{uri_to_path, DocumentStore, SessionError, SessionState};
use crate::trigger::{is_cursor_mid_identifier, RequestScope, TriggerAction, TriggerPolicy, TriggerReason};

/// Errors returned by [`TabdEngine`] public methods.
#[derive(Debug, Error)]
pub enum EngineError {
    #[error("configuration error: {0}")]
    Config(#[from] ConfigError),

    #[error("session error: {0}")]
    Session(#[from] SessionError),

    #[error("ignore policy error: {0}")]
    IgnorePolicy(#[from] IgnorePolicyError),

    #[error("consent store error: {0}")]
    Consent(#[from] ConsentError),

    #[error("prompt error: {0}")]
    Prompt(#[from] PromptError),

    #[error("outgoing prompt blocked by secret guard: {0}")]
    SecretBlocked(#[from] SecretBlockedError),

    #[error("bulk plan accept error: {0}")]
    BulkAccept(#[from] BulkAcceptError),

    #[error("unknown plan id {0:?}")]
    UnknownPlan(PlanId),

    #[error("local_only=true forbids hosted endpoint '{0}'")]
    LocalOnlyViolation(String),
}

/// Action requested by an editor client on an active [`Plan`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PlanActionKind {
    JumpToStep,
    AcceptStep,
    RejectStep,
    PreviewPlan,
    AcceptPlan,
    DismissPlan,
}

/// Outbound events produced by [`TabdEngine`] for `tabd-protocol` or `tabd-eval`.
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum EngineEvent {
    Suggestion(Suggestion),
    ClearSuggestion {
        uri: DocumentUri,
        reason: String,
    },
    Plan(Plan),
    ConsentRequired {
        backend_id: String,
        endpoint: String,
        summary: String,
    },
    StatusUpdate(StatusSnapshot),
    NoEdit {
        uri: DocumentUri,
        reason: TriggerReason,
    },
}

/// Per-backend runtime status snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BackendStatus {
    pub id: String,
    pub endpoint: String,
    pub is_local: bool,
    pub cache_only: bool,
    pub quota: QuotaSnapshot,
}

/// Engine-wide status snapshot exposed via `tabd status` / `tabd/statusUpdate`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatusSnapshot {
    pub session_id: String,
    pub workspace_hash: String,
    pub local_only: bool,
    #[serde(default)]
    pub consent_approved: bool,
    pub trigger_preset: TriggerPreset,
    pub active_uri: Option<DocumentUri>,
    pub has_active_suggestion: bool,
    pub active_plan_id: Option<PlanId>,
    pub cache_hits: u64,
    pub total_requests: u64,
    #[serde(default)]
    pub session_cost_usd: f64,
    #[serde(default)]
    pub session_cache_savings_usd: f64,
    #[serde(default)]
    pub total_input_tokens: u64,
    #[serde(default)]
    pub total_cached_input_tokens: u64,
    #[serde(default)]
    pub total_output_tokens: u64,
    pub fast_backend: Option<BackendStatus>,
    pub deep_backend: Option<BackendStatus>,
}

/// Core completion, next-edit, type-through cache, and propagation coordinator.
pub struct TabdEngine {
    config: Config,
    clock: Arc<dyn Clock>,
    trace_sink: Arc<dyn TraceSink>,
    session: SessionState,
    coalescer: EditCoalescer,
    scope_resolver: Box<dyn ScopeResolver>,
    context_engine: ContextEngine,
    prompt_builder: PromptBuilder,
    cache: SuggestionCache,
    planner: PropagationPlanner,
    plan_queue: PlanQueue,
    filter: SuggestionFilter,
    trigger: TriggerPolicy,
    quota: QuotaTracker,
    consent: ConsentStore,
    ignore: IgnorePolicy,
    secret_guard: Box<dyn SecretGuard>,

    fast_backend: Option<Arc<dyn BackendAdapter>>,
    deep_backend: Option<Arc<dyn BackendAdapter>>,
    models: HashMap<String, Arc<dyn BackendAdapter>>,

    workspace_session_id: String,
    workspace_hash: String,
    next_request_seq: u64,
    next_suggestion_seq: u64,
    in_flight_cancel: Option<CancellationToken>,

    recent_accept_count: u16,
    recent_reject_count: u16,
    last_edit_was_deletion: bool,
    total_requests: u64,
    last_bulk_preview: Option<BulkPlanPreview>,
}

impl TabdEngine {
    /// Constructs a new [`TabdEngine`] from `config`, `clock`, optional `fast`/`deep` backends,
    /// `trace_sink`, and optional `workspace_root`.
    pub fn new(
        config: Config,
        clock: Arc<dyn Clock>,
        fast_backend: Option<Arc<dyn BackendAdapter>>,
        deep_backend: Option<Arc<dyn BackendAdapter>>,
        trace_sink: Arc<dyn TraceSink>,
        workspace_root: Option<&Path>,
    ) -> Result<Self, EngineError> {
        config.validate()?;

        let ignore = IgnorePolicy::new(
            workspace_root,
            &config.security.extra_ignore_globs,
            config.security.max_file_bytes,
        )?;

        let consent = match &config.security.consent_store_path {
            Some(path) => ConsentStore::load_or_default(path.clone())?,
            None => ConsentStore::in_memory(),
        };

        let quota = QuotaTracker::new(clock.clone());
        if let (Some(b), Some(cfg)) = (&fast_backend, &config.fast) {
            quota.configure_backend(
                b.id(),
                QuotaLimits {
                    requests_per_hour: cfg
                        .requests_per_hour
                        .or(config.security.default_requests_per_hour),
                    tokens_per_day: cfg
                        .tokens_per_day
                        .or(config.security.default_tokens_per_day),
                },
            );
        }
        if let (Some(b), Some(cfg)) = (&deep_backend, &config.deep) {
            quota.configure_backend(
                b.id(),
                QuotaLimits {
                    requests_per_hour: cfg
                        .requests_per_hour
                        .or(config.security.default_requests_per_hour),
                    tokens_per_day: cfg
                        .tokens_per_day
                        .or(config.security.default_tokens_per_day),
                },
            );
        }

        let workspace_hash = compute_workspace_hash(workspace_root);
        let workspace_session_id = Uuid::new_v4().to_string();

        let coalescer = EditCoalescer::new(
            config.context.history_max_events,
            config.context.history_max_tokens,
        );
        let filter = SuggestionFilter::from_config(&config.filter);
        let session = SessionState::new(PositionEncoding::Utf16, config.context.recent_files_limit);

        Ok(Self {
            config,
            clock,
            trace_sink,
            session,
            coalescer,
            scope_resolver: Box::new(IndentBraceScopeResolver::new()),
            context_engine: ContextEngine::new(None),
            prompt_builder: PromptBuilder::new(),
            cache: SuggestionCache::new(),
            planner: PropagationPlanner::new(),
            plan_queue: PlanQueue::new(),
            filter,
            trigger: TriggerPolicy::new(),
            quota,
            consent,
            ignore,
            secret_guard: Box::new(DefaultSecretGuard::new()),
            fast_backend,
            deep_backend,
            models: HashMap::new(),
            workspace_session_id,
            workspace_hash,
            next_request_seq: 1,
            next_suggestion_seq: 1,
            in_flight_cancel: None,
            recent_accept_count: 0,
            recent_reject_count: 0,
            last_edit_was_deletion: false,
            total_requests: 0,
            last_bulk_preview: None,
        })
    }

    pub fn with_consent_store(mut self, store: ConsentStore) -> Self {
        self.consent = store;
        self
    }

    pub fn with_secret_guard(mut self, guard: Box<dyn SecretGuard>) -> Self {
        self.secret_guard = guard;
        self
    }

    pub fn with_workspace_index(mut self, index: Bm25Index) -> Self {
        self.context_engine.set_workspace_index(Some(index));
        self
    }

    pub fn set_workspace_index(&mut self, index: Bm25Index) {
        self.context_engine.set_workspace_index(Some(index));
    }

    pub fn with_scope_resolver(mut self, resolver: Box<dyn ScopeResolver>) -> Self {
        self.scope_resolver = resolver;
        self
    }

    /// Registers named model adapters (`[models.<name>]`) on this engine and configures their quotas.
    pub fn with_named_models(
        mut self,
        models: HashMap<String, Arc<dyn BackendAdapter>>,
    ) -> Self {
        for (name, backend) in &models {
            if let Some(cfg) = self.config.models.get(name) {
                self.quota.configure_backend(
                    backend.id(),
                    QuotaLimits {
                        requests_per_hour: cfg
                            .requests_per_hour
                            .or(self.config.security.default_requests_per_hour),
                        tokens_per_day: cfg
                            .tokens_per_day
                            .or(self.config.security.default_tokens_per_day),
                    },
                );
            }
        }
        self.models = models;
        self
    }

    /// Returns the registered named model adapters.
    pub fn named_models(&self) -> &HashMap<String, Arc<dyn BackendAdapter>> {
        &self.models
    }

    pub fn set_position_encoding(&mut self, enc: PositionEncoding) {
        self.session.set_position_encoding(enc);
    }

    pub fn session(&self) -> &SessionState {
        &self.session
    }

    pub fn coalescer(&self) -> &EditCoalescer {
        &self.coalescer
    }

    pub fn cache(&self) -> &SuggestionCache {
        &self.cache
    }

    pub fn plan_queue(&self) -> &PlanQueue {
        &self.plan_queue
    }

    pub fn context_engine(&self) -> &ContextEngine {
        &self.context_engine
    }

    pub fn trigger_policy(&self) -> &TriggerPolicy {
        &self.trigger
    }

    pub fn quota(&self) -> &QuotaTracker {
        &self.quota
    }

    pub fn consent(&self) -> &ConsentStore {
        &self.consent
    }

    pub fn last_bulk_preview(&self) -> Option<&BulkPlanPreview> {
        self.last_bulk_preview.as_ref()
    }

    /// Cancels any active in-flight model stream within 1 turn.
    pub fn cancel_in_flight(&mut self) {
        if let Some(tok) = self.in_flight_cancel.take() {
            tok.cancel();
        }
    }

    /// Handles `textDocument/didOpen`.
    pub async fn did_open(
        &mut self,
        uri: DocumentUri,
        path: Option<std::path::PathBuf>,
        language_id: impl Into<String>,
        version: i64,
        text: &str,
    ) -> Result<Vec<EngineEvent>, EngineError> {
        let now_ms = self.clock.now_ms();
        let closed_prior = self.coalescer.on_active_file_change(&uri);
        let path_ignored = path
            .as_deref()
            .is_some_and(|p| self.ignore.is_path_ignored(p).is_some());
        let doc_ignored = path_ignored || self.is_doc_ignored(&uri, text.as_bytes());
        let (lang_id, sha_hex) = {
            let doc = self
                .session
                .open_document(uri.clone(), path, language_id, version, text);
            (doc.language_id.clone(), doc.sha256_hex())
        };

        if !doc_ignored {
            self.context_engine
                .on_document_updated(&uri, text, &self.ignore, now_ms, false);
            self.record_trace(TraceEventKind::DocOpen {
                uri: uri.clone(),
                language_id: lang_id,
                version,
                sha256_hex: sha_hex,
            });
        }

        let mut events = Vec::new();
        if let Some(closed) = closed_prior {
            self.on_edit_event_closed(&closed, &mut events).await?;
        }
        Ok(events)
    }

    /// Queues an edit classification hint (`"undo" | "redo" | "external"`).
    pub fn classify_edit(
        &mut self,
        uri: DocumentUri,
        version: Option<i64>,
        source: &str,
    ) -> Result<(), EngineError> {
        self.session.classify_next_edit(uri, version, source)?;
        Ok(())
    }

    /// Pops a queued edit classification hint once for a multi-change `didChange` batch.
    pub fn take_edit_source(&mut self, uri: &DocumentUri, version: i64) -> Option<EditSource> {
        self.session.pop_classification(uri, version)
    }

    /// Handles `textDocument/didChange`.
    pub async fn did_change(
        &mut self,
        uri: DocumentUri,
        version: i64,
        range: Option<(LineCol, LineCol)>,
        text: &str,
        source_hint: Option<EditSource>,
    ) -> Result<Vec<EngineEvent>, EngineError> {
        self.did_change_inner(uri, version, range, text, source_hint, None)
            .await
    }

    async fn did_change_inner(
        &mut self,
        uri: DocumentUri,
        version: i64,
        range: Option<(LineCol, LineCol)>,
        text: &str,
        source_hint: Option<EditSource>,
        cursor_override: Option<LineCol>,
    ) -> Result<Vec<EngineEvent>, EngineError> {
        let now_ms = self.clock.now_ms();
        let change = self
            .session
            .apply_change(&uri, range, text, version, source_hint)?;

        if let Some(cursor_after) = cursor_override {
            let multi = self.session.multi_cursor_count(&uri);
            let menu = self.session.is_completion_menu_open(&uri);
            let focused = self.session.is_focused(&uri);
            let _ = self.session.update_context(
                &uri,
                Some(cursor_after),
                None,
                None,
                multi,
                menu,
                focused,
                None,
            );
        }

        let doc_after = self
            .session
            .get(&uri)
            .ok_or_else(|| SessionError::DocumentNotOpen(uri.clone()))?
            .clone();
        let doc_ignored = self.is_doc_ignored(&uri, doc_after.text().as_bytes());

        if !doc_ignored {
            self.context_engine.on_document_updated(
                &uri,
                &doc_after.text(),
                &self.ignore,
                now_ms,
                true,
            );
            self.record_trace(TraceEventKind::DocChange {
                uri: uri.clone(),
                version,
                delta: change.delta.clone(),
                source: change.source,
            });
        }

        let mut events = Vec::new();

        // UndoRedo handling: detect UndoneAfterAccept, never trigger model request.
        if change.source == EditSource::UndoRedo {
            self.cancel_in_flight();
            self.trigger.clear_pause_timer();
            if let Some(undone_id) = change.undone_suggestion_id {
                self.recent_reject_count = self.recent_reject_count.saturating_add(1);
                let outcome = Outcome::UndoneAfterAccept {
                    suggestion_id: undone_id,
                    ts_ms: now_ms,
                };
                if !doc_ignored {
                    self.record_trace(TraceEventKind::Outcome(outcome));
                }
            }
            if matches!(
                self.cache.on_user_delta(&uri, &doc_after, &change.delta, change.source, now_ms),
                CacheDeltaOutcome::InvalidateAndHide
            ) {
                events.push(EngineEvent::ClearSuggestion {
                    uri: uri.clone(),
                    reason: "undo/redo".to_owned(),
                });
            }
            if !doc_ignored {
                let _ = self.coalescer.record_edit(
                    &uri,
                    &change.doc_before,
                    &doc_after,
                    &change.delta,
                    change.source,
                    now_ms,
                );
            }
            self.update_plan_on_delta(&uri, &doc_after, &change.delta, &mut events);
            return Ok(events);
        }

        // External edit handling: mutate rope (already done), drop overlapping suggestions/plan steps,
        // never record as user intent and never fire requests.
        if change.source == EditSource::External {
            self.cancel_in_flight();
            self.trigger.clear_pause_timer();
            if matches!(
                self.cache.on_user_delta(&uri, &doc_after, &change.delta, change.source, now_ms),
                CacheDeltaOutcome::InvalidateAndHide
            ) {
                events.push(EngineEvent::ClearSuggestion {
                    uri: uri.clone(),
                    reason: "external edit".to_owned(),
                });
            }
            if !doc_ignored {
                let _ = self.coalescer.record_edit(
                    &uri,
                    &change.doc_before,
                    &doc_after,
                    &change.delta,
                    change.source,
                    now_ms,
                );
            }
            self.update_plan_on_delta(&uri, &doc_after, &change.delta, &mut events);
            return Ok(events);
        }

        if doc_ignored {
            self.trigger.clear_pause_timer();
            if self.cache.active().is_some_and(|s| s.uri == uri) {
                self.cache.invalidate();
                events.push(EngineEvent::ClearSuggestion {
                    uri: uri.clone(),
                    reason: "ignored file".to_owned(),
                });
            }
            self.update_plan_on_delta(&uri, &doc_after, &change.delta, &mut events);
            return Ok(events);
        }

        self.last_edit_was_deletion =
            !change.delta.removed_text.is_empty() && change.delta.inserted_text.is_empty();

        // Update coalescer and check if a previous pending event just closed.
        let closed_event = self.coalescer.record_edit(
            &uri,
            &change.doc_before,
            &doc_after,
            &change.delta,
            change.source,
            now_ms,
        );
        if let Some(closed) = closed_event {
            self.on_edit_event_closed(&closed, &mut events).await?;
        }

        // Update active plan re-anchoring / invalidation / clear on origin divergence.
        self.update_plan_on_delta(&uri, &doc_after, &change.delta, &mut events);

        // Check multi-cursor gating before serving or triggering anything.
        let multi_cursor = self.session.multi_cursor_count(&uri);
        if multi_cursor > 1 {
            self.cancel_in_flight();
            self.cache.invalidate();
            self.trigger.clear_pause_timer();
            events.push(EngineEvent::ClearSuggestion {
                uri,
                reason: "multi-cursor".to_owned(),
            });
            return Ok(events);
        }

        // Feed delta into fail-closed SuggestionCache (type-through / EditorAutoInsert).
        let cache_outcome =
            self.cache
                .on_user_delta(&uri, &doc_after, &change.delta, change.source, now_ms);
        let served_from_cache = match cache_outcome {
            CacheDeltaOutcome::Advance(s) => {
                if !self.session.is_completion_menu_open(&uri) {
                    events.push(EngineEvent::Suggestion(s));
                }
                true
            }
            CacheDeltaOutcome::ConsumedAll {
                promoted_speculative,
            } => {
                if let Some(spec) = promoted_speculative {
                    if !self.session.is_completion_menu_open(&uri) {
                        events.push(EngineEvent::Suggestion(spec));
                    }
                    true
                } else {
                    events.push(EngineEvent::ClearSuggestion {
                        uri: uri.clone(),
                        reason: "consumed".to_owned(),
                    });
                    false
                }
            }
            CacheDeltaOutcome::InvalidateAndHide => {
                events.push(EngineEvent::ClearSuggestion {
                    uri: uri.clone(),
                    reason: "diverged".to_owned(),
                });
                false
            }
            CacheDeltaOutcome::NoActive => false,
        };

        // Update TriggerPolicy cadence & check if zero-wait / Eager trigger fires.
        let eff = self.effective_for_doc(&doc_after);
        if !eff.enabled || doc_ignored || self.session.is_completion_menu_open(&uri) {
            return Ok(events);
        }

        let cursor = self
            .session
            .cursor(&uri)
            .unwrap_or(change.delta.cursor_hint);
        let mid_id = is_cursor_mid_identifier(&doc_after, cursor);
        let is_newline = change.delta.inserted_text.contains('\n');

        if let Some(reason) = self.trigger.on_keystroke(
            now_ms,
            eff.trigger_preset,
            change.source,
            multi_cursor,
            mid_id,
            is_newline,
        ) {
            if !served_from_cache {
                self.dispatch_fast_request(&uri, reason, RequestScope::EditableWindow, false, &mut events)
                    .await?;
            }
        }

        Ok(events)
    }

    /// Handles `EditorInsertedText` signal (auto-closed brackets/quotes ahead of cursor).
    pub async fn editor_inserted_text(
        &mut self,
        uri: DocumentUri,
        version: i64,
        range: (LineCol, LineCol),
        text: &str,
        cursor_after: LineCol,
    ) -> Result<Vec<EngineEvent>, EngineError> {
        self.did_change_inner(
            uri,
            version,
            Some(range),
            text,
            Some(EditSource::EditorAutoInsert),
            Some(cursor_after),
        )
        .await
    }

    /// Handles `textDocument/didClose`.
    pub fn did_close(&mut self, uri: &DocumentUri) -> Vec<EngineEvent> {
        self.cancel_in_flight();
        self.session.close_document(uri);
        let mut events = Vec::new();
        if self.cache.active().is_some_and(|s| &s.uri == uri) {
            self.cache.invalidate();
            events.push(EngineEvent::ClearSuggestion {
                uri: uri.clone(),
                reason: "document closed".to_owned(),
            });
        }
        events
    }

    /// Handles `ContextUpdate` (cursor move, selection, visible range, multi-cursor, menu, focus).
    #[allow(clippy::too_many_arguments)]
    pub async fn update_context(
        &mut self,
        uri: DocumentUri,
        cursor: Option<LineCol>,
        selection: Option<(LineCol, LineCol)>,
        visible_range: Option<(LineCol, LineCol)>,
        multi_cursor_count: usize,
        completion_menu_open: bool,
        focused: bool,
        mode: Option<String>,
    ) -> Result<Vec<EngineEvent>, EngineError> {
        let prev_active = self.session.active_uri().cloned();
        let prev_line = self.session.cursor_line(&uri);

        self.session.update_context(
            &uri,
            cursor,
            selection,
            visible_range,
            multi_cursor_count,
            completion_menu_open,
            focused,
            mode,
        )?;

        let mut events = Vec::new();

        if multi_cursor_count > 1 {
            self.cancel_in_flight();
            self.cache.invalidate();
            self.trigger.clear_pause_timer();
            events.push(EngineEvent::ClearSuggestion {
                uri,
                reason: "multi-cursor".to_owned(),
            });
            return Ok(events);
        }

        if focused && prev_active.as_ref() != Some(&uri) {
            if let Some(closed) = self.coalescer.on_active_file_change(&uri) {
                self.on_edit_event_closed(&closed, &mut events).await?;
            }
            // Zero-output warming on file focus.
            let _ = self.warm_active().await;
        }

        if let (Some(new_line), Some(offset)) = (
            self.session.cursor_line(&uri),
            self.session.cursor(&uri),
        ) {
            self.record_trace(TraceEventKind::CursorMove {
                uri: uri.clone(),
                offset,
                line: new_line,
            });
            if let Some(closed) = self.coalescer.on_cursor_move(&uri, new_line) {
                self.on_edit_event_closed(&closed, &mut events).await?;
            }
            // CursorJump zero-wait trigger if cursor moved > 8 lines without a pending menu.
            if prev_line.is_some_and(|p| p.abs_diff(new_line) > 8) && !completion_menu_open {
                let eff_enabled = self
                    .session
                    .get(&uri)
                    .map(|d| self.effective_for_doc(d).enabled)
                    .unwrap_or(true);
                if eff_enabled && self.cache.active().is_none() {
                    self.dispatch_fast_request(
                        &uri,
                        TriggerReason::CursorJump,
                        RequestScope::EditableWindow,
                        false,
                        &mut events,
                    )
                    .await?;
                }
            }
        }

        Ok(events)
    }

    /// Handles `textDocument/publishDiagnostics`.
    pub async fn publish_diagnostics(
        &mut self,
        uri: DocumentUri,
        diagnostics: Vec<DiagnosticItem>,
    ) -> Result<Vec<EngineEvent>, EngineError> {
        let doc_ignored = self.is_path_ignored(&uri)
            || self
                .session
                .get(&uri)
                .is_some_and(|d| self.is_doc_ignored(&uri, d.text().as_bytes()));
        if doc_ignored {
            return Ok(Vec::new());
        }

        let had_errors = diagnostics
            .iter()
            .any(|d| matches!(d.severity, DiagnosticSeverity::Error | DiagnosticSeverity::Warning));

        self.session.set_diagnostics(&uri, diagnostics.clone());
        self.record_trace(TraceEventKind::Diagnostic {
            uri: uri.clone(),
            diagnostics,
        });

        let mut events = Vec::new();
        if had_errors
            && self.session.active_uri() == Some(&uri)
            && self.session.multi_cursor_count(&uri) <= 1
            && !self.session.is_completion_menu_open(&uri)
            && !self.trigger.is_mid_burst(self.clock.now_ms())
        {
            self.dispatch_fast_request(
                &uri,
                TriggerReason::DiagnosticAppeared,
                RequestScope::EditableWindow,
                false,
                &mut events,
            )
            .await?;
        }
        Ok(events)
    }

    /// Polls the adaptive pause timer and edit-coalescer 1s idle expiry at `clock.now_ms()`.
    pub async fn poll_pause_timer(&mut self) -> Result<Vec<EngineEvent>, EngineError> {
        let now_ms = self.clock.now_ms();
        let mut events = Vec::new();

        if let Some(closed) = self.coalescer.flush_if_expired(now_ms) {
            self.on_edit_event_closed(&closed, &mut events).await?;
        }

        let Some(uri) = self.session.active_uri().cloned() else {
            return Ok(events);
        };
        let multi = self.session.multi_cursor_count(&uri);
        let menu = self.session.is_completion_menu_open(&uri);

        if let Some(reason) = self.trigger.poll_pause(now_ms, multi, menu) {
            self.dispatch_fast_request(&uri, reason, RequestScope::EditableWindow, false, &mut events)
                .await?;
        }

        Ok(events)
    }

    /// Explicit suggestion request (`textDocument/inlineCompletion`, `tabd/suggest`, or manual shortcut).
    pub async fn request_suggest(
        &mut self,
        uri: DocumentUri,
        manual: bool,
    ) -> Result<Vec<EngineEvent>, EngineError> {
        let now_ms = self.clock.now_ms();
        let mut events = Vec::new();
        let multi = self.session.multi_cursor_count(&uri);
        if multi > 1 {
            self.cancel_in_flight();
            self.cache.invalidate();
            events.push(EngineEvent::ClearSuggestion {
                uri,
                reason: "multi-cursor".to_owned(),
            });
            return Ok(events);
        }

        // Serve from cache immediately if non-manual and active suggestion exists for current doc.
        if !manual {
            if let Some(active) = self.cache.active() {
                if active.uri == uri
                    && self
                        .session
                        .get(&uri)
                        .is_some_and(|d| d.sha256 == active.base_sha256)
                {
                    events.push(EngineEvent::Suggestion(active.clone()));
                    return Ok(events);
                }
            }
            if !self.trigger.is_mid_burst(now_ms) && !self.session.is_completion_menu_open(&uri) {
                self.dispatch_fast_request(
                    &uri,
                    TriggerReason::Pause,
                    RequestScope::EditableWindow,
                    false,
                    &mut events,
                )
                .await?;
            }
            return Ok(events);
        }

        // Manual / DemandWiden path: bypass debounce and filter, use Deep (or Fast fallback), >= 512 tokens.
        let sel = self.session.selection(&uri);
        let has_deep = self.has_on_demand_backend(self.session.get(&uri));
        let action = self.trigger.on_zero_wait_event(
            TriggerReason::Manual,
            now_ms,
            multi,
            sel,
            has_deep,
        );

        match action {
            TriggerAction::RequestDeep { reason, scope } => {
                if scope == RequestScope::FilePlan {
                    self.build_propagation_plan_manual(&uri, &mut events).await?;
                } else {
                    self.dispatch_deep_or_manual(&uri, reason, scope, &mut events)
                        .await?;
                }
            }
            TriggerAction::InvalidateAndHide => {
                events.push(EngineEvent::ClearSuggestion {
                    uri,
                    reason: "multi-cursor".to_owned(),
                });
            }
            _ => {}
        }

        Ok(events)
    }

    /// Reports editor outcome (`Shown`, `Accepted`, `PartiallyAccepted`, `Rejected`, `Ignored`, `UndoneAfterAccept`).
    pub async fn report_outcome(
        &mut self,
        outcome: Outcome,
    ) -> Result<Vec<EngineEvent>, EngineError> {
        let now_ms = self.clock.now_ms();
        self.record_trace(TraceEventKind::Outcome(outcome.clone()));
        let mut events = Vec::new();

        match outcome {
            Outcome::Shown { suggestion_id, .. } => {
                self.cache.mark_shown(suggestion_id);
                // Speculative depth-1 follow-up: clone post-accept document state in memory
                // and launch 1 fast-tier speculative request (never chains to depth 2).
                if self.cache.can_attach_speculative(suggestion_id) {
                    if let Some(active) = self.cache.active().cloned() {
                        self.launch_speculative_followup(&active).await?;
                    }
                }
            }
            Outcome::Accepted { suggestion_id, .. } => {
                self.cancel_in_flight();
                self.recent_accept_count = self.recent_accept_count.saturating_add(1);
                self.recent_reject_count = 0;

                if let Some(active) = self.cache.active().cloned() {
                    if active.id == suggestion_id {
                        if let Some(doc) = self.session.get(&active.uri) {
                            let pre_sha = doc.sha256;
                            let touched = active
                                .patches
                                .first()
                                .map(|p| {
                                    let s = doc.rope.byte_to_line(
                                        p.byte_range.start.0.min(doc.len_bytes()),
                                    ) as u32;
                                    LineRange::new(s, s + 1)
                                })
                                .unwrap_or(LineRange::new(0, 1));
                            let post_sha = apply_suggestion_to_doc_clone(doc, &active)
                                .map(|d| d.sha256)
                                .unwrap_or(pre_sha);
                            self.session.record_accepted_suggestion(
                                &active, pre_sha, post_sha, touched, now_ms,
                            );
                        }
                    }
                }

                if let Some(promoted) = self.cache.promote_speculative_on_accept(suggestion_id) {
                    events.push(EngineEvent::Suggestion(promoted));
                } else if let Some(uri) = self.session.active_uri().cloned() {
                    self.cache.invalidate();
                    if self.session.multi_cursor_count(&uri) <= 1
                        && !self.session.is_completion_menu_open(&uri)
                    {
                        self.dispatch_fast_request(
                            &uri,
                            TriggerReason::PostAccept,
                            RequestScope::EditableWindow,
                            false,
                            &mut events,
                        )
                        .await?;
                    }
                }
            }
            Outcome::PartiallyAccepted { .. } => {
                self.recent_accept_count = self.recent_accept_count.saturating_add(1);
            }
            Outcome::Rejected { suggestion_id, .. } => {
                self.cancel_in_flight();
                self.recent_reject_count = self.recent_reject_count.saturating_add(1);
                self.cache.discard_on_reject(suggestion_id);
                if let Some(uri) = self.session.active_uri().cloned() {
                    events.push(EngineEvent::ClearSuggestion {
                        uri,
                        reason: "rejected".to_owned(),
                    });
                }
            }
            Outcome::Ignored { .. } | Outcome::UndoneAfterAccept { .. } => {
                self.recent_reject_count = self.recent_reject_count.saturating_add(1);
            }
        }

        Ok(events)
    }

    /// Handles client actions on an active multi-site [`Plan`].
    pub async fn handle_plan_action(
        &mut self,
        plan_id: PlanId,
        action: PlanActionKind,
    ) -> Result<Vec<EngineEvent>, EngineError> {
        let active_id = self.plan_queue.active_plan().map(|p| p.id);
        if active_id != Some(plan_id) {
            return Err(EngineError::UnknownPlan(plan_id));
        }

        let mut events = Vec::new();
        match action {
            PlanActionKind::JumpToStep => {
                if let Some(step) = self.plan_queue.active_step().cloned() {
                    if step.unopened_file_hash.is_some()
                        && self.session.get(&step.uri).is_none()
                        && self
                            .plan_queue
                            .verify_unopened_step(step.step_index, &self.session, &self.ignore)
                            .is_err()
                    {
                        if let Some(updated) = self.plan_queue.active_plan().cloned() {
                            events.push(EngineEvent::Plan(updated));
                        }
                        return Ok(events);
                    }
                    events.push(EngineEvent::Suggestion(step.suggestion));
                }
            }
            PlanActionKind::AcceptStep => {
                if let Some(step) = self.plan_queue.active_step().cloned() {
                    if step.unopened_file_hash.is_some()
                        && self.session.get(&step.uri).is_none()
                        && self
                            .plan_queue
                            .verify_unopened_step(step.step_index, &self.session, &self.ignore)
                            .is_err()
                    {
                        if let Some(updated) = self.plan_queue.active_plan().cloned() {
                            events.push(EngineEvent::Plan(updated));
                        }
                        return Ok(events);
                    }
                    self.record_trace(TraceEventKind::PlanEvent {
                        plan_id,
                        event: "step_accepted".to_owned(),
                        step_index: Some(step.step_index),
                        detail: None,
                    });
                    self.plan_queue.record_step_accept();
                    if let Some(updated) = self.plan_queue.active_plan().cloned() {
                        events.push(EngineEvent::Plan(updated));
                    }
                }
            }
            PlanActionKind::RejectStep => {
                let step_idx = self.plan_queue.active_step().map(|s| s.step_index);
                let origin_event_id = self.plan_queue.active_plan().map(|p| p.origin_event_id);
                self.record_trace(TraceEventKind::PlanEvent {
                    plan_id,
                    event: "step_rejected".to_owned(),
                    step_index: step_idx,
                    detail: None,
                });
                let limit = self.config.plan.consecutive_rejects_rebuild;
                match self.plan_queue.record_step_reject(limit) {
                    PlanRejectOutcome::RebuildRequested => {
                        self.record_trace(TraceEventKind::PlanEvent {
                            plan_id,
                            event: "rebuild_triggered_consecutive_rejects".to_owned(),
                            step_index: step_idx,
                            detail: None,
                        });
                        let origin_ev = origin_event_id
                            .and_then(|oid| {
                                self.coalescer
                                    .closed_events()
                                    .iter()
                                    .rfind(|e| e.id == oid)
                                    .cloned()
                            })
                            .or_else(|| self.coalescer.last_closed().cloned());
                        if let Some(ev) = origin_ev {
                            self.build_propagation_plan(&ev, &mut events).await?;
                        }
                    }
                    PlanRejectOutcome::AdvancedToNext => {
                        if let Some(updated) = self.plan_queue.active_plan().cloned() {
                            events.push(EngineEvent::Plan(updated));
                        }
                    }
                    PlanRejectOutcome::Exhausted => {}
                }
            }
            PlanActionKind::PreviewPlan => {
                let preview = self
                    .plan_queue
                    .prepare_bulk_accept(&self.session, &self.ignore)?;
                self.last_bulk_preview = Some(preview);
                if let Some(updated) = self.plan_queue.active_plan().cloned() {
                    events.push(EngineEvent::Plan(updated));
                }
            }
            PlanActionKind::AcceptPlan => {
                // Re-verify all unopened disk files immediately at accept time (TOCTOU guard).
                let unopened_indices: Vec<usize> = self
                    .plan_queue
                    .active_plan()
                    .map(|plan| {
                        plan.steps
                            .iter()
                            .filter(|s| {
                                matches!(s.status, tabd_core::StepStatus::Active | tabd_core::StepStatus::Pending)
                                    && s.unopened_file_hash.is_some()
                                    && self.session.get(&s.uri).is_none()
                            })
                            .map(|s| s.step_index)
                            .collect()
                    })
                    .unwrap_or_default();
                for idx in unopened_indices {
                    let _ = self
                        .plan_queue
                        .verify_unopened_step(idx, &self.session, &self.ignore);
                }

                let steps = self.plan_queue.execute_bulk_accept()?;
                self.last_bulk_preview = None;
                self.record_trace(TraceEventKind::PlanEvent {
                    plan_id,
                    event: "bulk_accepted".to_owned(),
                    step_index: None,
                    detail: Some(format!("{} steps", steps.len())),
                });
                for step in steps {
                    events.push(EngineEvent::Suggestion(step.suggestion));
                }
            }
            PlanActionKind::DismissPlan => {
                self.plan_queue.clear();
                self.last_bulk_preview = None;
                self.record_trace(TraceEventKind::PlanEvent {
                    plan_id,
                    event: "dismissed".to_owned(),
                    step_index: None,
                    detail: None,
                });
            }
        }
        Ok(events)
    }

    /// Approves hosted-backend egress consent for the current workspace.
    pub fn approve_consent(
        &mut self,
        backend_id: &str,
        endpoint: &str,
    ) -> Result<Vec<EngineEvent>, EngineError> {
        self.consent
            .approve(&self.workspace_hash, backend_id, endpoint, self.clock.now_ms())?;
        Ok(vec![EngineEvent::StatusUpdate(self.status_snapshot())])
    }

    /// Emits a zero-output prefix-warming request on the active document if supported.
    pub async fn warm_active(&mut self) -> Result<Vec<EngineEvent>, EngineError> {
        let Some(uri) = self.session.active_uri().cloned() else {
            return Ok(Vec::new());
        };
        let Some(doc) = self.session.get(&uri) else {
            return Ok(Vec::new());
        };
        if self.is_doc_ignored(&uri, doc.text().as_bytes()) {
            return Ok(Vec::new());
        }
        let Some(resolved) = self.resolve_model("fast", Some(doc)) else {
            return Ok(Vec::new());
        };
        let billing = resolved.billing_meta(Some("warm"), doc);
        let backend = resolved.backend;
        if !backend.capabilities().warm {
            return Ok(Vec::new());
        }
        let mut events = Vec::new();
        if !self.check_backend_gates(&backend, &mut events) {
            return Ok(events);
        }
        let now_ms = self.clock.now_ms();
        let Some(ctx) = self.context_engine.assemble(
            &uri,
            &self.session,
            &self.coalescer,
            self.scope_resolver.as_ref(),
            &self.ignore,
            &self.config.context,
            now_ms,
        ) else {
            return Ok(events);
        };

        let warm_req = self.prompt_builder.build_warm_request(
            resolved.format,
            &resolved.capabilities,
            &ctx,
            &self.coalescer,
            &self.workspace_session_id,
            self.secret_guard.as_ref(),
        )?;
        let _ = execute_warm_request_with_meta(
            &backend,
            warm_req,
            &billing,
            &self.clock,
            &self.quota,
            &self.trace_sink,
            &self.workspace_session_id,
            &self.workspace_hash,
            CancellationToken::new(),
        )
        .await;
        Ok(events)
    }

    /// Returns a live [`StatusSnapshot`] for `tabd status` and LSP notifications.
    pub fn status_snapshot(&self) -> StatusSnapshot {
        let fast_ref = self
            .config
            .routing
            .fast
            .as_deref()
            .and_then(|name| self.models.get(name))
            .or(self.fast_backend.as_ref());
        let fast_backend = fast_ref.map(|b| {
            let snap = self.quota.snapshot(b.id());
            BackendStatus {
                id: b.id().to_owned(),
                endpoint: b.endpoint_summary().to_owned(),
                is_local: b.is_local(),
                cache_only: snap.cache_only,
                quota: snap,
            }
        });
        let deep_ref = self
            .config
            .routing
            .deep
            .as_deref()
            .or(self.config.routing.on_demand.as_deref())
            .or(self.config.routing.plan.as_deref())
            .and_then(|name| self.models.get(name))
            .or(self.deep_backend.as_ref());
        let deep_backend = deep_ref.map(|b| {
            let snap = self.quota.snapshot(b.id());
            BackendStatus {
                id: b.id().to_owned(),
                endpoint: b.endpoint_summary().to_owned(),
                is_local: b.is_local(),
                cache_only: snap.cache_only,
                quota: snap,
            }
        });

        let all_quota = self.quota.all_snapshots();
        let session_cost_usd: f64 = all_quota.iter().map(|q| q.session_cost_usd).sum();
        let session_cache_savings_usd: f64 =
            all_quota.iter().map(|q| q.session_cache_savings_usd).sum();
        let total_input_tokens: u64 = all_quota
            .iter()
            .fold(0u64, |acc, q| acc.saturating_add(q.session_input_tokens));
        let total_cached_input_tokens: u64 = all_quota.iter().fold(0u64, |acc, q| {
            acc.saturating_add(q.session_cached_input_tokens)
        });
        let total_output_tokens: u64 = all_quota
            .iter()
            .fold(0u64, |acc, q| acc.saturating_add(q.session_output_tokens));

        let consent_approved = !self.config.security.require_egress_consent
            || self.config.local_only
            || [fast_backend.as_ref(), deep_backend.as_ref()]
                .into_iter()
                .flatten()
                .filter(|b| !b.is_local)
                .all(|b| {
                    self.consent
                        .is_approved(&self.workspace_hash, &b.id, &b.endpoint)
                });

        StatusSnapshot {
            session_id: self.workspace_session_id.clone(),
            workspace_hash: self.workspace_hash.clone(),
            local_only: self.config.local_only,
            consent_approved,
            trigger_preset: self.config.trigger_preset,
            active_uri: self.session.active_uri().cloned(),
            has_active_suggestion: self.cache.active().is_some(),
            active_plan_id: self.plan_queue.active_plan().map(|p| p.id),
            cache_hits: self.cache.cache_hits(),
            total_requests: self.total_requests,
            session_cost_usd,
            session_cache_savings_usd,
            total_input_tokens,
            total_cached_input_tokens,
            total_output_tokens,
            fast_backend,
            deep_backend,
        }
    }

    async fn dispatch_fast_request(
        &mut self,
        uri: &DocumentUri,
        reason: TriggerReason,
        scope: RequestScope,
        bypass_filter: bool,
        events: &mut Vec<EngineEvent>,
    ) -> Result<(), EngineError> {
        let Some(resolved) = self.resolve_model("fast", self.session.get(uri)) else {
            return Ok(());
        };

        self.dispatch_model_request(
            uri,
            resolved,
            reason,
            scope,
            bypass_filter,
            false,
            events,
        )
        .await
    }

    async fn dispatch_deep_or_manual(
        &mut self,
        uri: &DocumentUri,
        reason: TriggerReason,
        scope: RequestScope,
        events: &mut Vec<EngineEvent>,
    ) -> Result<(), EngineError> {
        let Some(resolved) = self.resolve_model("on_demand", self.session.get(uri)) else {
            return Ok(());
        };

        self.dispatch_model_request(
            uri,
            resolved,
            reason,
            scope,
            true, // On-demand manual bypasses SuggestionFilter
            true,
            events,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn dispatch_model_request(
        &mut self,
        uri: &DocumentUri,
        resolved: ResolvedModel,
        reason: TriggerReason,
        scope: RequestScope,
        bypass_filter: bool,
        emit_explicit_no_edit: bool,
        events: &mut Vec<EngineEvent>,
    ) -> Result<(), EngineError> {
        let ResolvedModel {
            role,
            model,
            tier,
            backend,
            format,
            reasoning_effort,
            capabilities,
            pricing,
        } = resolved;

        if !self.check_backend_gates(&backend, events) {
            return Ok(());
        }
        let Some(doc) = self.session.get(uri).cloned() else {
            return Ok(());
        };
        if self.is_doc_ignored(uri, doc.text().as_bytes()) {
            return Ok(());
        }

        let eff = self.effective_for_doc(&doc);
        let now_ms = self.clock.now_ms();
        let mut ctx_cfg = self.config.context.clone();
        ctx_cfg.window_lines_above = eff.window_lines_above;
        ctx_cfg.window_lines_below = eff.window_lines_below;
        ctx_cfg.history_max_tokens = eff.history_max_tokens;
        ctx_cfg.retrieval_max_tokens = eff.retrieval_max_tokens;
        clamp_context_budgets_to_model(&mut ctx_cfg, capabilities.context_tokens);

        let Some(ctx) = self.context_engine.assemble(
            uri,
            &self.session,
            &self.coalescer,
            self.scope_resolver.as_ref(),
            &self.ignore,
            &ctx_cfg,
            now_ms,
        ) else {
            return Ok(());
        };

        let cursor = self.session.cursor(uri).unwrap_or(ByteOffset(0));
        let cursor_line = self.session.cursor_line(uri).unwrap_or(0);
        let req_id = next_request_id(&mut self.next_request_seq);
        let is_manual = matches!(reason, TriggerReason::Manual | TriggerReason::DemandWiden);
        let max_tokens = effective_max_tokens(tier, is_manual, &capabilities);

        let built = self
            .prompt_builder
            .build_prompt(
                req_id,
                tier,
                format,
                &capabilities,
                &doc,
                cursor,
                &ctx,
                &self.coalescer,
                self.scope_resolver.as_ref(),
                scope,
                max_tokens,
                &self.workspace_session_id,
                self.secret_guard.as_ref(),
            )?
            .with_reasoning_effort(reasoning_effort);

        let prompt_redacted = self
            .secret_guard
            .redact_for_trace(&canonical_prompt_text(&built.request.payload));
        self.record_trace(TraceEventKind::Request {
            request_id: req_id,
            tier,
            format,
            backend_id: backend.id().to_owned(),
            cache_hit: false,
            prompt_redacted: Some(prompt_redacted),
        });

        self.cancel_in_flight();
        let cancel = CancellationToken::new();
        self.in_flight_cancel = Some(cancel.clone());
        self.total_requests += 1;

        self.cache.set_in_flight(InFlightRequest {
            request_id: req_id,
            uri: uri.clone(),
            base_version: doc.version,
            base_sha256: doc.sha256,
            user_modified_lines: HashSet::new(),
            applied_deltas: Vec::new(),
        });

        let billing = RequestBillingMeta {
            model,
            role: role.to_owned(),
            language: (!doc.language_id.is_empty()).then(|| doc.language_id.clone()),
            pricing,
        };
        let start_ms = self.clock.now_ms();
        let res = execute_streaming_request_with_meta(
            &backend,
            &built,
            &doc,
            cursor,
            cursor_line,
            HashSet::new(),
            self.next_suggestion_seq,
            &billing,
            &self.clock,
            &self.quota,
            &self.trace_sink,
            &self.workspace_session_id,
            &self.workspace_hash,
            cancel,
        )
        .await;

        self.cache.clear_in_flight(req_id);
        self.in_flight_cancel = None;

        match res {
            StreamExecutionResult::Completed { suggestions, .. } => {
                let current_doc = self.session.get(uri).cloned().unwrap_or(doc);
                let latency_ms = self.clock.now_ms().saturating_sub(start_ms);
                let mut emitted_any = false;

                for mut s in suggestions {
                    self.next_suggestion_seq = self.next_suggestion_seq.max(s.id.0 + 1);

                    // Display invariant: Deep tier NEVER replaces an already-visible Fast-tier suggestion.
                    if s.tier == ModelTier::Deep && !deep_allowed_to_display(self.cache.active()) {
                        continue;
                    }

                    if !bypass_filter {
                        let fctx = FilterContext {
                            doc: &current_doc,
                            cursor,
                            cursor_token_prefix: &built.cursor_token_prefix,
                            last_closed_edit: self.coalescer.last_closed(),
                            cache: &self.cache,
                            session: &self.session,
                            ms_since_last_edit: self.trigger.ms_since_last_edit(now_ms),
                            typing_speed_cps: self.trigger.typing_speed_cps(now_ms),
                            recent_accept_count: self.recent_accept_count,
                            recent_reject_count: self.recent_reject_count,
                            just_deleted_text: self.last_edit_was_deletion,
                            cost_ratio_override: Some(eff.cost_ratio),
                        };
                        match self.filter.evaluate(&s, &fctx) {
                            FilterDecision::Show { accept_prob } => {
                                s.accept_prob = Some(accept_prob);
                            }
                            FilterDecision::Suppress { .. } => continue,
                        }
                    }

                    if let Some(installed) = self.cache.install_or_replace(s, &current_doc) {
                        self.record_trace(TraceEventKind::SuggestionShown {
                            suggestion: installed.clone(),
                            latency_ms,
                        });
                        if !self.session.is_completion_menu_open(uri) {
                            events.push(EngineEvent::Suggestion(installed));
                        }
                        emitted_any = true;
                    }
                }

                if !emitted_any && emit_explicit_no_edit {
                    events.push(EngineEvent::NoEdit {
                        uri: uri.clone(),
                        reason,
                    });
                }
            }
            StreamExecutionResult::NoEdit { .. } => {
                if emit_explicit_no_edit {
                    events.push(EngineEvent::NoEdit {
                        uri: uri.clone(),
                        reason,
                    });
                }
            }
            StreamExecutionResult::Discarded(_)
            | StreamExecutionResult::Cancelled
            | StreamExecutionResult::CancelledStale
            | StreamExecutionResult::BackendFailed(_) => {}
        }

        Ok(())
    }

    async fn launch_speculative_followup(&mut self, parent: &Suggestion) -> Result<(), EngineError> {
        let Some(orig_doc) = self.session.get(&parent.uri).cloned() else {
            return Ok(());
        };
        let Some(resolved) = self.resolve_model("speculative", Some(&orig_doc)) else {
            return Ok(());
        };
        let backend = resolved.backend.clone();
        if matches!(
            check_dispatch_gate(
                backend.as_ref(),
                self.config.local_only,
                self.config.security.require_egress_consent,
                &self.workspace_hash,
                &self.consent,
                &self.quota,
            ),
            DispatchGate::ConsentRequired { .. }
                | DispatchGate::QuotaCacheOnly { .. }
                | DispatchGate::LocalOnlyBlocked { .. }
        ) {
            return Ok(());
        }

        let Some(mut spec_doc) = apply_suggestion_to_doc_clone(&orig_doc, parent) else {
            return Ok(());
        };
        // Keep the URI identical to orig_doc; only version/rope/sha256 advanced in memory.
        let cursor = parent
            .cursor_target
            .unwrap_or(ByteOffset(0))
            .0
            .min(spec_doc.len_bytes());
        let cursor_byte = ByteOffset(cursor);
        let cursor_line = spec_doc.rope.byte_to_line(cursor) as u32;

        // Build a temporary session snapshot with `spec_doc` so context assembly sees post-accept text.
        let mut temp_session = SessionState::new(self.session.position_encoding(), 4);
        let _ = temp_session.open_document(
            spec_doc.uri.clone(),
            spec_doc.path.clone(),
            spec_doc.language_id.clone(),
            spec_doc.version,
            &spec_doc.text(),
        );
        let spec_cursor_lc =
            spec_doc.from_byte_offset(cursor_byte, self.session.position_encoding());
        let _ = temp_session.update_context(
            &spec_doc.uri,
            Some(spec_cursor_lc),
            None,
            None,
            1,
            false,
            true,
            None,
        );
        if let Some(meta) = self.session.meta(&spec_doc.uri) {
            if !meta.diagnostics.is_empty() {
                temp_session.set_diagnostics(&spec_doc.uri, meta.diagnostics.clone());
            }
        }
        // Preserve exact spec_doc version/hash
        spec_doc.recompute_sha256();

        let now_ms = self.clock.now_ms();
        let mut ctx_cfg = self.config.context.clone();
        clamp_context_budgets_to_model(&mut ctx_cfg, resolved.capabilities.context_tokens);
        let Some(ctx) = self.context_engine.assemble(
            &spec_doc.uri,
            &temp_session,
            &self.coalescer,
            self.scope_resolver.as_ref(),
            &self.ignore,
            &ctx_cfg,
            now_ms,
        ) else {
            return Ok(());
        };

        let req_id = next_request_id(&mut self.next_request_seq);
        let max_tokens = effective_max_tokens(ModelTier::Fast, false, &resolved.capabilities);
        let built = self
            .prompt_builder
            .build_prompt(
                req_id,
                ModelTier::Fast,
                resolved.format,
                &resolved.capabilities,
                &spec_doc,
                cursor_byte,
                &ctx,
                &self.coalescer,
                self.scope_resolver.as_ref(),
                RequestScope::EditableWindow,
                max_tokens,
                &self.workspace_session_id,
                self.secret_guard.as_ref(),
            )?
            .with_reasoning_effort(resolved.reasoning_effort);

        let billing = resolved.billing_meta(None, &spec_doc);
        self.total_requests += 1;
        let res = execute_streaming_request_with_meta(
            &backend,
            &built,
            &spec_doc,
            cursor_byte,
            cursor_line,
            HashSet::new(),
            self.next_suggestion_seq,
            &billing,
            &self.clock,
            &self.quota,
            &self.trace_sink,
            &self.workspace_session_id,
            &self.workspace_hash,
            CancellationToken::new(),
        )
        .await;

        if let StreamExecutionResult::Completed { suggestions, .. } = res {
            if let Some(first) = suggestions.into_iter().next() {
                self.next_suggestion_seq = self.next_suggestion_seq.max(first.id.0 + 1);
                let spec = finalize_speculative(first);
                self.cache.attach_speculative(parent.id, spec);
            }
        }
        Ok(())
    }

    async fn on_edit_event_closed(
        &mut self,
        closed: &EditEvent,
        events: &mut Vec<EngineEvent>,
    ) -> Result<(), EngineError> {
        let doc = self.session.get(&closed.uri);
        let plan_enabled = doc
            .map(|d| self.effective_for_doc(d).plan_enabled)
            .unwrap_or(self.config.plan.enabled);

        if plan_enabled && self.has_auto_plan_backend(doc) {
            self.build_propagation_plan(closed, events).await?;
        }
        Ok(())
    }

    async fn build_propagation_plan_manual(
        &mut self,
        uri: &DocumentUri,
        events: &mut Vec<EngineEvent>,
    ) -> Result<(), EngineError> {
        if let Some(closed) = self.coalescer.close_pending() {
            self.build_propagation_plan(&closed, events).await?;
        } else if let Some(last) = self.coalescer.last_closed().cloned() {
            self.build_propagation_plan(&last, events).await?;
        } else {
            events.push(EngineEvent::NoEdit {
                uri: uri.clone(),
                reason: TriggerReason::DemandWiden,
            });
        }
        Ok(())
    }

    async fn build_propagation_plan(
        &mut self,
        origin_event: &EditEvent,
        events: &mut Vec<EngineEvent>,
    ) -> Result<(), EngineError> {
        let Some(origin_doc) = self.session.get(&origin_event.uri).cloned() else {
            return Ok(());
        };
        let Some(resolved) = self.resolve_model("plan", Some(&origin_doc)) else {
            return Ok(());
        };
        let backend = resolved.backend.clone();
        if !self.check_backend_gates(&backend, events) {
            return Ok(());
        }

        let sites = self.planner.generate_sites(
            origin_event,
            &self.session,
            self.scope_resolver.as_ref(),
            self.context_engine.workspace_index(),
            &self.ignore,
            self.config.plan.max_sites,
        );
        if sites.is_empty() {
            return Ok(());
        }

        let origin_summary = format!(
            "File: {}\n--- before ---\n{}\n--- after ---\n{}",
            origin_event.uri, origin_event.before_text, origin_event.after_text
        );
        let req_id = next_request_id(&mut self.next_request_seq);
        let max_tokens = effective_max_tokens(ModelTier::Deep, true, &resolved.capabilities);
        let built = self
            .prompt_builder
            .build_plan_prompt(
                req_id,
                &resolved.capabilities,
                &origin_summary,
                &sites,
                max_tokens,
                &self.workspace_session_id,
                self.secret_guard.as_ref(),
            )?
            .with_reasoning_effort(resolved.reasoning_effort);
        let cursor = self
            .session
            .cursor(&origin_event.uri)
            .unwrap_or(ByteOffset(0));
        let cursor_line = self.session.cursor_line(&origin_event.uri).unwrap_or(0);

        let billing = resolved.billing_meta(None, &origin_doc);
        self.total_requests += 1;
        let res = execute_streaming_request_with_meta(
            &backend,
            &built,
            &origin_doc,
            cursor,
            cursor_line,
            HashSet::new(),
            self.next_suggestion_seq,
            &billing,
            &self.clock,
            &self.quota,
            &self.trace_sink,
            &self.workspace_session_id,
            &self.workspace_hash,
            CancellationToken::new(),
        )
        .await;

        if let StreamExecutionResult::Completed { suggestions, .. } = res {
            for s in &suggestions {
                self.next_suggestion_seq = self.next_suggestion_seq.max(s.id.0 + 1);
            }
            let now_ms = self.clock.now_ms();
            if let Some(plan) = self.plan_queue.build_from_suggestions(
                origin_event,
                &sites,
                suggestions,
                &self.session,
                &origin_event.uri,
                cursor_line,
                now_ms,
            ) {
                self.record_trace(TraceEventKind::PlanEvent {
                    plan_id: plan.id,
                    event: "created".to_owned(),
                    step_index: Some(0),
                    detail: Some(format!("{} steps", plan.steps.len())),
                });
                events.push(EngineEvent::Plan(plan));
            }
        }

        Ok(())
    }

    fn update_plan_on_delta(
        &mut self,
        uri: &DocumentUri,
        doc_after: &Document,
        delta: &tabd_core::AppliedDelta,
        events: &mut Vec<EngineEvent>,
    ) {
        let radius = self.config.plan.reanchor_search_radius;
        match self
            .plan_queue
            .on_document_delta(uri, doc_after, delta, radius)
        {
            PlanDeltaEffect::Unchanged => {}
            PlanDeltaEffect::Updated { .. } => {
                if let Some(plan) = self.plan_queue.active_plan().cloned() {
                    events.push(EngineEvent::Plan(plan));
                }
            }
            PlanDeltaEffect::RebuildRequested => {
                // `on_document_delta` already cleared the stale plan; the replacement plan
                // builds once the new origin edit closes (never on UndoRedo/External or stale last_closed).
                self.last_bulk_preview = None;
            }
        }
    }

    fn check_backend_gates(
        &self,
        backend: &Arc<dyn BackendAdapter>,
        events: &mut Vec<EngineEvent>,
    ) -> bool {
        match check_dispatch_gate(
            backend.as_ref(),
            self.config.local_only,
            self.config.security.require_egress_consent,
            &self.workspace_hash,
            &self.consent,
            &self.quota,
        ) {
            DispatchGate::Allowed => true,
            DispatchGate::ConsentRequired {
                backend_id,
                endpoint,
                summary,
            } => {
                events.push(EngineEvent::ConsentRequired {
                    backend_id,
                    endpoint,
                    summary,
                });
                false
            }
            DispatchGate::QuotaCacheOnly { .. } => {
                events.push(EngineEvent::StatusUpdate(self.status_snapshot()));
                false
            }
            DispatchGate::LocalOnlyBlocked { endpoint } => {
                tracing::warn!(endpoint = %endpoint, "local_only blocked non-loopback backend");
                false
            }
        }
    }

    fn effective_for_doc(&self, doc: &Document) -> EffectiveConfig {
        self.config
            .resolve_for(&doc.language_id, doc.path.as_deref())
    }

    fn resolve_named_adapter(
        &self,
        name: &str,
    ) -> Option<(Arc<dyn BackendAdapter>, Option<&BackendConfig>)> {
        self.models
            .get(name)
            .cloned()
            .map(|b| (b, self.config.models.get(name)))
    }

    fn resolve_fast_pair(&self, doc: Option<&Document>) -> Option<(Arc<dyn BackendAdapter>, Option<&BackendConfig>)> {
        let lang = doc.map(|d| d.language_id.as_str());
        let path = doc.and_then(|d| d.path.as_deref());
        if let Some(name) = self.config.resolve_profile_name("fast", lang, path) {
            if let Some(pair) = self.resolve_named_adapter(name) {
                return Some(pair);
            }
        }
        self.fast_backend
            .clone()
            .map(|b| (b, self.config.fast.as_ref()))
    }

    fn resolve_deep_pair(&self, doc: Option<&Document>) -> Option<(Arc<dyn BackendAdapter>, Option<&BackendConfig>)> {
        let lang = doc.map(|d| d.language_id.as_str());
        let path = doc.and_then(|d| d.path.as_deref());
        if let Some(name) = self.config.resolve_profile_name("deep", lang, path) {
            if let Some(pair) = self.resolve_named_adapter(name) {
                return Some(pair);
            }
        }
        self.deep_backend
            .clone()
            .map(|b| (b, self.config.deep.as_ref()))
    }

    fn has_auto_plan_backend(&self, doc: Option<&Document>) -> bool {
        let lang = doc.map(|d| d.language_id.as_str());
        let path = doc.and_then(|d| d.path.as_deref());
        if let Some(name) = self.config.resolve_profile_name("plan", lang, path) {
            if self.models.contains_key(name) {
                return true;
            }
        }
        self.deep_backend.is_some()
    }

    fn has_on_demand_backend(&self, doc: Option<&Document>) -> bool {
        self.resolve_model("on_demand", doc).is_some()
    }

    fn resolve_model(&self, role: &str, doc: Option<&Document>) -> Option<ResolvedModel> {
        let lang = doc.map(|d| d.language_id.as_str());
        let path = doc.and_then(|d| d.path.as_deref());

        let (canonical_role, tier, default_format, pair) = match role {
            "fast" => (
                "fast",
                ModelTier::Fast,
                PromptFormat::Zeta2_1,
                self.resolve_fast_pair(doc),
            ),
            "speculative" => {
                let spec_pair = self
                    .config
                    .routing
                    .speculative
                    .as_deref()
                    .and_then(|name| self.resolve_named_adapter(name))
                    .or_else(|| self.resolve_fast_pair(doc));
                ("speculative", ModelTier::Fast, PromptFormat::Zeta2_1, spec_pair)
            }
            "plan" => {
                let plan_pair = self
                    .config
                    .resolve_profile_name("plan", lang, path)
                    .and_then(|name| self.resolve_named_adapter(name))
                    .or_else(|| self.resolve_deep_pair(doc))
                    .or_else(|| self.resolve_fast_pair(doc));
                ("plan", ModelTier::Deep, PromptFormat::MarkerChat, plan_pair)
            }
            "on_demand" | "on-demand" => {
                let od_pair = self
                    .config
                    .resolve_profile_name("on_demand", lang, path)
                    .and_then(|name| self.resolve_named_adapter(name))
                    .or_else(|| self.resolve_deep_pair(doc))
                    .or_else(|| self.resolve_fast_pair(doc));
                ("on_demand", ModelTier::Deep, PromptFormat::MarkerChat, od_pair)
            }
            "deep" => (
                "deep",
                ModelTier::Deep,
                PromptFormat::MarkerChat,
                self.resolve_deep_pair(doc),
            ),
            _ => return None,
        };

        let (backend, cfg) = pair?;
        let mut capabilities = backend.capabilities().clone();
        if let Some(c) = cfg {
            if let Some(ctx) = c.context_tokens {
                capabilities.context_tokens = ctx;
            }
            if let Some(max_out) = c.max_output_tokens {
                capabilities.max_output_tokens = max_out;
            }
        }
        let format = cfg.map(|c| c.format).unwrap_or(default_format);
        let reasoning_effort = cfg.and_then(|c| c.reasoning_effort);
        let model = cfg
            .map(|c| c.model.clone())
            .unwrap_or_else(|| backend.id().to_owned());
        let pricing = cfg
            .and_then(|c| c.pricing.clone())
            .unwrap_or_else(|| PricingConfig::default_for_model(&model, backend.is_local()));

        Some(ResolvedModel {
            role: canonical_role,
            model,
            tier,
            backend,
            format,
            reasoning_effort,
            capabilities,
            pricing,
        })
    }

    fn is_path_ignored(&self, uri: &DocumentUri) -> bool {
        if let Some(p) = self.session.get(uri).and_then(|d| d.path.as_deref()) {
            if self.ignore.is_path_ignored(p).is_some() {
                return true;
            }
        }
        uri_to_path(uri).is_some_and(|p| self.ignore.is_path_ignored(&p).is_some())
    }

    fn is_doc_ignored(&self, uri: &DocumentUri, bytes: &[u8]) -> bool {
        self.is_path_ignored(uri) || self.ignore.is_content_ignored(bytes).is_some()
    }

    fn record_trace(&self, kind: TraceEventKind) {
        if !self.config.trace.enabled {
            return;
        }
        self.trace_sink.record(TraceRecord {
            ts_ms: self.clock.now_ms(),
            session_id: self.workspace_session_id.clone(),
            workspace_hash: self.workspace_hash.clone(),
            kind,
        });
    }
}

struct ResolvedModel {
    role: &'static str,
    model: String,
    tier: ModelTier,
    backend: Arc<dyn BackendAdapter>,
    format: PromptFormat,
    reasoning_effort: Option<ReasoningEffort>,
    capabilities: BackendCapabilities,
    pricing: PricingConfig,
}

impl ResolvedModel {
    fn billing_meta(&self, role_override: Option<&str>, doc: &Document) -> RequestBillingMeta {
        RequestBillingMeta {
            model: self.model.clone(),
            role: role_override.unwrap_or(self.role).to_owned(),
            language: (!doc.language_id.is_empty()).then(|| doc.language_id.clone()),
            pricing: self.pricing.clone(),
        }
    }
}

fn clamp_context_budgets_to_model(
    ctx_cfg: &mut tabd_core::ContextConfig,
    context_tokens: usize,
) {
    if context_tokens == 0 {
        return;
    }
    let max_ctx_budget = context_tokens / 2;
    if ctx_cfg.history_max_tokens + ctx_cfg.retrieval_max_tokens > max_ctx_budget {
        let hist_cap = max_ctx_budget / 2;
        let ret_cap = max_ctx_budget.saturating_sub(hist_cap);
        ctx_cfg.history_max_tokens = ctx_cfg.history_max_tokens.min(hist_cap);
        ctx_cfg.retrieval_max_tokens = ctx_cfg.retrieval_max_tokens.min(ret_cap);
    }
}

fn compute_workspace_hash(workspace_root: Option<&Path>) -> String {
    match workspace_root {
        Some(p) => {
            let norm = p.to_string_lossy();
            let digest = hash_bytes(norm.as_bytes());
            hex::encode(&digest[..8])
        }
        None => {
            let mut hasher = Sha256::new();
            hasher.update(b"ephemeral-workspace");
            let out: [u8; 32] = hasher.finalize().into();
            hex::encode(&out[..8])
        }
    }
}

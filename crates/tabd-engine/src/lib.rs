//! Core completion/edit engine for `tabd` implementing all 13 core algorithms
//! and the `TabdEngine` coordinator.

pub mod cache;
pub mod cascade;
pub mod coalescer;
pub mod context;
pub mod engine;
pub mod filter;
pub mod plan;
pub mod prompt;
pub mod scope;
pub mod session;
pub mod stream_diff;
pub mod trigger;

pub use cache::{
    apply_suggestion_to_doc_clone, rebase_suggestion, should_replace, ActiveSuggestion,
    CacheDeltaOutcome, InFlightRequest, SuggestionCache,
};
pub use cascade::{
    check_dispatch_gate, deep_allowed_to_display, effective_max_tokens, execute_streaming_request,
    execute_streaming_request_with_meta, execute_warm_request, execute_warm_request_with_meta,
    DispatchGate, RequestBillingMeta, StreamExecutionResult,
};
pub use coalescer::{
    render_before_after, render_unified_diff, EditCoalescer, PendingEvent,
    DEFAULT_COALESCE_LINE_DISTANCE, DEFAULT_COALESCE_WINDOW_MS,
};
pub use context::{
    extract_non_keyword_identifiers, tokenize_code, AssembledContext, Bm25Index, CodeChunk,
    ContextEngine, RankedChunk,
};
pub use engine::{
    BackendStatus, EngineError, EngineEvent, PlanActionKind, StatusSnapshot, TabdEngine,
};
pub use filter::{
    extract_features, FilterContext, FilterDecision, FilterSuppressReason, SuggestionFilter,
};
pub use plan::{
    reanchor_content, BulkAcceptError, BulkPlanPreview, CandidateSite, PlanDeltaEffect, PlanQueue,
    PlanRejectOutcome, PlanVerifyError, PropagationPlanner, SiteRule, StepPreview,
};
pub use prompt::{
    build_content_anchor, extract_cursor_token_prefix, BuiltPrompt, OfferedSpan, PromptBuilder,
    PromptError,
};
pub use scope::{extract_fn_name, FunctionScope, IndentBraceScopeResolver, ScopeResolver};
pub use session::{
    path_to_uri, uri_to_path, AcceptedEditRecord, DiskFileSnapshot, DocumentMeta, DocumentStore,
    SessionChangeResult, SessionError, SessionState,
};
pub use stream_diff::{
    compute_text_patches, split_word_segments, SpanState, StreamProcessor, StreamUpdate,
};
pub use trigger::{
    is_cursor_mid_identifier, RequestScope, TriggerAction, TriggerPolicy, TriggerReason,
};

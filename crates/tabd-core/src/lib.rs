//! `tabd-core`: domain types, Rope/UTF-8/16/32 document codec, configuration,
//! presets, clock, trace sink, filter model inference, and security boundaries.

pub mod capabilities;
pub mod clock;
pub mod config;
pub mod document;
pub mod filter_model;
pub mod security;
pub mod trace_sink;
pub mod types;

pub use capabilities::{BackendCapabilities, PromptCacheMode, PromptFormat};
pub use clock::{Clock, SystemClock, VirtualClock};
pub use config::{
    AuthScheme, BackendConfig, BackendPreset, Config, ConfigError, ContextConfig, CostBreakdown,
    EffectiveConfig, FilterConfig, HttpProxyConfig, PlanConfig, PricingConfig, ProtocolConfig,
    ProtocolMethodsConfig, ReasoningEffort, RoutingConfig, ScopedOverride, SecurityConfig,
    TraceConfig, TriggerPreset,
};
pub use document::{
    hash_bytes, hash_rope, AppliedDelta, ByteOffset, ByteRange, Document, DocumentUri, LineCol,
    LineRange, PositionEncoding, PositionError,
};
pub use filter_model::{
    DecisionNode, DecisionTree, FilterFeatures, FilterModel, FilterModelError, NUM_FILTER_FEATURES,
};
pub use security::{
    is_loopback_url, validate_local_only_url, ConsentError, ConsentRecord, ConsentStore,
    DefaultSecretGuard, IgnorePolicy, IgnorePolicyError, IgnoreReason, OfferedRange,
    OutputValidationError, OutputValidator, QuotaExceeded, QuotaLimitKind, QuotaLimits,
    QuotaSnapshot, QuotaTracker, SafetyFlagger, SecretBlockedError, SecretGuard,
    DEFAULT_MAX_FILE_BYTES, MAX_UNMINIFIED_LINE_CHARS,
};
pub use trace_sink::{NoopTraceSink, TraceEventKind, TraceRecord, TraceSink};
pub use types::{
    ContentAnchor, DiagnosticItem, DiagnosticSeverity, EditEvent, EditSource, FinishReason,
    ModelTier, Outcome, Plan, PlanId, PlanStep, PresentationMode, RequestId, SafetyFlag,
    StepStatus, Suggestion, SuggestionId, SuggestionKind, SuggestionOrigin, TextPatch, TokenUsage,
};

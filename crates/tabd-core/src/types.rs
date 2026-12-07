//! Core domain types: events, suggestions, plans, diagnostics, outcomes, and token usage.

use serde::{Deserialize, Serialize};

use crate::document::{ByteOffset, ByteRange, DocumentUri, LineRange};

/// Monotonic identifier for an outgoing model request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RequestId(pub u64);

/// Monotonic identifier for a produced [`Suggestion`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SuggestionId(pub u64);

/// Monotonic identifier for a multi-site edit propagation [`Plan`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PlanId(pub u64);

/// Origin classification of a document edit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EditSource {
    User,
    /// Auto-closed brackets or quotes inserted by the editor ahead of the cursor.
    EditorAutoInsert,
    AcceptedSuggestion(SuggestionId),
    /// Format-on-save, git checkout, or external tool modification.
    External,
    UndoRedo,
}

/// A coalesced user edit event captured for edit history and propagation planning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditEvent {
    pub id: u64,
    pub uri: DocumentUri,
    pub start_ts_ms: u64,
    pub end_ts_ms: u64,
    pub line_span: LineRange,
    pub before_text: String,
    pub after_text: String,
    /// Up to 3 lines before `line_span` for unified diff rendering.
    pub context_before: String,
    /// Up to 3 lines after `line_span` for unified diff rendering.
    pub context_after: String,
    pub source: EditSource,
    pub token_estimate: usize,
}

/// High-level semantic category of a suggestion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SuggestionKind {
    Completion,
    Edit,
    Jump,
}

/// How the editor should render a suggestion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PresentationMode {
    GhostText,
    InlineDiff,
    Jump,
}

/// Model tier that generated a suggestion or request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ModelTier {
    Fast,
    Deep,
}

/// Whether a suggestion came from a fresh model decode or a zero-model local path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SuggestionOrigin {
    Fresh,
    TypeThrough,
    Speculative,
    PlanStep,
}

/// Security / safety annotation attached to suggestions containing external URLs,
/// shell commands, or dependency manifest modifications.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SafetyFlag {
    AddedUrl(String),
    ShellCommand(String),
    DependencyChange(String),
}

/// Atomic byte-range replacement within a document, with word-accept increments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextPatch {
    pub byte_range: ByteRange,
    pub old_text: String,
    pub new_text: String,
    /// Word segments for partial `Ctrl+Right` / word-accept increments.
    pub word_segments: Vec<String>,
}

/// A candidate suggestion anchored to a specific document version and SHA-256 hash.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Suggestion {
    pub id: SuggestionId,
    pub kind: SuggestionKind,
    pub presentation: PresentationMode,
    pub uri: DocumentUri,
    pub base_version: i64,
    pub base_sha256: [u8; 32],
    pub patches: Vec<TextPatch>,
    pub cursor_target: Option<ByteOffset>,
    pub tier: ModelTier,
    pub origin: SuggestionOrigin,
    pub accept_prob: Option<f32>,
    pub safety_flags: Vec<SafetyFlag>,
    /// `(plan_id, step_index, total_steps)` when emitted from a multi-site plan.
    pub plan_ref: Option<(PlanId, usize, usize)>,
    pub created_ts_ms: u64,
}

/// Line-content anchor used to re-locate a pending plan step after unrelated edits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContentAnchor {
    pub target_lines: Vec<String>,
    /// Up to 2 lines immediately preceding `target_lines`.
    pub context_before: Vec<String>,
    /// Up to 2 lines immediately following `target_lines`.
    pub context_after: Vec<String>,
    pub approx_line: u32,
}

/// Lifecycle status of a [`PlanStep`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StepStatus {
    Pending,
    Active,
    Accepted,
    Rejected,
    Invalidated,
}

/// Single site in an edit propagation [`Plan`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanStep {
    pub step_index: usize,
    pub uri: DocumentUri,
    pub anchor: ContentAnchor,
    /// SHA-256 captured when reading an unopened disk file during plan construction.
    pub unopened_file_hash: Option<[u8; 32]>,
    pub suggestion: Suggestion,
    pub status: StepStatus,
}

/// Multi-site edit propagation queue triggered by a closed edit event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    pub id: PlanId,
    pub origin_event_id: u64,
    pub steps: Vec<PlanStep>,
    pub cursor_idx: usize,
    pub consecutive_rejects: u8,
    pub created_ts_ms: u64,
}

/// User interaction outcome recorded for a shown suggestion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Outcome {
    Shown {
        suggestion_id: SuggestionId,
        ts_ms: u64,
    },
    Accepted {
        suggestion_id: SuggestionId,
        ts_ms: u64,
    },
    PartiallyAccepted {
        suggestion_id: SuggestionId,
        accepted_chars: usize,
        ts_ms: u64,
    },
    Rejected {
        suggestion_id: SuggestionId,
        ts_ms: u64,
    },
    Ignored {
        suggestion_id: SuggestionId,
        ts_ms: u64,
    },
    UndoneAfterAccept {
        suggestion_id: SuggestionId,
        ts_ms: u64,
    },
}

/// LSP-aligned diagnostic severity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DiagnosticSeverity {
    Error,
    Warning,
    Information,
    Hint,
}

/// Normalized diagnostic item stored in document session state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticItem {
    pub uri: DocumentUri,
    pub line_range: LineRange,
    pub byte_range: Option<ByteRange>,
    pub severity: DiagnosticSeverity,
    pub message: String,
    pub source: Option<String>,
    pub code: Option<String>,
}

/// Token consumption and optional provider billing metadata from a backend call.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    pub output_tokens: u64,
    pub billing_multiplier: Option<f64>,
    pub provider_cost_units: Option<f64>,
}

/// Termination reason reported when a backend stream finishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FinishReason {
    Stop,
    Length,
    Cancelled,
    Error,
}

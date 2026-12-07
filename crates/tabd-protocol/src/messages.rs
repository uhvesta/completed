//! Wire protocol messages: JSON-RPC 2.0 envelopes, LSP 3.18 DTOs,
//! `LspClientSignal`, `WireSuggestion`, `WirePlan`, and `LspNotification`.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tabd_core::{
    DocumentUri, LineCol, ModelTier, Outcome, PlanId, PresentationMode, ProtocolMethodsConfig,
    SafetyFlag, StepStatus, SuggestionId, SuggestionKind, SuggestionOrigin,
};
use tabd_engine::{PlanActionKind, StatusSnapshot};

/// Standard JSON-RPC 2.0 / LSP error codes.
pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
pub const INTERNAL_ERROR: i64 = -32603;
pub const SERVER_NOT_INITIALIZED: i64 = -32002;
pub const REQUEST_CANCELLED: i64 = -32800;

/// JSON-RPC 2.0 request/response identifier.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum JsonRpcId {
    Number(i64),
    String(String),
}

/// JSON-RPC 2.0 error object.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// Inbound JSON-RPC 2.0 request or notification.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    #[serde(default = "default_jsonrpc_version")]
    pub jsonrpc: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<JsonRpcId>,
    pub method: String,
    #[serde(default)]
    pub params: Option<Value>,
}

/// Outbound JSON-RPC 2.0 response envelope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    pub id: Option<JsonRpcId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

impl JsonRpcResponse {
    /// Constructs a successful JSON-RPC 2.0 response.
    pub fn ok(id: JsonRpcId, result: Value) -> Self {
        Self {
            jsonrpc: default_jsonrpc_version(),
            id: Some(id),
            result: Some(result),
            error: None,
        }
    }

    /// Constructs an error JSON-RPC 2.0 response.
    pub fn err(id: Option<JsonRpcId>, code: i64, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: default_jsonrpc_version(),
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.into(),
                data: None,
            }),
        }
    }
}

/// JSON-RPC 2.0 notification envelope (no `id`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcNotification {
    pub jsonrpc: String,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

impl JsonRpcNotification {
    /// Constructs a new JSON-RPC 2.0 notification.
    pub fn new(method: impl Into<String>, params: Option<Value>) -> Self {
        Self {
            jsonrpc: default_jsonrpc_version(),
            method: method.into(),
            params,
        }
    }
}

fn default_jsonrpc_version() -> String {
    "2.0".to_owned()
}

/// Standard LSP 0-based position (`{ line, character }`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct LspPosition {
    pub line: u32,
    #[serde(alias = "col")]
    pub character: u32,
}

impl LspPosition {
    pub const fn new(line: u32, character: u32) -> Self {
        Self { line, character }
    }
}

/// Standard LSP range (`{ start, end }`) using [`LspPosition`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct LspTextRange {
    pub start: LspPosition,
    pub end: LspPosition,
}

impl LspTextRange {
    pub const fn new(start: LspPosition, end: LspPosition) -> Self {
        Self { start, end }
    }
}

/// Wire range using [`LineCol`] coordinates in the negotiated `PositionEncoding`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct LspRange {
    pub start: LineCol,
    pub end: LineCol,
}

impl LspRange {
    pub const fn new(start: LineCol, end: LineCol) -> Self {
        Self { start, end }
    }
}

/// Client outcome report DTO accepted by `tabd/outcome` and `LspClientSignal::OutcomeReport`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "camelCase")]
pub enum ClientOutcomeDto {
    Shown {
        suggestion_id: SuggestionId,
        #[serde(default)]
        ts_ms: Option<u64>,
    },
    Accepted {
        suggestion_id: SuggestionId,
        #[serde(default)]
        ts_ms: Option<u64>,
    },
    PartiallyAccepted {
        suggestion_id: SuggestionId,
        accepted_chars: usize,
        #[serde(default)]
        ts_ms: Option<u64>,
    },
    Rejected {
        suggestion_id: SuggestionId,
        #[serde(default)]
        ts_ms: Option<u64>,
    },
    Ignored {
        suggestion_id: SuggestionId,
        #[serde(default)]
        ts_ms: Option<u64>,
    },
    UndoneAfterAccept {
        suggestion_id: SuggestionId,
        #[serde(default)]
        ts_ms: Option<u64>,
    },
}

impl ClientOutcomeDto {
    /// Converts this DTO into a core [`Outcome`], filling missing `ts_ms` from `fallback_ts_ms`.
    pub fn into_outcome(self, fallback_ts_ms: u64) -> Outcome {
        match self {
            Self::Shown {
                suggestion_id,
                ts_ms,
            } => Outcome::Shown {
                suggestion_id,
                ts_ms: ts_ms.unwrap_or(fallback_ts_ms),
            },
            Self::Accepted {
                suggestion_id,
                ts_ms,
            } => Outcome::Accepted {
                suggestion_id,
                ts_ms: ts_ms.unwrap_or(fallback_ts_ms),
            },
            Self::PartiallyAccepted {
                suggestion_id,
                accepted_chars,
                ts_ms,
            } => Outcome::PartiallyAccepted {
                suggestion_id,
                accepted_chars,
                ts_ms: ts_ms.unwrap_or(fallback_ts_ms),
            },
            Self::Rejected {
                suggestion_id,
                ts_ms,
            } => Outcome::Rejected {
                suggestion_id,
                ts_ms: ts_ms.unwrap_or(fallback_ts_ms),
            },
            Self::Ignored {
                suggestion_id,
                ts_ms,
            } => Outcome::Ignored {
                suggestion_id,
                ts_ms: ts_ms.unwrap_or(fallback_ts_ms),
            },
            Self::UndoneAfterAccept {
                suggestion_id,
                ts_ms,
            } => Outcome::UndoneAfterAccept {
                suggestion_id,
                ts_ms: ts_ms.unwrap_or(fallback_ts_ms),
            },
        }
    }
}

fn default_multi_cursor_count() -> usize {
    1
}

fn default_focused() -> bool {
    true
}

/// Client-to-server signals handled by `tabd/context`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum LspClientSignal {
    ContextUpdate {
        uri: DocumentUri,
        #[serde(default)]
        cursor: Option<LineCol>,
        #[serde(default)]
        selection: Option<(LineCol, LineCol)>,
        #[serde(default)]
        visible_range: Option<(LineCol, LineCol)>,
        #[serde(default = "default_multi_cursor_count")]
        multi_cursor_count: usize,
        #[serde(default)]
        completion_menu_open: bool,
        #[serde(default = "default_focused")]
        focused: bool,
        #[serde(default)]
        mode: Option<String>,
    },
    EditorInsertedText {
        uri: DocumentUri,
        version: i64,
        range: (LineCol, LineCol),
        text: String,
        cursor_after: LineCol,
    },
    EditClassification {
        uri: DocumentUri,
        version: i64,
        /// `"undo" | "redo" | "external"`
        source: String,
    },
    OutcomeReport(ClientOutcomeDto),
    PlanAction {
        plan_id: PlanId,
        action: PlanActionKind,
    },
}

/// Wire representation of a [`tabd_core::TextPatch`] with negotiated LSP coordinates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WirePatch {
    pub range: LspRange,
    pub old_text: String,
    pub new_text: String,
    pub word_segments: Vec<String>,
}

/// Wire representation of a [`tabd_core::Suggestion`] with negotiated LSP coordinates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WireSuggestion {
    pub id: SuggestionId,
    pub kind: SuggestionKind,
    pub presentation: PresentationMode,
    pub uri: DocumentUri,
    pub base_version: i64,
    pub patches: Vec<WirePatch>,
    pub cursor_target: Option<LineCol>,
    pub tier: ModelTier,
    pub origin: SuggestionOrigin,
    pub accept_prob: Option<f32>,
    pub safety_flags: Vec<SafetyFlag>,
    pub plan_ref: Option<(PlanId, usize, usize)>,
    pub created_ts_ms: u64,
}

/// Wire representation of a [`tabd_core::PlanStep`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WirePlanStep {
    pub step_index: usize,
    pub uri: DocumentUri,
    pub approx_line: u32,
    pub is_unopened: bool,
    pub suggestion: WireSuggestion,
    pub status: StepStatus,
}

/// Wire representation of a [`tabd_core::Plan`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WirePlan {
    pub id: PlanId,
    pub origin_event_id: u64,
    pub steps: Vec<WirePlanStep>,
    pub cursor_idx: usize,
    pub consecutive_rejects: u8,
    pub created_ts_ms: u64,
}

/// Server-to-client push notifications emitted by `LspServer`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(clippy::large_enum_variant)]
#[serde(tag = "method", content = "params")]
pub enum LspNotification {
    #[serde(rename = "tabd/suggestion")]
    Suggestion(WireSuggestion),
    #[serde(rename = "tabd/clearSuggestion")]
    ClearSuggestion { uri: DocumentUri, reason: String },
    #[serde(rename = "tabd/plan")]
    Plan(WirePlan),
    #[serde(rename = "tabd/consentRequired")]
    ConsentRequired {
        backend_id: String,
        endpoint: String,
        summary: String,
    },
    #[serde(rename = "tabd/statusUpdate")]
    StatusUpdate(StatusSnapshot),
}

impl LspNotification {
    /// Serializes this notification into a [`JsonRpcNotification`] using the configured
    /// method names from `methods`.
    pub fn to_json_rpc(&self, methods: &ProtocolMethodsConfig) -> JsonRpcNotification {
        match self {
            Self::Suggestion(s) => JsonRpcNotification::new(
                methods.notify_suggestion.clone(),
                serde_json::to_value(s).ok(),
            ),
            Self::ClearSuggestion { uri, reason } => JsonRpcNotification::new(
                methods.notify_clear_suggestion.clone(),
                Some(serde_json::json!({ "uri": uri, "reason": reason })),
            ),
            Self::Plan(p) => JsonRpcNotification::new(
                methods.notify_plan.clone(),
                serde_json::to_value(p).ok(),
            ),
            Self::ConsentRequired {
                backend_id,
                endpoint,
                summary,
            } => JsonRpcNotification::new(
                methods.notify_consent_required.clone(),
                Some(serde_json::json!({
                    "backend_id": backend_id,
                    "endpoint": endpoint,
                    "summary": summary,
                })),
            ),
            Self::StatusUpdate(status) => JsonRpcNotification::new(
                methods.notify_status_update.clone(),
                serde_json::to_value(status).ok(),
            ),
        }
    }
}

/// LSP `initialize` request parameters (subset relevant to `tabd`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeParams {
    #[serde(default)]
    pub capabilities: ClientCapabilities,
    #[serde(default)]
    pub root_uri: Option<String>,
}

/// LSP `ClientCapabilities` (subset relevant to position encoding negotiation).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientCapabilities {
    #[serde(default)]
    pub general: Option<GeneralClientCapabilities>,
}

/// LSP `GeneralClientCapabilities`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GeneralClientCapabilities {
    #[serde(default)]
    pub position_encodings: Option<Vec<String>>,
}

/// LSP `initialize` result payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeResult {
    pub capabilities: ServerCapabilities,
    pub server_info: ServerInfo,
}

/// LSP server capabilities advertised during `initialize`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerCapabilities {
    pub position_encoding: String,
    pub text_document_sync: TextDocumentSyncOptions,
    pub inline_completion_provider: bool,
}

/// Incremental document synchronization options.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextDocumentSyncOptions {
    pub open_close: bool,
    /// `1` = Full, `2` = Incremental.
    pub change: u8,
    pub save: SaveOptions,
}

/// Save notification options.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveOptions {
    pub include_text: bool,
}

/// Server identity metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerInfo {
    pub name: String,
    pub version: String,
}

/// Standard LSP `TextDocumentIdentifier`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TextDocumentIdentifier {
    pub uri: String,
}

/// Standard LSP `VersionedTextDocumentIdentifier`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct VersionedTextDocumentIdentifier {
    pub uri: String,
    pub version: i64,
}

/// Standard LSP `TextDocumentItem`.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TextDocumentItem {
    pub uri: String,
    pub language_id: String,
    pub version: i64,
    pub text: String,
}

/// `textDocument/didOpen` parameters.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DidOpenTextDocumentParams {
    pub text_document: TextDocumentItem,
}

/// `textDocument/didChange` parameters.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DidChangeTextDocumentParams {
    pub text_document: VersionedTextDocumentIdentifier,
    pub content_changes: Vec<TextDocumentContentChangeEvent>,
}

/// Single incremental or full-text content change entry.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextDocumentContentChangeEvent {
    #[serde(default)]
    pub range: Option<LspTextRange>,
    pub text: String,
}

/// `textDocument/didClose` parameters.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DidCloseTextDocumentParams {
    pub text_document: TextDocumentIdentifier,
}

/// `textDocument/didSave` parameters.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DidSaveTextDocumentParams {
    pub text_document: TextDocumentIdentifier,
    #[serde(default)]
    pub text: Option<String>,
}

/// `textDocument/publishDiagnostics` parameters.
#[derive(Debug, Clone, Deserialize)]
pub struct PublishDiagnosticsParams {
    pub uri: String,
    pub diagnostics: Vec<LspDiagnostic>,
}

/// Single LSP diagnostic item.
#[derive(Debug, Clone, Deserialize)]
pub struct LspDiagnostic {
    pub range: LspTextRange,
    #[serde(default)]
    pub severity: Option<u8>,
    pub message: String,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub code: Option<Value>,
}

/// LSP 3.18 `textDocument/inlineCompletion` parameters.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InlineCompletionParams {
    pub text_document: TextDocumentIdentifier,
    pub position: LspPosition,
    #[serde(default)]
    pub context: Option<InlineCompletionContext>,
}

/// LSP 3.18 `InlineCompletionContext`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InlineCompletionContext {
    /// `1` = Invoked (manual), `2` = Automatic.
    #[serde(default)]
    pub trigger_kind: Option<u32>,
}

/// LSP 3.18 `InlineCompletionList`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InlineCompletionList {
    pub items: Vec<InlineCompletionItem>,
}

/// LSP 3.18 `InlineCompletionItem`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InlineCompletionItem {
    pub insert_text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<LspTextRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter_text: Option<String>,
}

/// Trigger reason supported by `tabd/suggest` and Copilot-compatible aliases.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SuggestReason {
    Typing,
    Manual,
    Cycling,
    CursorMove,
    PostAccept,
    DemandWiden,
}

/// Parameters accepted by `tabd/suggest` and its aliases (`textDocument/inlineEdit`, `copilot/nes`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SuggestParams {
    #[serde(default)]
    pub uri: Option<DocumentUri>,
    #[serde(default)]
    pub text_document: Option<TextDocumentIdentifier>,
    #[serde(default)]
    pub position: Option<LspPosition>,
    #[serde(default)]
    pub reason: Option<SuggestReason>,
    #[serde(default)]
    pub context: Option<InlineCompletionContext>,
}

impl SuggestParams {
    /// Resolves target [`DocumentUri`] from either `uri` or `textDocument.uri`.
    pub fn resolve_uri(&self) -> Option<DocumentUri> {
        self.uri
            .clone()
            .or_else(|| self.text_document.as_ref().map(|t| DocumentUri::new(t.uri.clone())))
    }

    /// Returns `true` if this suggestion request is an explicit manual / demand-widen invocation.
    pub fn is_manual(&self) -> bool {
        matches!(
            self.reason,
            Some(SuggestReason::Manual | SuggestReason::DemandWiden)
        ) || self
            .context
            .as_ref()
            .and_then(|c| c.trigger_kind)
            == Some(1)
    }
}

/// Parameters for `tabd/plan`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanRequestParams {
    #[serde(default)]
    pub plan_id: Option<PlanId>,
    #[serde(default)]
    pub action: Option<String>,
}

/// Wire preview item returned when `tabd/plan` executes `preview` / `previewPlan`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepPreviewDto {
    pub step_index: usize,
    pub uri: DocumentUri,
    pub is_unopened: bool,
    pub old_text: String,
    pub new_text: String,
    pub safety_flags: Vec<SafetyFlag>,
}

/// Response returned by `tabd/plan`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanResponseDto {
    pub plan: Option<WirePlan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<Vec<StepPreviewDto>>,
}

/// Parameters for `tabd/consent`.
#[derive(Debug, Clone, Deserialize)]
pub struct ConsentParams {
    pub backend_id: String,
    pub endpoint: String,
    #[serde(default = "default_focused")]
    pub approved: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use tabd_core::{LineCol, TriggerPreset};

    #[test]
    fn client_signal_and_notification_serde_roundtrip() {
        let sig = LspClientSignal::ContextUpdate {
            uri: DocumentUri::from("file:///a.rs"),
            cursor: Some(LineCol::new(3, 5)),
            selection: None,
            visible_range: Some((LineCol::new(0, 0), LineCol::new(20, 0))),
            multi_cursor_count: 1,
            completion_menu_open: false,
            focused: true,
            mode: Some("insert".into()),
        };
        let v = serde_json::to_value(&sig).unwrap();
        assert_eq!(v["type"], "contextUpdate");
        let parsed: LspClientSignal = serde_json::from_value(v).unwrap();
        assert!(matches!(parsed, LspClientSignal::ContextUpdate { .. }));

        let sig2 = LspClientSignal::EditorInsertedText {
            uri: DocumentUri::from("file:///a.rs"),
            version: 2,
            range: (LineCol::new(0, 1), LineCol::new(0, 1)),
            text: ")".into(),
            cursor_after: LineCol::new(0, 1),
        };
        let v2 = serde_json::to_value(&sig2).unwrap();
        assert_eq!(v2["type"], "editorInsertedText");

        let methods = ProtocolMethodsConfig {
            notify_status_update: "custom/status".into(),
            ..Default::default()
        };
        let notif = LspNotification::StatusUpdate(StatusSnapshot {
            session_id: "s1".into(),
            workspace_hash: "h1".into(),
            local_only: true,
            consent_approved: true,
            trigger_preset: TriggerPreset::Balanced,
            active_uri: None,
            has_active_suggestion: false,
            active_plan_id: None,
            cache_hits: 0,
            total_requests: 0,
            session_cost_usd: 0.0,
            session_cache_savings_usd: 0.0,
            total_input_tokens: 0,
            total_cached_input_tokens: 0,
            total_output_tokens: 0,
            fast_backend: None,
            deep_backend: None,
        });
        let rpc = notif.to_json_rpc(&methods);
        assert_eq!(rpc.method, "custom/status");
    }
}

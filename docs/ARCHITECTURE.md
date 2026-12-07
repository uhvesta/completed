# Tabd — Rust Architecture Blueprint

> **Scope:** Single static Rust binary `tabd` (`crates/tabd-cli`) covering Phases 1–4 of [Ultimate tab completion research and spec.md](../Ultimate%20tab%20completion%20research%20and%20spec.md), plus thin editor clients in `editors/nvim` and `editors/vscode`.

---

## 1. Cargo Workspace Layout

The workspace is split into 6 acyclic crates so implementers can work in parallel once `tabd-core` types and the `BackendAdapter` trait contract are pinned.

```text
cmpd/
├── Cargo.toml                  # Workspace root (resolver = "2", shared deps, LTO release profile)
├── Cargo.lock
├── crates/
│   ├── tabd-core/              # Tier 0: Domain types, Rope/UTF-16 codec, Config, Presets, Security
│   ├── tabd-backends/          # Tier 1: BackendAdapter trait, SSE/NDJSON parsers, 5 adapters + Mock
│   ├── tabd-engine/            # Tier 2: All 13 core algorithms & daemon coordinator
│   ├── tabd-protocol/          # Tier 3: LSP over stdio + optional 127.0.0.1 OpenAI HTTP proxy
│   ├── tabd-eval/              # Tier 3: Trace JSONL, Replay harness, 200-case Bench, Export, Trainer
│   └── tabd-cli/               # Tier 4: Single static `tabd` binary + subcommands
├── editors/
│   ├── nvim/                   # Neovim 0.12+ thin Lua plugin
│   └── vscode/                 # VS Code TypeScript extension
└── docs/
    └── ARCHITECTURE.md
```

### Crate Dependency DAG & Static Binary Stack

```text
                 ┌───────────┐
                 │ tabd-core │  (zero workspace deps)
                 └─────┬─────┘
                       │
                 ┌─────▼─────────┐
                 │ tabd-backends │
                 └─────┬─────────┘
                       │
                 ┌─────▼───────┐
                 │ tabd-engine │
                 └──┬───────┬──┘
                    │       │
        ┌───────────▼──┐  ┌─▼─────────┐
        │tabd-protocol │  │ tabd-eval │  (no edge between protocol & eval)
        └───────────┬──┘  └─┬─────────┘
                    │       │
                 ┌──▼───────▼──┐
                 │  tabd-cli   │  -> static binary `tabd`
                 └─────────────┘
```

**Dependency & Static Linking Rules:**
- **Zero C/OpenSSL FFI in default build:** `tokio`, `reqwest` (`rustls-tls`), `ropey`, `similar` (Histogram + word/char diff), `ignore`, `regex`, `aho-corasick`, `sha2`, `hyper`, `clap`, `serde`/`serde_json`/`toml`, `tokio-util` (`CancellationToken`).
- **Syntax snapping without C toolchains:** `ScopeResolver` trait in `tabd-engine` defaults to a pure-Rust indentation + delimiter/header analyzer (`IndentBraceScopeResolver`, <50 µs, zero C deps). An optional cargo feature (`tree-sitter`) can implement `ScopeResolver` later without touching any other module.
- **Trait inversion for traces:** `TraceSink` trait lives in `tabd-core`. `tabd-engine` and `tabd-protocol` accept `Arc<dyn TraceSink>`, so `tabd-engine` does not depend on `tabd-eval`, enabling parallel development of `tabd-protocol` and `tabd-eval`.

### Module Breakdown per Crate

| Crate | Modules | Phase |
| --- | --- | --- |
| `tabd-core` | `document` (Rope + PositionCodec), `types` (EditEvent, Suggestion, Plan, Outcome), `config` (Config, Presets, Language/Path overrides), `capabilities`, `clock` (SystemClock/VirtualClock), `trace_sink`, `filter_model` (GBDT/stump inference struct), `security/` (`ignore`, `secrets`, `output_validator`, `safety_flagger`, `quota`, `consent`) | P1–P4 |
| `tabd-backends` | `adapter` (`BackendAdapter` trait, `BackendRequest`, `StreamEvent`), `sse`, `ndjson`, `native_next_edit` (llama.cpp, Ollama, vLLM, Inception), `native_fim` (llama.cpp `/infill`, Ollama, Codestral, DeepSeek), `chat_predicted` (OpenAI `gpt-4.1`/`4o`, Fireworks, Cerebras), `chat_cached` (Anthropic, OpenAI, OpenRouter), `agent_sdk` (Copilot SDK & Claude Agent SDK kept-alive process bridges), `mock` (`MockBackend`) | P1–P2 |
| `tabd-engine` | `session`, `coalescer`, `context`, `scope`, `prompt`, `stream_diff`, `cache`, `plan`, `filter`, `trigger`, `cascade`, `engine` (actor loop) | P1–P4 |
| `tabd-protocol` | `transport` (stdio Content-Length framing, single writer task), `codec` (UTF-16/8/32 translation), `lsp_handlers` (LSP 3.18 + Copilot/Tabd custom methods), `ipc` (optional `0600` Unix socket for `tabd status`), `http_proxy` (disabled by default, loopback-only OpenAI proxy) | P1–P2 |
| `tabd-eval` | `trace_log` (JSONL writer, redaction, ignore check, 30d retention/purge), `replay` (virtual clock + 8 metrics), `bench` (200-case span suite w/ lookalike negatives), `export` (`zeta` & `sweep` formats), `trainer` (local GBDT/stump trainer w/ 0.25 cost ratio) | P1, P4 |
| `tabd-cli` | `main`, `cmd_lsp`, `cmd_status`, `cmd_config`, `cmd_trace`, `cmd_replay`, `cmd_bench`, `cmd_filter` | P1–P4 |

---

## 2. Exact Trait & Data Structure Contracts

All crates code against these exact canonical interfaces.

### 2.1 `tabd-core`: Positions, Documents, Events, Suggestions, Plans, Outcomes

```rust
// crates/tabd-core/src/document.rs
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PositionEncoding { Utf8, Utf16, Utf32 }

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DocumentUri(pub String); // Canonical file:// URI

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ByteOffset(pub usize);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineCol { pub line: u32, pub col: u32 } // col unit matches negotiated PositionEncoding

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ByteRange { pub start: ByteOffset, pub end: ByteOffset }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineRange { pub start_line: u32, pub end_line_excl: u32 }

pub struct Document {
    pub uri: DocumentUri,
    pub path: Option<PathBuf>,
    pub language_id: String,
    pub version: i64,
    pub rope: ropey::Rope,
    pub sha256: [u8; 32],
}

impl Document {
    pub fn to_byte_offset(&self, pos: LineCol, enc: PositionEncoding) -> Result<ByteOffset, PositionError>;
    pub fn from_byte_offset(&self, offset: ByteOffset, enc: PositionEncoding) -> LineCol;
    pub fn apply_change(
        &mut self,
        range: Option<(LineCol, LineCol)>,
        text: &str,
        new_version: i64,
        enc: PositionEncoding,
    ) -> Result<AppliedDelta, PositionError>;
}

pub struct AppliedDelta {
    pub byte_range: ByteRange,
    pub old_line_range: LineRange,
    pub new_line_range: LineRange,
    pub removed_text: String,
    pub inserted_text: String,
    pub cursor_hint: ByteOffset,
}
```

```rust
// crates/tabd-core/src/types.rs
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RequestId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SuggestionId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PlanId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EditSource {
    User,
    EditorAutoInsert,        // Auto-closed brackets/quotes inserted ahead of cursor
    AcceptedSuggestion(SuggestionId),
    External,                // Format-on-save, git, external tool
    UndoRedo,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EditEvent {
    pub id: u64,
    pub uri: DocumentUri,
    pub start_ts_ms: u64,
    pub end_ts_ms: u64,
    pub line_span: LineRange,
    pub before_text: String,
    pub after_text: String,
    pub context_before: String,  // Up to 3 lines before line_span for unified diff rendering
    pub context_after: String,   // Up to 3 lines after line_span
    pub source: EditSource,
    pub token_estimate: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SuggestionKind { Completion, Edit, Jump }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PresentationMode { GhostText, InlineDiff, Jump }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModelTier { Fast, Deep }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SuggestionOrigin { Fresh, TypeThrough, Speculative, PlanStep }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SafetyFlag {
    AddedUrl(String),
    ShellCommand(String),
    DependencyChange(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TextPatch {
    pub byte_range: ByteRange,
    pub old_text: String,
    pub new_text: String,
    pub word_segments: Vec<String>,   // For word-accept increments
}

#[derive(Debug, Clone, Serialize, Deserialize)]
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
    pub plan_ref: Option<(PlanId, usize, usize)>, // (plan_id, step_index, total_steps)
    pub created_ts_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContentAnchor {
    pub target_lines: Vec<String>,
    pub context_before: Vec<String>,  // 2 lines
    pub context_after: Vec<String>,   // 2 lines
    pub approx_line: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StepStatus { Pending, Active, Accepted, Rejected, Invalidated }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanStep {
    pub step_index: usize,
    pub uri: DocumentUri,
    pub anchor: ContentAnchor,
    pub unopened_file_hash: Option<[u8; 32]>,
    pub suggestion: Suggestion,
    pub status: StepStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Plan {
    pub id: PlanId,
    pub origin_event_id: u64,
    pub steps: Vec<PlanStep>,
    pub cursor_idx: usize,
    pub consecutive_rejects: u8,
    pub created_ts_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Outcome {
    Shown { suggestion_id: SuggestionId, ts_ms: u64 },
    Accepted { suggestion_id: SuggestionId, ts_ms: u64 },
    PartiallyAccepted { suggestion_id: SuggestionId, accepted_chars: usize, ts_ms: u64 },
    Rejected { suggestion_id: SuggestionId, ts_ms: u64 },
    Ignored { suggestion_id: SuggestionId, ts_ms: u64 },
    UndoneAfterAccept { suggestion_id: SuggestionId, ts_ms: u64 },
}
```

### 2.2 `tabd-core`: Config, Presets, Capabilities, Security, Clock & TraceSink

```rust
// crates/tabd-core/src/capabilities.rs
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PromptFormat { Zeta2_1, Sweep, Instinct, MarkerChat, WindowRewrite, Fim }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PromptCacheMode { None, Implicit, ExplicitBreakpoints }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackendCapabilities {
    pub fim: bool,
    pub predicted_output: bool,
    pub prompt_cache: PromptCacheMode,
    pub warm: bool,
    pub grammar_prefix: bool,
    pub supports_streaming: bool,
    pub supports_stop_sequences: bool,
    pub context_tokens: usize,
    pub max_output_tokens: usize,
    pub billing_tracked: bool,
}

// crates/tabd-core/src/config.rs
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BackendPreset { LocalSmall, HostedFast, Quality }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TriggerPreset { Eager, Balanced, Frugal }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackendConfig {
    pub adapter: String,                  // openai-compatible | anthropic | ollama | llamacpp-infill | mistral-fim | deepseek-fim | inception | copilot-sdk | claude-agent-sdk | mock
    pub base_url: Option<String>,
    pub api_key_env: Option<String>,
    pub model: String,
    pub format: PromptFormat,
    pub fim_template: Option<String>,     // "auto" or explicit template name (qwen, codestral, deepseek, llama3, starcoder)
    pub capabilities: Option<BackendCapabilities>,
    pub context_tokens: Option<usize>,
    pub max_output_tokens: Option<usize>,
    pub requests_per_hour: Option<u32>,
    pub tokens_per_day: Option<u64>,
    pub tools: Option<String>,            // "none" enforced for agent SDKs
    pub max_turns: Option<u32>,           // 1 enforced for agent SDKs
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub backend_preset: BackendPreset,
    pub trigger_preset: TriggerPreset,
    pub local_only: bool,
    pub fast: Option<BackendConfig>,
    pub deep: Option<BackendConfig>,
    pub context: ContextConfig,       // window: 5 above / 10 below; history: 10 events / 1500 tok; retrieval: 1000 tok
    pub filter: FilterConfig,         // cost_ratio = 0.25, model_path
    pub plan: PlanConfig,             // max_sites = 8, deep_budget_ms = 2000
    pub security: SecurityConfig,     // extra_ignore_globs, max_file_bytes, quota caps
    pub protocol: ProtocolConfig,     // configurable method names
    pub http_proxy: HttpProxyConfig,  // enabled = false, bind = "127.0.0.1:0", rate_limit_rpm
    pub trace: TraceConfig,           // enabled = true, retention_days = 30, dir
    pub overrides: Vec<ScopedOverride>, // per-language / per-path overrides
}

// crates/tabd-core/src/filter_model.rs
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FilterFeatures {
    pub is_mid_identifier: bool,
    pub chars_after_cursor: u16,
    pub ms_since_last_edit: u32,
    pub typing_speed_cps: f32,
    pub recent_accept_count: u16,
    pub recent_reject_count: u16,
    pub added_chars: u16,
    pub removed_chars: u16,
    pub just_deleted_text: bool,
    pub is_cache_hit: bool,
    pub has_diagnostic_near_cursor: bool,
    pub tier_is_deep: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FilterModel {
    pub version: u32,
    pub base_logit: f32,
    pub trees: Vec<DecisionTree>, // Depth <= 2 decision stumps/trees trained by tabd-eval
}
impl FilterModel {
    pub fn predict_accept_prob(&self, f: &FilterFeatures) -> f32;
}
```

```rust
// crates/tabd-core/src/clock.rs & trace_sink.rs
pub trait Clock: Send + Sync {
    fn now_ms(&self) -> u64;
}

pub trait TraceSink: Send + Sync {
    fn record(&self, rec: TraceRecord);
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceRecord {
    pub ts_ms: u64,
    pub session_id: String,
    pub workspace_hash: String,
    pub kind: TraceEventKind, // DocOpen, DocChange, CursorMove, Diagnostic, Request, SuggestionShown, Outcome, RetainedCheck, PlanEvent, QuotaUsage
}
```

```rust
// crates/tabd-core/src/security/mod.rs
pub trait SecretGuard: Send + Sync {
    fn scan_outgoing(&self, text: &str) -> Result<(), SecretBlockedError>;
    fn redact_for_trace(&self, text: &str) -> String;
}

pub struct QuotaTracker { /* DashMap/Mutex per backend: sliding 1h req timestamps, UTC day tokens, billing units */ }
impl QuotaTracker {
    pub fn check_budget(&self, backend_id: &str) -> Result<QuotaSnapshot, QuotaExceeded>;
    pub fn record_usage(&self, backend_id: &str, usage: &TokenUsage);
}
```

### 2.3 `tabd-backends`: `BackendAdapter` & Streaming Contract

```rust
// crates/tabd-backends/src/adapter.rs
#[derive(Debug, Clone)]
pub enum PromptPayload {
    RawText { prompt: String, stop: Vec<String> },
    Fim { prefix: String, suffix: String, extra_chunks: Vec<FimExtraChunk>, stop: Vec<String> },
    Chat {
        messages: Vec<ChatMessage>,     // Cache breakpoints annotated per message/block
        predicted_output: Option<String>,
        stop: Vec<String>,
        session_id: String,             // Sticky routing for OpenRouter
    },
}

#[derive(Debug, Clone)]
pub struct BackendRequest {
    pub request_id: RequestId,
    pub tier: ModelTier,
    pub format: PromptFormat,
    pub payload: PromptPayload,
    pub max_tokens: usize,
    pub temperature: f32,
    pub required_prefix: Option<String>, // Token boundary backup enforcement
    pub workspace_session_id: String,
}

#[derive(Debug, Clone)]
pub struct WarmRequest {
    pub payload: PromptPayload,
    pub workspace_session_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FinishReason { Stop, Length, Cancelled, Error }

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
    pub billing_multiplier: Option<f64>,
    pub provider_cost_units: Option<f64>,
}

#[derive(Debug, Clone)]
pub enum StreamEvent {
    TextDelta(String),
    Completed { finish_reason: FinishReason, usage: TokenUsage },
}

pub type StreamBox = Pin<Box<dyn futures_core::Stream<Item = Result<StreamEvent, BackendError>> + Send>>;

#[async_trait::async_trait]
pub trait BackendAdapter: Send + Sync {
    fn id(&self) -> &str;
    fn is_local(&self) -> bool;
    fn endpoint_summary(&self) -> &str;
    fn capabilities(&self) -> &BackendCapabilities;
    async fn stream_complete(
        &self,
        req: BackendRequest,
        cancel: CancellationToken,
    ) -> Result<StreamBox, BackendError>;
    async fn warm_cache(
        &self,
        req: WarmRequest,
        cancel: CancellationToken,
    ) -> Result<Option<TokenUsage>, BackendError>;
    async fn health_check(&self) -> Result<(), BackendError>;
}
```

### 2.4 `tabd-engine`: Store, Trigger, Prompt, Diff & Engine Contracts

```rust
// crates/tabd-engine/src/session.rs
pub trait DocumentStore: Send + Sync {
    fn get(&self, uri: &DocumentUri) -> Option<&Document>;
    fn cursor(&self, uri: &DocumentUri) -> Option<ByteOffset>;
    fn multi_cursor_count(&self, uri: &DocumentUri) -> usize;
    fn is_completion_menu_open(&self, uri: &DocumentUri) -> bool;
    fn diagnostics_near(&self, uri: &DocumentUri, lines: LineRange) -> Vec<DiagnosticItem>;
    fn recent_files(&self) -> Vec<DocumentUri>;
}

// crates/tabd-engine/src/trigger.rs
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerReason {
    Pause,
    PostAccept,
    EventClosed,
    CursorJump,
    NewLine,
    DiagnosticAppeared,
    Manual,
    DemandWiden,
    Cycling,
    Warming,
}

#[derive(Debug, Clone)]
pub enum TriggerAction {
    None,
    ServeCached(Suggestion),
    RequestFast { reason: TriggerReason, speculative_from: Option<SuggestionId> },
    RequestDeep { reason: TriggerReason, scope: RequestScope },
    WarmPrefix,
    InvalidateAndHide,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestScope { EditableWindow, EnclosingFunction, Selection(ByteRange), FilePlan }

// crates/tabd-engine/src/prompt.rs
#[derive(Debug, Clone)]
pub struct OfferedSpan {
    pub span_id: u32,
    pub uri: DocumentUri,
    pub line_range: LineRange,
    pub byte_range: ByteRange,
    pub original_lines: Vec<String>,
    pub anchor: ContentAnchor,
}

#[derive(Debug, Clone)]
pub struct BuiltPrompt {
    pub request: BackendRequest,
    pub offered_spans: Vec<OfferedSpan>,
    pub cursor_token_prefix: String,
    pub editable_window_bytes: ByteRange,
}
```

### 2.5 `tabd-protocol`: Inbound & Outbound Wire Types

```rust
// crates/tabd-protocol/src/messages.rs
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum LspClientSignal {
    ContextUpdate {
        uri: DocumentUri,
        cursor: Option<LineCol>,
        selection: Option<(LineCol, LineCol)>,
        visible_range: Option<(LineCol, LineCol)>,
        multi_cursor_count: usize,
        completion_menu_open: bool,
        focused: bool,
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
        source: String, // "undo" | "redo" | "external"
    },
    OutcomeReport(ClientOutcomeDto),
    PlanAction { plan_id: PlanId, action: PlanActionKind },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "method", content = "params")]
pub enum LspNotification {
    #[serde(rename = "tabd/suggestion")]
    Suggestion(WireSuggestion),
    #[serde(rename = "tabd/clearSuggestion")]
    ClearSuggestion { uri: DocumentUri, reason: String },
    #[serde(rename = "tabd/plan")]
    Plan(WirePlan),
    #[serde(rename = "tabd/consentRequired")]
    ConsentRequired { backend_id: String, endpoint: String, summary: String },
    #[serde(rename = "tabd/statusUpdate")]
    StatusUpdate(StatusSnapshot),
}
```

---

## 3. Core Algorithms & Critical Specifications

### 3.1 Session State, Edit Coalescing & Context Engine
- **Position encoding:** Client encoding (`Utf16` default, `Utf8`/`Utf32` negotiated in `initialize`) is converted once at `tabd-protocol` entry/exit via `Document::to_byte_offset` / `from_byte_offset`. All `tabd-engine` math runs on UTF-8 `ByteOffset` and 0-based lines.
- **Session gating:**
  - `multi_cursor_count > 1` -> cancel in-flight streams, emit `ClearSuggestion`, suppress all requests.
  - `completion_menu_open == true` -> menu owns `Tab`; daemon keeps tracking edits and holds cached suggestion without stealing `Tab`.
  - `EditSource::UndoRedo` -> if undoing an accepted suggestion, record `Outcome::UndoneAfterAccept` (counts as reject for filter/trace); **never** trigger a model request.
  - `EditSource::External` (format-on-save, external tool) -> mutate `Document` rope, drop any pending suggestions/plan steps touching modified lines, **never** append to `EditCoalescer`.
- **Edit history coalescer (`EditCoalescer`):**
  - Merge consecutive `EditSource::User` edits in the same `DocumentUri` if `delta_ts <= 1000 ms` AND touched line distance `<= 8` lines from active `PendingEvent.line_span`.
  - Close `PendingEvent` on: 1s idle, cursor jump `> 8` lines, or active file change.
  - On close: if `before_text == after_text` (cancelling edits like type+backspace), discard.
  - **Half-eviction for prefix cache stability:** Closed ring capacity is `10..=16` events (default `10`) and `1,000..=2,000` tokens (default `1,500`). When inserting exceeds either limit, **evict the oldest `len / 2` events in one batch** (repeating if still over token budget) so the prompt's history prefix remains unchanged across most requests.
- **Context engine & retrieval gate:**
  - Sections packed strictly at line boundaries in priority order:
    1. Current file window around cursor.
    2. Closed edit history (`1,500` tokens default).
    3. Diagnostics within `±20` lines of cursor or on lines touched by the last closed edit.
    4. BM25 chunks from the recently-viewed/edited file ring (excluding ignored/oversized/secret files).
    5. Optional whole-workspace BM25 index (background incremental updater).
  - **Retrieval gate:** Extract identifiers in `[cursor_line - 20, cursor_line + 20]`. Skip step 5 whenever every non-keyword identifier already appears in sections 1–4.
  - **Cache pinning:** Retrieved chunks (steps 4–5) update **only** on active file change or after `> 10 s` idle, never on a timer mid-typing.

### 3.2 Cache-Stable Prompt Builder, Formats & Token Boundary Backup
- **Prompt section order (slowest -> fastest):**
  1. Static system instructions (including marker-span grammar & `NO_EDIT` sentinel).
  2. Retrieved chunks wrapped in `<context_data path="..." trust="untrusted">` (pinned per file/idle).
  3. Closed edit history (append-only, half-evicted).
  4. Surrounding current-file prefix/suffix outside editable window.
  5. Active in-progress edit delta.
  6. Editable window (default `5` lines above, `10` below, snapped via `ScopeResolver` to nearest enclosing block/statement boundary, split into ~6-line numbered span blocks) + cursor marker.
- **Supported formats (`PromptFormat`):**
  - `zeta2_1`: Zeta 2.1 numbered span markers (`<|editable_region_start|>`, `<|user_cursor_is_here|>`, span tags) + unified diffs for edit history.
  - `sweep`: `original_file` / `current_file` / `updated_file` pseudo-files separated by `<|file_sep|>`.
  - `instinct`: Continue Instinct diff history + compact 1-above / 5-below editable window.
  - `marker-chat`: Chat messages with numbered marker spans (`<span id="N">...</span>`) and `NO_EDIT` sentinel; editable window (~16 lines default) split into ~6-line syntax-snapped blocks; multi-site plans place numbered spans across files.
  - `window-rewrite`: Single editable window rewrite paired with original window in `predicted_output` where supported.
  - `fim`: Native Fill-in-the-Middle with `fim_template` lookup (`auto` resolved by model family or structured `/infill` `input_prefix`/`input_suffix`/`input_extra`).
- **Prompt cache breakpoints:** For `ExplicitBreakpoints` (`anthropic`), place `cache_control: ephemeral` after section 2 and section 3 (once `>= 512` tokens). For OpenRouter (`chat_cached`), set `provider.sort = "latency"` and stable workspace `session_id`.
- **Zero-output warming:** On file focus and typing pauses, if `caps.warm` is true, emit a `WarmRequest` over sections 1–3 (`max_tokens = 1` / Anthropic warm mode).
- **Token boundary backup:** If byte immediately left of cursor is `[a-zA-Z0-9_]`, walk backward to identifier start to capture `cursor_token_prefix`. Set `required_prefix = Some(cursor_token_prefix)`. If `!caps.grammar_prefix`, `StreamProcessor` verifies the emitted replacement at cursor begins with `cursor_token_prefix`; mismatch discards the suggestion.

### 3.3 Strict Marker-Span Streaming Parser & 2-Line Resync Early Emit

```text
  StreamChunk(delta)
         │
         ▼
  ┌─────────────────────────┐  malformed tag / length cap hit mid-span
  │  Marker-Span FSM        ├─────────────────────────────────────────► DISCARD WHOLE ANSWER
  │  (per span_id buffer)   │
  └──────┬──────────────────┘
         │ valid complete line inside span_id
         ▼
  ┌─────────────────────────┐  stream copies unchanged a line in
  │  Stale-Stream Check     ├─────────────────────────────────────────► CANCEL STREAM
  └──────┬──────────────────┘  user_modified_lines_since_request
         │ ok
         ▼
  ┌─────────────────────────┐  2 consecutive lines match orig_lines
  │  Incremental Line Diff  ├─────────────────────────────────────────► EMIT HUNK EARLY
  │  (NO early stop on =)   │  (after a changed hunk)
  └─────────────────────────┘
```

**Exact Streaming Invariants:**
1. **Independent multi-span tracking:** `StreamProcessor` maintains `spans: HashMap<u32, SpanState>` (`Pending`, `Open { buf, start_order }`, `Closed { new_text }`) keyed by `span_id`. Each `span_id` must exist in `BuiltPrompt.offered_spans`. A span is valid **iff** its own `start_marker(id)` arrived before `end_marker(id)`, allowing multi-span responses to complete spans in any order without corrupting sibling spans.
2. **Strict truncation & malformed guard (fail-closed):**
   - Never apply an unclosed span.
   - If `StreamEvent::Completed { finish_reason: FinishReason::Length, .. }` occurs while any span is still `Open`, OR if any marker syntax is corrupted/duplicate/references an unoffered `span_id`, **discard the entire response**. Automatic span output cap is `160` tokens (`>= 512` for on-demand).
   - If `NO_EDIT` sentinel arrives cleanly, emit `NoEdit` (used by filter/benchmark/on-demand).
3. **2-line resync early emit:**
   - Inside an `Open` span (or `WindowRewrite` buffer), each completed line (`\n`) is matched incrementally against `offered_span.original_lines`.
   - Once a modified hunk has ended and **2 consecutive streamed lines match `original_lines` identically**, commit that hunk via `similar::Algorithm::Histogram` + word/char refinement and emit immediately to the editor without waiting for `end_marker`.
   - **Prohibited optimization:** **NEVER** stop generation early just because streamed lines match `original_lines` from the top (`NO early stop on unchanged output`), because real edits frequently sit below the cursor.
4. **Early cancellation triggers:** Cancel stream within 1 event-loop turn on: (a) suggestion accepted, (b) user typing contradicts streamed hunk, (c) stream echoes unchanged a line in `user_modified_lines_since_request`, or (d) all offered spans closed (`NO_EDIT` or every expected span closed).
5. **Presentation classification:** Pure single-point insertion at cursor -> `GhostText`; edits within visible viewport (`±15` lines of cursor) -> `InlineDiff`; edits further in file or another file -> `Jump`.

### 3.4 Fail-Closed Type-Through, Auto-Inserted Text & Rebase

Let active suggestion `S` transform buffer slice `[S.start .. S.end]` from `orig` to `pred` (anchored by `S.base_version` and `S.base_sha256`).

When `AppliedDelta` changes the active document from `V_old` to `V_new`:
1. **Stale in-flight guard:** Mark every line touched by `AppliedDelta` in `in_flight_req.user_modified_lines`. Keep the in-flight request alive ONLY if its already-streamed tokens do not contradict `V_new`; abort immediately if the stream subsequently echoes any marked line unchanged.
2. **Fail-closed over-deletion invariant:**
   - Let `S` delete range `D_S` within `[S.start .. S.end]` and preserve prefix/suffix bytes `P_S`.
   - If `AppliedDelta.removed_text` deletes **any byte outside `[S.start .. S.end]`** OR deletes bytes inside `P_S` that `S` preserves (user deleted *more* than `S` removes), **FAIL CLOSED**: immediately drop `S` and its `speculative_next` (`TriggerAction::InvalidateAndHide`). `Tab` must never resurrect text the user deleted.
3. **Editor-inserted text signal (`EditorAutoInsert`):**
   - Client sends `LspClientSignal::EditorInsertedText { range, text, cursor_after }` when auto-closing brackets/quotes (`)`, `]`, `}`, `"`, `'`).
   - Instead of comparing cursor-to-end strictly as raw user divergence, `SuggestionCache` matches the auto-inserted closing delimiter against the expected suffix of `pred`:
     - If `pred` ends with (or contains at the matching nesting depth) `text`, consume that suffix slot, preserve the inner unaccepted prediction ahead of `cursor_after`, and update `S.patches` + `S.cursor_target` onto `V_new`.
     - If `text` does not align with `pred`'s closing delimiter, fail closed and invalidate `S`.
4. **Standard type-through match (`EditSource::User`):**
   - Extract minimal diff prefix/insertion `ins` between `orig` and `pred`. If user inserted `u_text` matching a strict prefix of `ins` (or deleted a strict subset of `S`'s expected deletions), advance `S`'s remaining patch (`SuggestionOrigin::TypeThrough`) onto `V_new` and serve in `< 20 ms` with **zero model call**.
5. **Rebase & replacement policy:**
   - When a fresh model response arrives for an earlier `base_version`, rebase `S_new` onto the current document by replaying unconflicted user deltas onto `S_new`'s anchor range (fail closed on overlap conflict).
   - Compare `S_new` vs currently visible `S_curr` (both rebased to `current_version`): replace `S_curr` only if `S_curr` is invalid OR `S_new` covers strictly more unaccepted edit distance / higher filter score.
6. **Speculative follow-up (depth = 1):**
   - When `S` is shown (`Shown`), clone post-accept `Document` state `apply(doc, S)` in memory and launch 1 speculative fast-tier request (`depth = 1`, never chains to depth 2). Attach to `S.speculative_next`. Promote immediately on `Accepted`; cancel & drop immediately on `Rejected` or invalidation.

### 3.5 Edit Propagation Plan, Re-Anchoring & Invalidation

Triggered automatically by `EditEventClosed` (deep tier, 2 s budget) or `DemandWiden`:
1. **Candidate site generation (4 rules + fallback, `< 5 ms`, max 8 sites):**
   - *Rule 1 (Renamed identifier):* extract identifier diff `old_id -> new_id` from closed event; locate occurrences of `old_id` in active file, recent ring, and gated workspace index.
   - *Rule 2 (Changed signature):* if closed edit touches a function/method declaration header (`ScopeResolver`), locate call sites of that symbol.
   - *Rule 3 (Token-level replacement incl. deletions):* extract minimal token substitution `T_old -> T_new` (allowing `T_new == ""` for repeated deletions); match other lines containing `T_old` with similar surrounding tokens.
   - *Rule 4 (Caused diagnostics):* collect error/warning diagnostics appearing on other lines/files after the closed edit.
   - *Fallback:* lines sharing rare identifiers with the closed edit, ranked by cursor distance and identifier overlap.
2. **Batched marker-span call:** Format up to 8 sites (`uri`, `±3` context lines, unique `span_id`) into one deep-tier `MarkerChat` prompt. Model emits either an edit or `NO_EDIT` per `span_id`. Drop `NO_EDIT` sites; build ordered `PlanQueue` (nearest in-file step first, then other open files, then unopened disk files).
3. **Unopened cross-file hashing:** Read unopened target file from disk once during plan construction, compute `sha256`, store in `PlanStep.unopened_file_hash`. Before rendering/applying that step, re-read disk and verify `sha256` matches; drop step on mismatch.
4. **Content re-anchoring & invalidation rules:**
   - On every document delta in `uri`:
     - Re-anchor every `Pending` step in `uri` by searching for `ContentAnchor` (`context_before + target_lines + context_after`) within `±64` lines of `approx_line`, then full file if needed.
     - If any line of `target_lines` changed or anchor fails unique resolution -> mark step `StepStatus::Invalidated` and remove from queue.
   - **Whole-plan rebuild triggers:**
     1. User edits lines inside the `origin_event_id` region (changing the source edit being propagated, e.g. renaming again).
     2. User rejects **2 consecutive steps** (`plan.consecutive_rejects >= 2`).
     -> Cancel active plan and schedule fresh propagation plan build.
5. **Two-step jump & bulk accept:** First `Tab` jumps cursor to step site (showing target path + diff if cross-file); second `Tab` applies step. `AcceptPlan` bulk-applies remaining steps **only** after every remaining step's diff preview (plus any `SafetyFlag` warnings) has been presented to the user.

### 3.6 Trigger Policy, Cascade & 3-Stage Filter
- **Trigger policy (`TriggerPolicy`):**
  - Rolling `median_gap_ms` over last 32 inter-keystroke intervals.
  - Adaptive pause: `clamp(2 * median_gap_ms, 150, 500)`, scaled by `1.3x` when mid-identifier (`[a-zA-Z0-9_]` left/right of cursor), bounded by preset:
    - `Eager`: `0 ms` (local models)
    - `Balanced`: adaptive `150..=500 ms`
    - `Frugal`: `max(300, adaptive)` ms (default for SDK/metered APIs)
  - **Never mid-burst:** reset pause timer whenever keys arrive faster than active pause; serve synchronously from `SuggestionCache` only.
  - **Zero-wait events:** `PostAccept`, `EventClosed`, `CursorJump`, `NewLine`, `DiagnosticAppeared`, `Manual`, `DemandWiden`.
- **Model cascade:**
  - `Fast` tier handles pause/event/speculative local edits (`160` token cap).
  - `Deep` tier handles propagation plans and `Manual` / `DemandWiden` (`>= 512` token cap, enclosing function or selection scope, multiple alternatives for cycling, filter bypassed, returns explicit `NoEdit` notice if model emits nothing).
  - **Display invariant:** Deep tier never overwrites an already-visible fast-tier suggestion; it only fills an empty slot or enqueues a `Plan`.
- **Show / suppress filter (`SuggestionFilter`):**
  - *Stage 1 (Hard veto):* whitespace-only diff, reverts last closed edit, repeats a recently rejected `(target_text, new_text)` hash, duplicates next 1–3 following lines, or violates `cursor_token_prefix`.
  - *Stage 2 (Feature scorer):* `is_mid_identifier`, `chars_after_cursor`, `ms_since_last_edit`, `typing_speed_cps`, `recent_accepts`, `recent_rejects`, `added_chars`, `removed_chars`, `just_deleted`, `is_cache_hit`, `diagnostic_near_cursor`, `tier`.
  - *Stage 3 (Local GBDT/stumps — Phase 4):* loads `~/.local/share/tabd/filter_model.json`; computes `p_accept`. Shows suggestion iff `p_accept >= cost_ratio` (`0.25` default).

### 3.7 Security & Privacy Boundary

| Boundary | Exact Enforcement Mechanism | Phase |
| --- | --- | --- |
| **Ignore & Generated Files** | `IgnorePolicy` uses `ignore` crate (`.gitignore`, `.ignore`, `.tabdignore`, global gitignore) + hardcoded patterns (`.env*`, `*.pem`, `*.key`, `*.p12`, `*.pfx`, `*credentials*`, `*secret*`, `id_rsa*`, `id_ed25519*`, `.npmrc`, `.pypirc`, `.netrc`, `kubeconfig`, `.aws/credentials`) + max file size (`512 KiB`) + generated headers (`DO NOT EDIT`, `@generated`, binary NUL, >2000 char minified lines, lockfiles). Excluded from **context, BM25 index, plans, and trace log**. | P1 |
| **Secret Scanner & Redactor** | `RegexSet` + regexes for PEM headers, AWS/OpenAI/Anthropic/GitHub/GitLab/Slack/Google keys, JWTs, credentialed DB URIs, and secret key-value literals. `scan_outgoing()` blocks prompt transmission before any `BackendAdapter::stream_complete` / `warm_cache` call (never logging matched secret text). `redact_for_trace()` scrubs matches to `<REDACTED:RULE>` prior to trace disk write. | P1 |
| **Prompt Data Framing & Output Bounds** | Retrieved chunks wrapped in `<context_data path="..." trust="untrusted">` with explicit instruction boundary. `OutputValidator` checks every emitted edit strictly targets an `OfferedSpan` byte range, never creates paths/commands, contains no control/NUL bytes (except `\n`, `\r`, `\t`), and passes strict marker-span validation. | P1 |
| **URL / Shell / Dep Flagging** | `SafetyFlagger` scans added lines for `https?://`, shell execution/pipe patterns (`curl\|sh`, `bash -c`, `Command::new`, `subprocess`, `rm -rf`, `eval`), and manifest dependency additions (`Cargo.toml`, `package.json`, `pyproject.toml`, `go.mod`, `requirements*.txt`). Attaches `SafetyFlag`s rendered in editor UI; bulk plan accept requires previewing every diff + flags. | P1 / P3 |
| **Hosted Egress Consent & Local-Only** | `local_only = true` rejects non-loopback backend URLs at startup. First request to a hosted backend in a workspace checks `ConsentStore`; if unapproved, emits `tabd/consentRequired` with exact endpoint & egress summary and blocks until confirmed. | P1 |
| **Quota & Runaway Cost Caps** | `QuotaTracker` enforces per-backend `requests_per_hour` and `tokens_per_day` (plus Copilot billing multiplier units). On cap hit, transitions backend to `CacheOnly` and emits status update. SDK adapters default to `Frugal` preset. | P1–P2 |
| **Trace Privacy** | Local-only JSONL (`0600` perms), never uploaded, ignored/secret-redacted on write, 30-day auto-purge + `tabd trace purge`, toggleable off (`trace.enabled = false`). | P1 |
| **HTTP Proxy Hardening** | Disabled by default. Binds strictly `127.0.0.1`, requires constant-time check of generated 32-byte random bearer token, rejects any request with a `Origin` header (`403`), rate-limited, passes `SecretScanner` + `QuotaTracker`. | P2 |

---

## 4. Backends & Protocol Contracts

### 4.1 The 5 Backend Adapter Classes + `MockBackend`

| Adapter Class | Providers | Format & Capabilities | Key Implementation Details |
| --- | --- | --- | --- |
| `native_next_edit` | llama.cpp, Ollama, vLLM, Inception | `zeta2_1`, `sweep`, `instinct`; `prompt_cache = Implicit`, `warm = true` | Uses `/completion` (llama.cpp w/ `cache_prompt: true`, `t_max_predict_ms`, lookup ngram), `/api/generate` (Ollama w/ `keep_alive`), or Inception Mercury `/v1/edit/completions`. |
| `native_fim` | llama.cpp `/infill`, Ollama suffix, Mistral Codestral, DeepSeek | `fim`; `fim = true`, `prompt_cache = Implicit` | Sends `input_prefix`, `input_suffix`, and stable `input_extra` chunks (llama.cpp); `fim_template = "auto"` resolves model prefix/middle/suffix tokens; GhostText-only. |
| `chat_predicted` | OpenAI `gpt-4.1`/`4o`, Fireworks, Cerebras | `window-rewrite`; `predicted_output = true` | Sets Chat Completions `prediction: { type: "content", content: original_window }` to accelerate decode. |
| `chat_cached` | Anthropic Claude, OpenAI, OpenRouter | `marker-chat`; `prompt_cache = ExplicitBreakpoints` (Claude) / `Implicit`, `warm = true` | Claude `/v1/messages` with `cache_control: ephemeral` breakpoints, **no assistant prefill** (instructions + stop sequences), zero-output warming; OpenRouter sends `provider.sort = "latency"` + stable workspace session ID. |
| `agent_sdk` | GitHub Copilot SDK, Claude Agent SDK | `marker-chat`; `billing_tracked = true`, `Frugal` default | Kept-alive JSON-RPC / CLI stdio child subprocess per workspace (`max_turns = 1`, `tools = "none"`, Tabd system prompt). Parses token usage + Copilot billing multiplier into `QuotaTracker`. |
| `mock` | Local / Eval / Replay | Any configurable capabilities | Deterministic scripted responses (by prompt hash/step), configurable `ttft_ms`, `tok_per_sec`, `error_rate` (seeded PRNG), integrated with `VirtualClock`. |

### 4.2 LSP & Optional HTTP Proxy Protocol (`tabd-protocol`)

- **LSP over stdio:** Content-Length JSON-RPC 2.0, serialized single-writer stdout loop, `tracing` routed strictly to stderr / log file.
- **Standard LSP 3.18:** `initialize` (negotiates `positionEncoding`, default `utf-16`), `textDocument/didOpen|didChange|didClose|didSave`, `textDocument/publishDiagnostics`, `textDocument/inlineCompletion` (fallback ghost text for clients with no custom extension).
- **Custom & Copilot-compatible methods** (every method string configurable in `[protocol.methods]`):
  - `tabd/suggest` (and Copilot-compatible alias `textDocument/inlineEdit` / `copilot/nes`; supports `reason`: `typing`, `manual`, `cycling`, `cursorMove`, `postAccept`, `demandWiden`)
  - `tabd/context` (`LspClientSignal`: cursor, selection, visible range, multi-cursor count, completion menu open, editor auto-inserted text, undo/redo/external edit flags, diagnostics)
  - `tabd/plan` (request/inspect/control active propagation plans; server also pushes `LspNotification::Plan` on `tabd/plan`)
  - `tabd/outcome` (`Shown`, `Accepted`, `PartiallyAccepted`, `Rejected`, `Ignored`, `UndoneAfterAccept`)
  - `tabd/status` (query active tier status, latency p50/p90, cache hit rate, quota usage, consent state) & `tabd/consent`
  - Server push notifications (`LspNotification`): `tabd/suggestion`, `tabd/clearSuggestion`, `tabd/plan`, `tabd/consentRequired`, `tabd/statusUpdate`.
- **CLI status IPC:** Daemon optionally opens user-only (`0600`) Unix socket `$XDG_RUNTIME_DIR/tabd/<workspace-hash>.sock` for `tabd status` queries.
- **Optional OpenAI HTTP proxy:** Off by default; loopback `127.0.0.1` + random bearer token + rejects `Origin` header + rate limiter; plain proxy to configured backend with zero Tabd state/caching/plan injection (for Zed etc.).

---

## 5. `tabd-eval` & `tabd-cli` Specification

- **Trace Log (`trace_log.rs`):** Writes `TraceRecord` JSONL daily files under `$XDG_DATA_HOME/tabd/traces/<workspace-hash>/YYYY-MM-DD.jsonl` (`0600`), filtering ignored files, redacting secrets before disk write, and deleting logs older than 30 days on daemon start. Tracks a delayed 5-minute check timer (`RetainedCheck`) verifying how many accepted characters remain in the buffer.
- **Replay Harness (`replay.rs`):** Feeds recorded `TraceRecord` streams into `tabd-engine` under `VirtualClock` + `MockBackend` (or live adapter) and outputs all 8 spec metrics:
  1. `retained_chars_per_hour`
  2. `accept_rate` & `explicit_reject_rate`
  3. `suggestions_shown_per_minute`
  4. `perceived_latency_p50_ms` / `p90_ms` (split `cache_hit` vs `fresh`, trigger wait reported separately)
  5. `no_model_share` (`type_through + speculative + plan_step` / total shown)
  6. `plan_completion_rate`
  7. `next_location_hit_at_1` & `hit_at_3`
  8. `input_tokens_per_retained_char` & `output_tokens_per_retained_char`
- **Benchmark Harness (`bench.rs`):** Evaluates raw API latency, precision/recall, and format adherence, including the **200-case span-output suite** with randomized target offsets inside the window and identifier-sharing **lookalike negative cases**.
- **Exporter & Local Trainer (`export.rs`, `trainer.rs`):**
  - `tabd trace export` outputs `zeta` (prompt + marker-span completion + `NO_EDIT` negatives) or `sweep` (`original`, `current`, `updated` triples) JSONL.
  - `tabd filter train` extracts `(FilterFeatures, outcome, retained_weight)` from traces and fits a compact pure-Rust GBDT / depth-2 stump ensemble (`FilterModel`) serialized to JSON, accepting the new model only if cross-validated retained-characters-per-shown improves at `cost_ratio = 0.25`.

**CLI Subcommands (`crates/tabd-cli`):**
```text
tabd lsp [--config <path>] [--http-proxy]
tabd status [--workspace <dir>] [--json]
tabd config init [--preset local-small|hosted-fast|quality] [--trigger eager|balanced|frugal]
tabd trace purge [--older-than <days> | --all] [--yes]
tabd trace export --format <zeta|sweep> --out <path> [--workspace <dir>]
tabd replay --trace <path> [--config <path>] [--mock-profile fast|slow] [--out <path>]
tabd bench --suite <span-200|custom> --dataset <path> --backend <fast|deep> [--out <path>]
tabd filter train --traces <dir> --out <path> [--cost-ratio 0.25]
```

---

## 6. Editor Clients Layout

Both clients remain strictly thin UI/event bridges: no prompt construction, no caching, no filtering. All rendering is asynchronous so typing never blocks.

### 6.1 Neovim 0.12+ Plugin (`editors/nvim/`)

```text
editors/nvim/
├── plugin/
│   └── tabd.lua                # User commands (:TabdStatus, :TabdPlan, :TabdConsent) & default maps
└── lua/tabd/
    ├── init.lua                # setup(opts), vim.lsp.start({ cmd = { "tabd", "lsp" } }), augroups
    ├── protocol.lua            # Configurable method dispatchers & UTF-16 offset helpers
    ├── sync.lua                # nvim_buf_attach, CursorMovedI, CompleteChanged/Done, undo/auto-pair hooks, diagnostics
    ├── render.lua              # Extmark GhostText / InlineDiff (virt_text + virt_lines), Jump signs, SafetyFlag badges, preview float
    ├── plan.lua                # Quickfix list sync for multi-file plan steps + cross-file floating diff preview
    ├── actions.lua             # Tab (accept / 2-step jump; yields if pumvisible()==1), word-accept, Esc reject, demand key (1x func, 2x file), plan bulk accept
    └── status.lua              # Statusline widget helper (tier, latency, quota, plan progress)
```

**Neovim Behavioral Guarantees:**
- Falls back cleanly to Neovim 0.12 built-in `vim.lsp.inline_completion` if `render.lua` custom extmarks are disabled.
- `Tab` checks `vim.fn.pumvisible() == 1` (and `cmp`/`blink` menu state reported via `completion_menu_open`) so the completion menu keeps `Tab`.
- `nvim_buf_attach` + `InsertCharPre` / autopair hook distinguishes user typing vs undo (`undotree().seq_cur` regression) vs external edits (`BufWritePost` formatters) vs auto-inserted closing delimiters (`EditorInsertedText`).

### 6.2 VS Code Extension (`editors/vscode/`)

```text
editors/vscode/
├── package.json                # Extension manifest, configuration schema, keybindings & `when` contexts
├── tsconfig.json
└── src/
    ├── extension.ts            # Lifecycle, LanguageClient over stdio (`tabd lsp`), consent prompt modal, status bar
    ├── sync.ts                 # Selection/multi-cursor count, visibleRanges, TextDocumentChangeReason.Undo/Redo, diagnostics, auto-close heuristic
    ├── inlineProvider.ts       # vscode.InlineCompletionItemProvider for GhostText + word-accept outcome hooks
    ├── diffRenderer.ts         # TextEditorDecorationType for InlineDiff (inline strikethrough/additions), Jump gutter/after-line hints, SafetyFlag warnings
    ├── planView.ts             # Plan step navigation, vscode.diff peek preview for cross-file steps, bulk accept guard
    └── commands.ts             # accept, acceptWord, reject, triggerManual (double-tap -> DemandWiden), acceptPlan, showStatus
```

**VS Code Keybinding Contexts (`package.json`):**
- `Tab` (`tabd.accept`): `editorTextFocus && tabd.suggestionVisible && !suggestWidgetVisible && !editorHasMultipleSelections`
- Word-accept (`tabd.acceptWord`): `Ctrl+Right` / `Cmd+Right` (`tabd.suggestionVisible`)
- Reject (`tabd.reject`): `Escape` (`tabd.suggestionVisible && !suggestWidgetVisible`)
- Demand (`tabd.triggerManual`): `Alt+\` (2nd press within 600 ms triggers `DemandWiden`)
- Plan bulk accept (`tabd.acceptPlan`): `Alt+A` (opens diff review across remaining steps before applying)

---

## 7. Phased Delivery Map

| Phase | Deliverables Across Workspace | Exit Verification |
| --- | --- | --- |
| **Phase 1: Core & Measurement** | `tabd-core` (all security rules included), `tabd-backends` (`native_next_edit`, `native_fim`, `MockBackend`, 1 hosted adapter), `tabd-engine` (sync, coalescer, history-first context, zeta/sweep/fim, stream diff, type-through, trigger, Stage 1+2 filter), `tabd-protocol` (LSP), `tabd-eval` (trace log, replay, 200-case span bench), `tabd-cli`, `editors/nvim` | Per-backend latency measured; 200-case span bench w/ lookalike negatives complete; baseline run vs Cursor |
| **Phase 2: Reach** | `tabd-backends` (`chat_predicted`, `chat_cached`, `agent_sdk` + quota), `tabd-engine` (on-demand manual scope & deep tier routing), `tabd-protocol` (optional HTTP proxy), `editors/vscode` | Identical behavior across Neovim & VS Code on 4+ backends; SDK latency & quota verified |
| **Phase 3: Plans** | `tabd-engine` (`PropagationPlanner`, batched multi-site prompt, `PlanQueue`, content re-anchoring, unopened cross-file SHA-256), `editors/nvim` & `editors/vscode` plan UI | Rename at definition completes across files by `Tab` alone; plan precision & recall measured |
| **Phase 4: Learning** | `tabd-eval` (`Export` zeta/sweep, `FilterTrainer` local GBDT), `tabd-engine` Stage 3 inference | Local filter raises retained characters per shown suggestion on user's own traces |

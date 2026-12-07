//! Core `BackendAdapter` trait, request/response payload contracts, error types, and factory.

use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use futures_core::Stream;
use serde::{Deserialize, Serialize};
use tabd_core::{
    BackendCapabilities, BackendConfig, Clock, FinishReason, ModelTier, PromptFormat,
    ReasoningEffort, RequestId, TokenUsage,
};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

use crate::agent_sdk::{AgentSdkAdapter, AgentSdkKind};
use crate::chat_cached::{ChatCachedAdapter, ChatCachedProvider};
use crate::chat_predicted::{ChatPredictedAdapter, ChatPredictedProvider};
use crate::mock::{MockBackend, MockProfile};
use crate::native_fim::{NativeFimAdapter, NativeFimProvider};
use crate::native_next_edit::{NativeNextEditAdapter, NativeNextEditProvider};

/// Additional file context chunk supplied to structured Fill-in-the-Middle endpoints
/// (e.g. llama.cpp `/infill` `input_extra`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FimExtraChunk {
    pub filename: String,
    pub text: String,
}

/// Role of a message in a chat-formatted prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChatRole {
    System,
    User,
    Assistant,
}

impl ChatRole {
    /// Returns the lowercase protocol string for this role.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
            Self::Assistant => "assistant",
        }
    }
}

/// Prompt-cache breakpoint directive attached to a chat message block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum CacheControl {
    Ephemeral,
}

/// Single chat message with optional prompt-cache breakpoint metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: ChatRole,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControl>,
}

impl ChatMessage {
    /// Constructs a `system` message with no cache breakpoint.
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::System,
            content: content.into(),
            cache_control: None,
        }
    }

    /// Constructs a `user` message with no cache breakpoint.
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::User,
            content: content.into(),
            cache_control: None,
        }
    }

    /// Constructs an `assistant` message with no cache breakpoint.
    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::Assistant,
            content: content.into(),
            cache_control: None,
        }
    }

    /// Attaches a [`CacheControl`] breakpoint to this message.
    pub fn with_cache_control(mut self, cc: CacheControl) -> Self {
        self.cache_control = Some(cc);
        self
    }
}

/// Formatted prompt payload dispatched to a [`BackendAdapter`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PromptPayload {
    RawText {
        prompt: String,
        stop: Vec<String>,
    },
    Fim {
        prefix: String,
        suffix: String,
        extra_chunks: Vec<FimExtraChunk>,
        stop: Vec<String>,
    },
    Chat {
        messages: Vec<ChatMessage>,
        predicted_output: Option<String>,
        stop: Vec<String>,
        session_id: String,
    },
}

/// Full completion request sent to [`BackendAdapter::stream_complete`].
#[derive(Debug, Clone)]
pub struct BackendRequest {
    pub request_id: RequestId,
    pub tier: ModelTier,
    pub format: PromptFormat,
    pub payload: PromptPayload,
    pub max_tokens: usize,
    pub temperature: f32,
    /// Optional identifier prefix that must begin the generated replacement when
    /// `!capabilities.grammar_prefix`.
    pub required_prefix: Option<String>,
    pub workspace_session_id: String,
    pub reasoning_effort: Option<ReasoningEffort>,
}

/// Prefix-warming request sent to [`BackendAdapter::warm_cache`].
#[derive(Debug, Clone)]
pub struct WarmRequest {
    pub payload: PromptPayload,
    pub workspace_session_id: String,
}

/// Errors produced while configuring, invoking, or streaming from a backend adapter.
#[derive(Debug, Error)]
pub enum BackendError {
    #[error("unsupported backend adapter '{0}'")]
    UnsupportedAdapter(String),

    #[error("invalid backend configuration: {0}")]
    Config(String),

    #[error("invalid prompt payload for adapter: {0}")]
    InvalidPayload(String),

    #[error("missing API key in environment variable '{env}'")]
    MissingApiKey { env: String },

    #[error("HTTP transport error: {0}")]
    Http(#[from] reqwest::Error),

    #[error("backend returned HTTP status {status}: {body}")]
    HttpStatus { status: u16, body: String },

    #[error("JSON serialization/deserialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("stream parse error: {0}")]
    Stream(String),

    #[error("request cancelled")]
    Cancelled,

    #[error("subprocess error: {0}")]
    Subprocess(String),

    #[error("health check failed: {0}")]
    HealthCheckFailed(String),

    #[error("injected mock error: {0}")]
    Injected(String),
}

/// Incremental event emitted by [`BackendAdapter::stream_complete`].
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    TextDelta(String),
    Completed {
        finish_reason: FinishReason,
        usage: TokenUsage,
    },
}

/// Boxed, `Send` stream of [`StreamEvent`] items.
pub type StreamBox = Pin<Box<dyn Stream<Item = Result<StreamEvent, BackendError>> + Send>>;

/// Canonical interface implemented by all local, hosted, SDK, and mock model backends.
#[async_trait]
pub trait BackendAdapter: Send + Sync {
    /// Stable adapter identifier (e.g. `"ollama"`, `"anthropic"`, `"mock"`).
    fn id(&self) -> &str;

    /// Returns `true` when this backend runs locally without external network egress.
    fn is_local(&self) -> bool;

    /// Human-readable summary of the target endpoint or command for status/consent UI.
    fn endpoint_summary(&self) -> &str;

    /// Runtime capabilities advertised by this adapter.
    fn capabilities(&self) -> &BackendCapabilities;

    /// Executes a streaming completion request, honouring `cancel` at every chunk.
    async fn stream_complete(
        &self,
        req: BackendRequest,
        cancel: CancellationToken,
    ) -> Result<StreamBox, BackendError>;

    /// Pre-warms KV/prefix caches when supported (`capabilities().warm == true`).
    async fn warm_cache(
        &self,
        req: WarmRequest,
        cancel: CancellationToken,
    ) -> Result<Option<TokenUsage>, BackendError>;

    /// Verifies that the backend endpoint or local runtime is reachable and ready.
    async fn health_check(&self) -> Result<(), BackendError>;
}

/// Applies optional capability and token-limit overrides from [`BackendConfig`].
pub(crate) fn apply_capability_overrides(
    default_caps: BackendCapabilities,
    cfg: &BackendConfig,
) -> BackendCapabilities {
    let mut caps = cfg.capabilities.clone().unwrap_or(default_caps);
    if let Some(ctx) = cfg.context_tokens {
        caps.context_tokens = ctx;
    }
    if let Some(max_out) = cfg.max_output_tokens {
        caps.max_output_tokens = max_out;
    }
    caps
}

/// Constructs a concrete [`BackendAdapter`] from a [`BackendConfig`] and [`Clock`].
///
/// Supported adapter names:
/// `openai-compatible`, `llamacpp`, `ollama`, `vllm`, `inception`, `llamacpp-infill`,
/// `ollama-fim`, `mistral-fim`, `deepseek-fim`, `openai`, `fireworks`, `cerebras`,
/// `anthropic`, `openrouter`, `copilot-sdk`, `claude-agent-sdk`, `mock`.
pub fn build_adapter(
    cfg: &BackendConfig,
    clock: Arc<dyn Clock>,
) -> Result<Arc<dyn BackendAdapter>, BackendError> {
    let name = cfg.adapter.trim().to_ascii_lowercase();
    match name.as_str() {
        "llamacpp" => Ok(Arc::new(NativeNextEditAdapter::from_config(
            NativeNextEditProvider::LlamaCpp,
            cfg,
        )?)),
        "ollama" => Ok(Arc::new(NativeNextEditAdapter::from_config(
            NativeNextEditProvider::Ollama,
            cfg,
        )?)),
        "vllm" => Ok(Arc::new(NativeNextEditAdapter::from_config(
            NativeNextEditProvider::Vllm,
            cfg,
        )?)),
        "inception" => Ok(Arc::new(NativeNextEditAdapter::from_config(
            NativeNextEditProvider::Inception,
            cfg,
        )?)),
        "llamacpp-infill" => Ok(Arc::new(NativeFimAdapter::from_config(
            NativeFimProvider::LlamaCppInfill,
            cfg,
        )?)),
        "ollama-fim" => Ok(Arc::new(NativeFimAdapter::from_config(
            NativeFimProvider::OllamaFim,
            cfg,
        )?)),
        "mistral-fim" => Ok(Arc::new(NativeFimAdapter::from_config(
            NativeFimProvider::MistralFim,
            cfg,
        )?)),
        "deepseek-fim" => Ok(Arc::new(NativeFimAdapter::from_config(
            NativeFimProvider::DeepSeekFim,
            cfg,
        )?)),
        "fireworks" => Ok(Arc::new(ChatPredictedAdapter::from_config(
            ChatPredictedProvider::Fireworks,
            cfg,
        )?)),
        "cerebras" => Ok(Arc::new(ChatPredictedAdapter::from_config(
            ChatPredictedProvider::Cerebras,
            cfg,
        )?)),
        "anthropic" => Ok(Arc::new(ChatCachedAdapter::from_config(
            ChatCachedProvider::Anthropic,
            cfg,
        )?)),
        "openrouter" => Ok(Arc::new(ChatCachedAdapter::from_config(
            ChatCachedProvider::OpenRouter,
            cfg,
        )?)),
        "openai" | "openai-compatible" => {
            let prefer_cached = cfg.format == PromptFormat::MarkerChat
                || cfg
                    .capabilities
                    .as_ref()
                    .is_some_and(|c| !c.predicted_output && c.warm);
            if prefer_cached {
                Ok(Arc::new(ChatCachedAdapter::from_config(
                    ChatCachedProvider::OpenAi,
                    cfg,
                )?))
            } else {
                Ok(Arc::new(ChatPredictedAdapter::from_config(
                    ChatPredictedProvider::OpenAi,
                    cfg,
                )?))
            }
        }
        "copilot-sdk" => Ok(Arc::new(AgentSdkAdapter::from_config(
            AgentSdkKind::Copilot,
            cfg,
        )?)),
        "claude-agent-sdk" => Ok(Arc::new(AgentSdkAdapter::from_config(
            AgentSdkKind::ClaudeAgent,
            cfg,
        )?)),
        "mock" => {
            let profile = if cfg.model.eq_ignore_ascii_case("slow")
                || cfg.base_url.as_deref() == Some("mock://slow")
            {
                MockProfile::Slow
            } else {
                MockProfile::Fast
            };
            let caps = apply_capability_overrides(BackendCapabilities::mock(), cfg);
            Ok(Arc::new(
                MockBackend::new(profile, 0, clock).with_capabilities(caps),
            ))
        }
        other => Err(BackendError::UnsupportedAdapter(other.to_owned())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tabd_core::SystemClock;

    fn cfg(adapter: &str, format: PromptFormat) -> BackendConfig {
        BackendConfig {
            adapter: adapter.to_owned(),
            base_url: None,
            api_key_env: None,
            api_key_keychain: None,
            api_key_command: None,
            auth_scheme: None,
            model: "test-model".to_owned(),
            format,
            fim_template: None,
            capabilities: None,
            context_tokens: None,
            max_output_tokens: None,
            requests_per_hour: None,
            tokens_per_day: None,
            tools: None,
            max_turns: None,
            reasoning_effort: None,
            pricing: None,
        }
    }

    #[test]
    fn build_adapter_supports_all_17_adapters_and_rejects_unknown() {
        let clock: Arc<dyn Clock> = Arc::new(SystemClock::new());
        let cases = [
            ("openai-compatible", PromptFormat::WindowRewrite, "openai-compatible", false),
            ("llamacpp", PromptFormat::Zeta2_1, "llamacpp", true),
            ("ollama", PromptFormat::Zeta2_1, "ollama", true),
            ("vllm", PromptFormat::Sweep, "vllm", true),
            ("inception", PromptFormat::Instinct, "inception", false),
            ("llamacpp-infill", PromptFormat::Fim, "llamacpp-infill", true),
            ("ollama-fim", PromptFormat::Fim, "ollama-fim", true),
            ("mistral-fim", PromptFormat::Fim, "mistral-fim", false),
            ("deepseek-fim", PromptFormat::Fim, "deepseek-fim", false),
            ("openai", PromptFormat::WindowRewrite, "openai", false),
            ("fireworks", PromptFormat::WindowRewrite, "fireworks", false),
            ("cerebras", PromptFormat::WindowRewrite, "cerebras", false),
            ("anthropic", PromptFormat::MarkerChat, "anthropic", false),
            ("openrouter", PromptFormat::MarkerChat, "openrouter", false),
            ("copilot-sdk", PromptFormat::MarkerChat, "copilot-sdk", false),
            ("claude-agent-sdk", PromptFormat::MarkerChat, "claude-agent-sdk", false),
            ("mock", PromptFormat::MarkerChat, "mock", true),
        ];

        for (adapter_name, fmt, expected_id, expected_local) in cases {
            let built = build_adapter(&cfg(adapter_name, fmt), clock.clone())
                .unwrap_or_else(|e| panic!("failed to build {adapter_name}: {e}"));
            assert_eq!(built.id(), expected_id);
            assert_eq!(built.is_local(), expected_local, "is_local mismatch for {adapter_name}");
        }

        let openai_cached = build_adapter(&cfg("openai", PromptFormat::MarkerChat), clock.clone())
            .expect("openai marker-chat should build");
        assert!(openai_cached.capabilities().warm);
        assert!(!openai_cached.capabilities().predicted_output);

        let err = build_adapter(&cfg("nonexistent-backend", PromptFormat::Zeta2_1), clock);
        assert!(matches!(err, Err(BackendError::UnsupportedAdapter(_))));
    }

    #[test]
    fn cache_control_serializes_to_ephemeral_object() {
        let msg = ChatMessage::system("instructions").with_cache_control(CacheControl::Ephemeral);
        let val = serde_json::to_value(&msg).unwrap();
        assert_eq!(val["cache_control"]["type"], "ephemeral");
    }
}

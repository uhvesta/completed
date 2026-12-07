//! Prompt-cached chat adapters (`anthropic`, `openai` implicit cache, `openrouter`).

use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};
use tabd_core::{
    is_loopback_url, AuthScheme, BackendCapabilities, BackendConfig, FinishReason,
    ReasoningEffort, TokenUsage,
};
use tokio_util::sync::CancellationToken;

use crate::adapter::{
    apply_capability_overrides, BackendAdapter, BackendError, BackendRequest, CacheControl,
    ChatRole, PromptPayload, StreamBox, StreamEvent, WarmRequest,
};
use crate::http::{
    build_http_client, ensure_success, join_v1_endpoint, parse_openai_usage, payload_to_chat,
    CredentialResolver, OpenAiSseMapper,
};
use crate::sse::{sse_stream_from_response, SseFrame, SseMapper};

const DEFAULT_ANTHROPIC_URL: &str = "https://api.anthropic.com";
const DEFAULT_OPENAI_URL: &str = "https://api.openai.com/v1";
const DEFAULT_OPENROUTER_URL: &str = "https://openrouter.ai/api/v1";
const ANTHROPIC_API_VERSION: &str = "2023-06-01";

/// Concrete provider served by [`ChatCachedAdapter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatCachedProvider {
    Anthropic,
    OpenAi,
    OpenRouter,
}

impl ChatCachedProvider {
    pub const fn id(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAi => "openai",
            Self::OpenRouter => "openrouter",
        }
    }

    pub const fn default_base_url(self) -> &'static str {
        match self {
            Self::Anthropic => DEFAULT_ANTHROPIC_URL,
            Self::OpenAi => DEFAULT_OPENAI_URL,
            Self::OpenRouter => DEFAULT_OPENROUTER_URL,
        }
    }
}

fn content_block_with_cache(text: &str, cache_control: Option<CacheControl>) -> Value {
    let mut block = json!({
        "type": "text",
        "text": text,
    });
    if let Some(cc) = cache_control {
        block["cache_control"] = serde_json::to_value(cc).unwrap_or_else(|_| json!({ "type": "ephemeral" }));
    }
    block
}

/// Builds the Anthropic `/v1/messages` JSON payload with `cache_control: { type: "ephemeral" }`
/// breakpoints, `stop_sequences`, and strict NO-assistant-prefill enforcement.
pub fn build_anthropic_payload(
    model: &str,
    payload: &PromptPayload,
    max_tokens: usize,
    temperature: f32,
    stream: bool,
) -> Result<Value, BackendError> {
    build_anthropic_payload_with_effort(model, payload, max_tokens, temperature, stream, None)
}

/// Builds the Anthropic `/v1/messages` JSON payload with optional `output_config.effort`.
pub fn build_anthropic_payload_with_effort(
    model: &str,
    payload: &PromptPayload,
    max_tokens: usize,
    temperature: f32,
    stream: bool,
    reasoning_effort: Option<ReasoningEffort>,
) -> Result<Value, BackendError> {
    let chat = payload_to_chat(payload, "")?;

    if chat
        .messages
        .last()
        .is_some_and(|m| m.role == ChatRole::Assistant)
    {
        return Err(BackendError::InvalidPayload(
            "anthropic adapter forbids assistant prefill; trailing assistant messages are not allowed"
                .to_owned(),
        ));
    }

    let mut system_blocks = Vec::new();
    let mut wire_messages = Vec::new();

    for msg in chat.messages {
        match msg.role {
            ChatRole::System => {
                system_blocks.push(content_block_with_cache(&msg.content, msg.cache_control));
            }
            ChatRole::User | ChatRole::Assistant => {
                wire_messages.push(json!({
                    "role": msg.role.as_str(),
                    "content": [content_block_with_cache(&msg.content, msg.cache_control)],
                }));
            }
        }
    }

    if wire_messages.is_empty() {
        return Err(BackendError::InvalidPayload(
            "anthropic /v1/messages requires at least one user message".to_owned(),
        ));
    }

    let mut body = json!({
        "model": model,
        "max_tokens": max_tokens.max(1),
        "stream": stream,
        "messages": wire_messages,
    });
    // Claude 5.x (and effort-configured requests) reject `temperature` with 400 invalid_request_error.
    let omit_temperature = reasoning_effort.is_some()
        || model.contains("-5")
        || model.contains("-4-7")
        || model.contains("-4-8");
    if !omit_temperature {
        body["temperature"] = json!(temperature);
    }
    if !system_blocks.is_empty() {
        body["system"] = Value::Array(system_blocks);
    }
    if !chat.stop.is_empty() {
        body["stop_sequences"] = json!(chat.stop);
    }
    if let Some(effort) = reasoning_effort {
        body["output_config"] = json!({ "effort": effort.as_str() });
    }
    Ok(body)
}

/// Builds an OpenAI `/v1/chat/completions` payload for implicit prompt caching.
pub fn build_openai_cached_payload(
    model: &str,
    payload: &PromptPayload,
    max_tokens: usize,
    temperature: f32,
    stream: bool,
) -> Result<Value, BackendError> {
    build_openai_cached_payload_with_effort(model, payload, max_tokens, temperature, stream, None)
}

/// Builds an OpenAI `/v1/chat/completions` payload with optional `reasoning_effort`.
pub fn build_openai_cached_payload_with_effort(
    model: &str,
    payload: &PromptPayload,
    max_tokens: usize,
    temperature: f32,
    stream: bool,
    reasoning_effort: Option<ReasoningEffort>,
) -> Result<Value, BackendError> {
    let chat = payload_to_chat(payload, "")?;
    let wire_messages: Vec<Value> = chat
        .messages
        .into_iter()
        .map(|m| json!({ "role": m.role.as_str(), "content": m.content }))
        .collect();

    let mut body = json!({
        "model": model,
        "messages": wire_messages,
        "stream": stream,
        "max_tokens": max_tokens.max(1),
        "temperature": temperature,
    });
    if stream {
        body["stream_options"] = json!({ "include_usage": true });
    }
    if !chat.stop.is_empty() {
        body["stop"] = json!(chat.stop);
    }
    if let Some(effort) = reasoning_effort {
        body["reasoning_effort"] = json!(effort.as_str());
    }
    Ok(body)
}

/// Builds an OpenRouter `/v1/chat/completions` payload with `provider: { sort: "latency" }`
/// and sticky workspace `session_id` / `user`.
pub fn build_openrouter_payload(
    model: &str,
    payload: &PromptPayload,
    max_tokens: usize,
    temperature: f32,
    fallback_session_id: &str,
    stream: bool,
) -> Result<Value, BackendError> {
    build_openrouter_payload_with_effort(
        model,
        payload,
        max_tokens,
        temperature,
        fallback_session_id,
        stream,
        None,
    )
}

/// Builds an OpenRouter `/v1/chat/completions` payload with optional `reasoning_effort`.
pub fn build_openrouter_payload_with_effort(
    model: &str,
    payload: &PromptPayload,
    max_tokens: usize,
    temperature: f32,
    fallback_session_id: &str,
    stream: bool,
    reasoning_effort: Option<ReasoningEffort>,
) -> Result<Value, BackendError> {
    let chat = payload_to_chat(payload, fallback_session_id)?;
    let mut body = build_openai_cached_payload_with_effort(
        model,
        payload,
        max_tokens,
        temperature,
        stream,
        reasoning_effort,
    )?;
    body["provider"] = json!({ "sort": "latency" });
    if !chat.session_id.is_empty() {
        body["user"] = json!(chat.session_id);
        body["session_id"] = json!(chat.session_id);
    }
    Ok(body)
}

/// Parses Anthropic `/v1/messages` `usage` object (including `cache_read_input_tokens` and
/// `cache_creation_input_tokens`).
pub fn parse_anthropic_usage(u: &Value) -> TokenUsage {
    let uncached = u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
    let cache_read = u
        .get("cache_read_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_creation = u
        .get("cache_creation_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output = u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);

    TokenUsage {
        input_tokens: uncached
            .saturating_add(cache_read)
            .saturating_add(cache_creation),
        cached_input_tokens: cache_read,
        cache_write_tokens: cache_creation,
        output_tokens: output,
        billing_multiplier: None,
        provider_cost_units: None,
    }
}

/// SSE mapper for Anthropic `/v1/messages` (`message_start`, `content_block_delta`,
/// `message_delta`, `message_stop`).
#[derive(Debug, Default)]
pub struct AnthropicSseMapper {
    usage: TokenUsage,
    finish_reason: Option<FinishReason>,
    emitted_completed: bool,
}

impl AnthropicSseMapper {
    pub fn new() -> Self {
        Self::default()
    }

    fn merge_usage(&mut self, u: &Value) {
        let parsed = parse_anthropic_usage(u);
        if parsed.input_tokens > 0 {
            self.usage.input_tokens = parsed.input_tokens;
        }
        if parsed.cached_input_tokens > 0 {
            self.usage.cached_input_tokens = parsed.cached_input_tokens;
        }
        if parsed.cache_write_tokens > 0 {
            self.usage.cache_write_tokens = parsed.cache_write_tokens;
        }
        if parsed.output_tokens > 0 {
            self.usage.output_tokens = parsed.output_tokens;
        }
    }
}

impl SseMapper for AnthropicSseMapper {
    fn on_frame(&mut self, frame: SseFrame) -> Result<Vec<StreamEvent>, BackendError> {
        let data = frame.data.trim();
        if data.is_empty() {
            return Ok(Vec::new());
        }
        let val: Value = serde_json::from_str(data)?;
        let event_kind = frame
            .event
            .as_deref()
            .or_else(|| val.get("type").and_then(Value::as_str))
            .unwrap_or_default();

        match event_kind {
            "ping" | "content_block_start" | "content_block_stop" => Ok(Vec::new()),
            "message_start" => {
                if let Some(u) = val.get("message").and_then(|m| m.get("usage")) {
                    self.merge_usage(u);
                }
                Ok(Vec::new())
            }
            "content_block_delta" => {
                let delta = val.get("delta").unwrap_or(&Value::Null);
                if delta.get("type").and_then(Value::as_str) == Some("text_delta") {
                    if let Some(text) = delta.get("text").and_then(Value::as_str) {
                        if !text.is_empty() {
                            return Ok(vec![StreamEvent::TextDelta(text.to_owned())]);
                        }
                    }
                }
                Ok(Vec::new())
            }
            "message_delta" => {
                if let Some(u) = val.get("usage") {
                    self.merge_usage(u);
                }
                if let Some(stop_reason) = val
                    .get("delta")
                    .and_then(|d| d.get("stop_reason"))
                    .and_then(Value::as_str)
                {
                    self.finish_reason = Some(match stop_reason {
                        "max_tokens" => FinishReason::Length,
                        "end_turn" | "stop_sequence" => FinishReason::Stop,
                        _ => FinishReason::Stop,
                    });
                }
                Ok(Vec::new())
            }
            "message_stop" => {
                if !self.emitted_completed {
                    self.emitted_completed = true;
                    return Ok(vec![StreamEvent::Completed {
                        finish_reason: self.finish_reason.unwrap_or(FinishReason::Stop),
                        usage: std::mem::take(&mut self.usage),
                    }]);
                }
                Ok(Vec::new())
            }
            "error" => {
                let msg = val
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| val.to_string());
                Err(BackendError::Stream(format!("anthropic stream error: {msg}")))
            }
            _ => Ok(Vec::new()),
        }
    }

    fn on_eof(&mut self) -> Result<Vec<StreamEvent>, BackendError> {
        if !self.emitted_completed {
            self.emitted_completed = true;
            return Ok(vec![StreamEvent::Completed {
                finish_reason: self.finish_reason.unwrap_or(FinishReason::Stop),
                usage: std::mem::take(&mut self.usage),
            }]);
        }
        Ok(Vec::new())
    }
}

/// Adapter for prompt-cached chat providers (`anthropic`, `openai`, `openrouter`).
pub struct ChatCachedAdapter {
    provider: ChatCachedProvider,
    adapter_id: String,
    base_url: String,
    credentials: CredentialResolver,
    model: String,
    reasoning_effort: Option<ReasoningEffort>,
    capabilities: BackendCapabilities,
    client: reqwest::Client,
    endpoint_summary: String,
}

impl ChatCachedAdapter {
    /// Builds a [`ChatCachedAdapter`] from [`BackendConfig`].
    pub fn from_config(
        provider: ChatCachedProvider,
        cfg: &BackendConfig,
    ) -> Result<Self, BackendError> {
        let base_url = cfg
            .base_url
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| provider.default_base_url().to_owned());
        let explicit_breakpoints = provider == ChatCachedProvider::Anthropic;
        let caps = apply_capability_overrides(
            BackendCapabilities::chat_cached(explicit_breakpoints),
            cfg,
        );
        let endpoint_summary = match provider {
            ChatCachedProvider::Anthropic => join_v1_endpoint(&base_url, "/messages"),
            ChatCachedProvider::OpenAi | ChatCachedProvider::OpenRouter => {
                join_v1_endpoint(&base_url, "/chat/completions")
            }
        };
        let adapter_id = if cfg.adapter.trim().eq_ignore_ascii_case("openai-compatible") {
            "openai-compatible".to_owned()
        } else {
            provider.id().to_owned()
        };
        let default_env = match provider {
            ChatCachedProvider::Anthropic => Some("ANTHROPIC_API_KEY"),
            ChatCachedProvider::OpenAi => {
                if adapter_id == "openai-compatible" && is_loopback_url(&base_url) {
                    None
                } else {
                    Some("OPENAI_API_KEY")
                }
            }
            ChatCachedProvider::OpenRouter => Some("OPENROUTER_API_KEY"),
        };

        Ok(Self {
            provider,
            adapter_id,
            base_url,
            credentials: CredentialResolver::from_config(cfg, default_env),
            model: cfg.model.clone(),
            reasoning_effort: cfg.reasoning_effort,
            capabilities: caps,
            client: build_http_client()?,
            endpoint_summary,
        })
    }

    fn apply_auth(&self, mut req: reqwest::RequestBuilder) -> Result<reqwest::RequestBuilder, BackendError> {
        let default_scheme = match self.provider {
            ChatCachedProvider::Anthropic => {
                req = req.header("anthropic-version", ANTHROPIC_API_VERSION);
                AuthScheme::XApiKey
            }
            ChatCachedProvider::OpenAi | ChatCachedProvider::OpenRouter => AuthScheme::Bearer,
        };
        self.credentials.apply_auth(req, default_scheme)
    }

    fn build_payload(
        &self,
        payload: &PromptPayload,
        max_tokens: usize,
        temperature: f32,
        workspace_session_id: &str,
        stream: bool,
        reasoning_effort: Option<ReasoningEffort>,
    ) -> Result<Value, BackendError> {
        let effort = reasoning_effort.or(self.reasoning_effort);
        match self.provider {
            ChatCachedProvider::Anthropic => build_anthropic_payload_with_effort(
                &self.model,
                payload,
                max_tokens,
                temperature,
                stream,
                effort,
            ),
            ChatCachedProvider::OpenAi => build_openai_cached_payload_with_effort(
                &self.model,
                payload,
                max_tokens,
                temperature,
                stream,
                effort,
            ),
            ChatCachedProvider::OpenRouter => build_openrouter_payload_with_effort(
                &self.model,
                payload,
                max_tokens,
                temperature,
                workspace_session_id,
                stream,
                effort,
            ),
        }
    }
}

#[async_trait]
impl BackendAdapter for ChatCachedAdapter {
    fn id(&self) -> &str {
        &self.adapter_id
    }

    fn is_local(&self) -> bool {
        is_loopback_url(&self.base_url)
    }

    fn endpoint_summary(&self) -> &str {
        &self.endpoint_summary
    }

    fn capabilities(&self) -> &BackendCapabilities {
        &self.capabilities
    }

    async fn stream_complete(
        &self,
        req: BackendRequest,
        cancel: CancellationToken,
    ) -> Result<StreamBox, BackendError> {
        if cancel.is_cancelled() {
            return Err(BackendError::Cancelled);
        }
        let body = self.build_payload(
            &req.payload,
            req.max_tokens,
            req.temperature,
            &req.workspace_session_id,
            true,
            req.reasoning_effort,
        )?;
        let req_builder = self.apply_auth(self.client.post(&self.endpoint_summary).json(&body))?;

        let resp = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(BackendError::Cancelled),
            res = req_builder.send() => res?,
        };
        if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
            self.credentials.invalidate_cache();
        }
        let resp = ensure_success(resp).await?;

        match self.provider {
            ChatCachedProvider::Anthropic => Ok(sse_stream_from_response(
                resp,
                cancel,
                AnthropicSseMapper::new(),
            )),
            ChatCachedProvider::OpenAi | ChatCachedProvider::OpenRouter => Ok(
                sse_stream_from_response(resp, cancel, OpenAiSseMapper::new()),
            ),
        }
    }

    async fn warm_cache(
        &self,
        req: WarmRequest,
        cancel: CancellationToken,
    ) -> Result<Option<TokenUsage>, BackendError> {
        if !self.capabilities.warm {
            return Ok(None);
        }
        if cancel.is_cancelled() {
            return Err(BackendError::Cancelled);
        }

        let body = self.build_payload(
            &req.payload,
            1,
            0.0,
            &req.workspace_session_id,
            false,
            None,
        )?;
        let req_builder = self.apply_auth(self.client.post(&self.endpoint_summary).json(&body))?;

        let resp = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(BackendError::Cancelled),
            res = req_builder.send() => res?,
        };
        if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
            self.credentials.invalidate_cache();
        }
        let resp = ensure_success(resp).await?;
        let val: Value = resp.json().await?;

        let usage = match self.provider {
            ChatCachedProvider::Anthropic => val
                .get("usage")
                .map(parse_anthropic_usage)
                .unwrap_or_default(),
            ChatCachedProvider::OpenAi | ChatCachedProvider::OpenRouter => {
                val.get("usage").map(parse_openai_usage).unwrap_or_default()
            }
        };
        Ok(Some(usage))
    }

    async fn health_check(&self) -> Result<(), BackendError> {
        let health_url = join_v1_endpoint(&self.base_url, "/models");
        let req = self.apply_auth(self.client.get(&health_url).timeout(Duration::from_secs(5)))?;
        let resp = req.send().await?;
        if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
            self.credentials.invalidate_cache();
        }
        if resp.status().is_success() {
            Ok(())
        } else {
            Err(BackendError::HealthCheckFailed(format!(
                "{} returned HTTP {}",
                health_url,
                resp.status()
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::ChatMessage;

    #[test]
    fn anthropic_payload_has_cache_control_breakpoints_and_no_assistant_prefill() {
        let payload = PromptPayload::Chat {
            messages: vec![
                ChatMessage::system("System instructions").with_cache_control(CacheControl::Ephemeral),
                ChatMessage::user("Retrieved context").with_cache_control(CacheControl::Ephemeral),
                ChatMessage::user("<span id=\"1\">let x = 1;</span>"),
            ],
            predicted_output: None,
            stop: vec!["</span_end>".to_owned()],
            session_id: "ws-abc".to_owned(),
        };

        let body =
            build_anthropic_payload("claude-sonnet-4-5", &payload, 256, 0.0, true).unwrap();
        assert_eq!(body["system"][0]["type"], "text");
        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(body["messages"].as_array().unwrap().len(), 2);
        assert_eq!(body["messages"][0]["role"], "user");
        assert_eq!(
            body["messages"][0]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
        assert_eq!(body["messages"][1]["role"], "user");
        assert!(body["messages"][1]["content"][0]
            .get("cache_control")
            .is_none());
        assert_eq!(body["stop_sequences"], json!(["</span_end>"]));
        // Verify no assistant prefill message exists
        for m in body["messages"].as_array().unwrap() {
            assert_ne!(m["role"], "assistant");
        }

        // Warm request uses max_tokens: 1 and stream: false
        let warm_body =
            build_anthropic_payload("claude-sonnet-4-5", &payload, 1, 0.0, false).unwrap();
        assert_eq!(warm_body["max_tokens"], 1);
        assert_eq!(warm_body["stream"], false);

        // Trailing assistant prefill must be rejected fail-closed
        let prefill_payload = PromptPayload::Chat {
            messages: vec![
                ChatMessage::user("hi"),
                ChatMessage::assistant("<span id=\"1\">"),
            ],
            predicted_output: None,
            stop: Vec::new(),
            session_id: String::new(),
        };
        let err = build_anthropic_payload("claude-sonnet-4-5", &prefill_payload, 128, 0.0, true);
        assert!(matches!(err, Err(BackendError::InvalidPayload(_))));
    }

    #[test]
    fn anthropic_sse_mapper_parses_deltas_and_cache_read_input_tokens() {
        let mut mapper = AnthropicSseMapper::new();
        assert!(mapper
            .on_frame(SseFrame {
                event: Some("message_start".to_owned()),
                data: r#"{"type":"message_start","message":{"usage":{"input_tokens":50,"cache_creation_input_tokens":100,"cache_read_input_tokens":400,"output_tokens":0}}}"#.to_owned(),
            })
            .unwrap()
            .is_empty());

        let d1 = mapper
            .on_frame(SseFrame {
                event: Some("content_block_delta".to_owned()),
                data: r#"{"type":"content_block_delta","delta":{"type":"text_delta","text":"NO_EDIT"}}"#.to_owned(),
            })
            .unwrap();
        assert_eq!(d1, vec![StreamEvent::TextDelta("NO_EDIT".to_owned())]);

        assert!(mapper
            .on_frame(SseFrame {
                event: Some("message_delta".to_owned()),
                data: r#"{"type":"message_delta","delta":{"stop_reason":"stop_sequence"},"usage":{"output_tokens":7}}"#.to_owned(),
            })
            .unwrap()
            .is_empty());

        let done = mapper
            .on_frame(SseFrame {
                event: Some("message_stop".to_owned()),
                data: r#"{"type":"message_stop"}"#.to_owned(),
            })
            .unwrap();
        assert_eq!(
            done,
            vec![StreamEvent::Completed {
                finish_reason: FinishReason::Stop,
                usage: TokenUsage {
                    input_tokens: 550,
                    cached_input_tokens: 400,
                    cache_write_tokens: 100,
                    output_tokens: 7,
                    billing_multiplier: None,
                    provider_cost_units: None,
                },
            }]
        );
    }

    #[test]
    fn anthropic_usage_parses_cache_creation_input_tokens_into_cache_write_tokens() {
        let parsed = parse_anthropic_usage(&json!({
            "input_tokens": 120,
            "cache_creation_input_tokens": 2500,
            "cache_read_input_tokens": 8000,
            "output_tokens": 45
        }));
        assert_eq!(parsed.input_tokens, 10620);
        assert_eq!(parsed.cached_input_tokens, 8000);
        assert_eq!(parsed.cache_write_tokens, 2500);
        assert_eq!(parsed.output_tokens, 45);
    }

    #[test]
    fn openrouter_payload_sets_latency_sort_and_sticky_session_id() {
        let payload = PromptPayload::Chat {
            messages: vec![ChatMessage::user("edit span")],
            predicted_output: None,
            stop: Vec::new(),
            session_id: "workspace-hash-42".to_owned(),
        };
        let body = build_openrouter_payload(
            "anthropic/claude-sonnet-4.5",
            &payload,
            256,
            0.0,
            "fallback",
            true,
        )
        .unwrap();
        assert_eq!(body["provider"]["sort"], "latency");
        assert_eq!(body["user"], "workspace-hash-42");
        assert_eq!(body["session_id"], "workspace-hash-42");
    }

    #[test]
    fn reasoning_effort_serializes_for_anthropic_openai_and_openrouter() {
        let payload = PromptPayload::Chat {
            messages: vec![ChatMessage::user("edit span")],
            predicted_output: None,
            stop: Vec::new(),
            session_id: "ws-1".to_owned(),
        };

        let anthropic_low = build_anthropic_payload_with_effort(
            "claude-haiku-5-5",
            &payload,
            256,
            0.0,
            true,
            Some(ReasoningEffort::Low),
        )
        .unwrap();
        assert_eq!(anthropic_low["output_config"]["effort"], "low");
        assert!(anthropic_low.get("reasoning_effort").is_none());

        let anthropic_high = build_anthropic_payload_with_effort(
            "claude-haiku-5-5",
            &payload,
            256,
            0.0,
            true,
            Some(ReasoningEffort::High),
        )
        .unwrap();
        assert_eq!(anthropic_high["output_config"]["effort"], "high");

        let anthropic_none =
            build_anthropic_payload("claude-haiku-5-5", &payload, 256, 0.0, true).unwrap();
        assert!(anthropic_none.get("output_config").is_none());

        let openai_med = build_openai_cached_payload_with_effort(
            "gpt-5-mini",
            &payload,
            256,
            0.0,
            true,
            Some(ReasoningEffort::Medium),
        )
        .unwrap();
        assert_eq!(openai_med["reasoning_effort"], "medium");
        assert!(openai_med.get("output_config").is_none());

        let openrouter_high = build_openrouter_payload_with_effort(
            "anthropic/claude-haiku-5.5",
            &payload,
            256,
            0.0,
            "fallback",
            true,
            Some(ReasoningEffort::High),
        )
        .unwrap();
        assert_eq!(openrouter_high["reasoning_effort"], "high");
        assert_eq!(openrouter_high["provider"]["sort"], "latency");
    }
}

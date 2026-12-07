//! Chat Completions adapter with Predicted Outputs (`openai`, `fireworks`, `cerebras`).

use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};
use tabd_core::{
    is_loopback_url, AuthScheme, BackendCapabilities, BackendConfig, ReasoningEffort, TokenUsage,
};
use tokio_util::sync::CancellationToken;

use crate::adapter::{
    apply_capability_overrides, BackendAdapter, BackendError, BackendRequest, PromptPayload,
    StreamBox, WarmRequest,
};
use crate::http::{
    build_http_client, ensure_success, join_v1_endpoint, payload_to_chat, CredentialResolver,
    OpenAiSseMapper,
};
use crate::sse::sse_stream_from_response;

const DEFAULT_OPENAI_URL: &str = "https://api.openai.com/v1";
const DEFAULT_FIREWORKS_URL: &str = "https://api.fireworks.ai/inference/v1";
const DEFAULT_CEREBRAS_URL: &str = "https://api.cerebras.ai/v1";

/// Concrete provider served by [`ChatPredictedAdapter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatPredictedProvider {
    OpenAi,
    Fireworks,
    Cerebras,
}

impl ChatPredictedProvider {
    pub const fn id(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Fireworks => "fireworks",
            Self::Cerebras => "cerebras",
        }
    }

    pub const fn default_base_url(self) -> &'static str {
        match self {
            Self::OpenAi => DEFAULT_OPENAI_URL,
            Self::Fireworks => DEFAULT_FIREWORKS_URL,
            Self::Cerebras => DEFAULT_CEREBRAS_URL,
        }
    }
}

/// Builds the `/v1/chat/completions` payload, injecting `prediction` when `predicted_output` is set.
pub fn build_chat_predicted_payload(
    model: &str,
    payload: &PromptPayload,
    max_tokens: usize,
    temperature: f32,
    stream: bool,
) -> Result<Value, BackendError> {
    build_chat_predicted_payload_with_effort(model, payload, max_tokens, temperature, stream, None)
}

/// Builds the `/v1/chat/completions` payload with optional `reasoning_effort`.
pub fn build_chat_predicted_payload_with_effort(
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
        "max_tokens": max_tokens,
        "temperature": temperature,
    });
    if stream {
        body["stream_options"] = json!({ "include_usage": true });
    }
    if !chat.stop.is_empty() {
        body["stop"] = json!(chat.stop);
    }
    if let Some(original_window) = chat.predicted_output {
        body["prediction"] = json!({
            "type": "content",
            "content": original_window,
        });
    }
    if let Some(effort) = reasoning_effort {
        body["reasoning_effort"] = json!(effort.as_str());
    }
    Ok(body)
}

/// Adapter for Chat Completions endpoints supporting Predicted Outputs (`gpt-4.1`, `gpt-4o`,
/// Fireworks, Cerebras).
pub struct ChatPredictedAdapter {
    provider: ChatPredictedProvider,
    adapter_id: String,
    base_url: String,
    credentials: CredentialResolver,
    model: String,
    reasoning_effort: Option<ReasoningEffort>,
    capabilities: BackendCapabilities,
    client: reqwest::Client,
    endpoint_summary: String,
}

impl ChatPredictedAdapter {
    /// Builds a [`ChatPredictedAdapter`] from [`BackendConfig`].
    pub fn from_config(
        provider: ChatPredictedProvider,
        cfg: &BackendConfig,
    ) -> Result<Self, BackendError> {
        let base_url = cfg
            .base_url
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| provider.default_base_url().to_owned());
        let caps = apply_capability_overrides(BackendCapabilities::chat_predicted(), cfg);
        let endpoint_summary = join_v1_endpoint(&base_url, "/chat/completions");
        let adapter_id = if cfg.adapter.trim().eq_ignore_ascii_case("openai-compatible") {
            "openai-compatible".to_owned()
        } else {
            provider.id().to_owned()
        };
        let default_env = match provider {
            ChatPredictedProvider::OpenAi => {
                if adapter_id == "openai-compatible" && is_loopback_url(&base_url) {
                    None
                } else {
                    Some("OPENAI_API_KEY")
                }
            }
            ChatPredictedProvider::Fireworks => Some("FIREWORKS_API_KEY"),
            ChatPredictedProvider::Cerebras => Some("CEREBRAS_API_KEY"),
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
}

#[async_trait]
impl BackendAdapter for ChatPredictedAdapter {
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
        let body = build_chat_predicted_payload_with_effort(
            &self.model,
            &req.payload,
            req.max_tokens,
            req.temperature,
            true,
            req.reasoning_effort.or(self.reasoning_effort),
        )?;

        let req_builder = self.credentials.apply_auth(
            self.client.post(&self.endpoint_summary).json(&body),
            AuthScheme::Bearer,
        )?;

        let resp = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(BackendError::Cancelled),
            res = req_builder.send() => res?,
        };
        if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
            self.credentials.invalidate_cache();
        }
        let resp = ensure_success(resp).await?;

        Ok(sse_stream_from_response(
            resp,
            cancel,
            OpenAiSseMapper::new(),
        ))
    }

    async fn warm_cache(
        &self,
        _req: WarmRequest,
        _cancel: CancellationToken,
    ) -> Result<Option<TokenUsage>, BackendError> {
        Ok(None)
    }

    async fn health_check(&self) -> Result<(), BackendError> {
        let _ = self.provider;
        let health_url = join_v1_endpoint(&self.base_url, "/models");
        let req = self.credentials.apply_auth(
            self.client.get(&health_url).timeout(Duration::from_secs(5)),
            AuthScheme::Bearer,
        )?;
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
    use crate::adapter::{ChatMessage, StreamEvent};
    use crate::sse::{SseFrame, SseMapper};
    use tabd_core::FinishReason;

    #[test]
    fn openai_predicted_output_payload_serializes_prediction_field_when_present() {
        let with_pred = PromptPayload::Chat {
            messages: vec![
                ChatMessage::system("Rewrite window"),
                ChatMessage::user("fn foo() { return 1; }"),
            ],
            predicted_output: Some("fn foo() { return 1; }".to_owned()),
            stop: vec!["```".to_owned()],
            session_id: "ws-1".to_owned(),
        };

        let body = build_chat_predicted_payload("gpt-4.1", &with_pred, 256, 0.0, true).unwrap();
        assert_eq!(body["model"], "gpt-4.1");
        assert_eq!(body["prediction"]["type"], "content");
        assert_eq!(body["prediction"]["content"], "fn foo() { return 1; }");
        assert_eq!(body["stop"], json!(["```"]));

        let without_pred = PromptPayload::Chat {
            messages: vec![ChatMessage::user("hello")],
            predicted_output: None,
            stop: Vec::new(),
            session_id: "ws-1".to_owned(),
        };
        let body2 =
            build_chat_predicted_payload("gpt-4o", &without_pred, 128, 0.0, true).unwrap();
        assert!(body2.get("prediction").is_none());
        assert!(body2.get("reasoning_effort").is_none());

        let body_effort = build_chat_predicted_payload_with_effort(
            "gpt-4.1",
            &without_pred,
            128,
            0.0,
            true,
            Some(ReasoningEffort::Low),
        )
        .unwrap();
        assert_eq!(body_effort["reasoning_effort"], "low");
    }

    #[test]
    fn openai_sse_mapper_collects_deferred_usage_before_done() {
        let mut mapper = OpenAiSseMapper::new();
        let e1 = mapper
            .on_frame(SseFrame {
                event: None,
                data: r#"{"choices":[{"delta":{"content":"hello "},"finish_reason":null}]}"#
                    .to_owned(),
            })
            .unwrap();
        assert_eq!(e1, vec![StreamEvent::TextDelta("hello ".to_owned())]);

        let e2 = mapper
            .on_frame(SseFrame {
                event: None,
                data: r#"{"choices":[{"delta":{"content":"world"},"finish_reason":"stop"}]}"#
                    .to_owned(),
            })
            .unwrap();
        assert_eq!(e2, vec![StreamEvent::TextDelta("world".to_owned())]);

        // Final usage-only chunk before [DONE]
        let e3 = mapper
            .on_frame(SseFrame {
                event: None,
                data: r#"{"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":12,"prompt_tokens_details":{"cached_tokens":80}}}"#
                    .to_owned(),
            })
            .unwrap();
        assert!(e3.is_empty());

        let done = mapper
            .on_frame(SseFrame {
                event: None,
                data: "[DONE]".to_owned(),
            })
            .unwrap();
        assert_eq!(
            done,
            vec![StreamEvent::Completed {
                finish_reason: FinishReason::Stop,
                usage: TokenUsage {
                    input_tokens: 100,
                    cached_input_tokens: 80,
                    cache_write_tokens: 0,
                    output_tokens: 12,
                    billing_multiplier: None,
                    provider_cost_units: None,
                },
            }]
        );
    }
}

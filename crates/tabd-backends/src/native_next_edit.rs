//! Native next-edit backend adapters (`llama.cpp`, `ollama`, `vllm`, `inception`).

use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};
use tabd_core::{
    is_loopback_url, AuthScheme, BackendCapabilities, BackendConfig, FinishReason, ModelTier,
    TokenUsage,
};
use tokio_util::sync::CancellationToken;

use crate::adapter::{
    apply_capability_overrides, BackendAdapter, BackendError, BackendRequest, PromptPayload,
    StreamBox, StreamEvent, WarmRequest,
};
use crate::http::{
    build_http_client, ensure_success, join_endpoint, join_v1_endpoint, parse_openai_usage,
    payload_to_chat, payload_to_raw_text, CredentialResolver, OpenAiSseMapper,
};
use crate::ndjson::{ndjson_stream_from_response, NdjsonMapper};
use crate::sse::{sse_stream_from_response, SseFrame, SseMapper};

const DEFAULT_LLAMACPP_URL: &str = "http://127.0.0.1:8080";
const DEFAULT_OLLAMA_URL: &str = "http://127.0.0.1:11434";
const DEFAULT_VLLM_URL: &str = "http://127.0.0.1:8000";
const DEFAULT_INCEPTION_URL: &str = "https://api.inceptionlabs.ai";

/// Concrete provider dialect served by [`NativeNextEditAdapter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeNextEditProvider {
    LlamaCpp,
    Ollama,
    Vllm,
    Inception,
}

impl NativeNextEditProvider {
    pub const fn id(self) -> &'static str {
        match self {
            Self::LlamaCpp => "llamacpp",
            Self::Ollama => "ollama",
            Self::Vllm => "vllm",
            Self::Inception => "inception",
        }
    }

    pub const fn default_base_url(self) -> &'static str {
        match self {
            Self::LlamaCpp => DEFAULT_LLAMACPP_URL,
            Self::Ollama => DEFAULT_OLLAMA_URL,
            Self::Vllm => DEFAULT_VLLM_URL,
            Self::Inception => DEFAULT_INCEPTION_URL,
        }
    }
}

/// Builds the JSON payload for llama.cpp `/completion`.
pub fn build_llamacpp_completion_payload(
    prompt: &str,
    max_tokens: usize,
    temperature: f32,
    stop: &[String],
    t_max_predict_ms: u64,
    stream: bool,
) -> Value {
    json!({
        "prompt": prompt,
        "stream": stream,
        "cache_prompt": true,
        "n_predict": max_tokens,
        "t_max_predict_ms": t_max_predict_ms,
        "temperature": temperature,
        "stop": stop,
    })
}

/// Builds the JSON payload for Ollama `/api/generate` (raw next-edit mode).
pub fn build_ollama_generate_payload(
    model: &str,
    prompt: &str,
    max_tokens: usize,
    temperature: f32,
    stop: &[String],
    stream: bool,
) -> Value {
    let mut options = json!({
        "num_predict": max_tokens,
        "temperature": temperature,
    });
    if !stop.is_empty() {
        options["stop"] = json!(stop);
    }
    json!({
        "model": model,
        "prompt": prompt,
        "raw": true,
        "stream": stream,
        "keep_alive": "10m",
        "options": options,
    })
}

/// Builds the JSON payload for vLLM `/v1/completions`.
pub fn build_vllm_completion_payload(
    model: &str,
    prompt: &str,
    max_tokens: usize,
    temperature: f32,
    stop: &[String],
    stream: bool,
) -> Value {
    let mut body = json!({
        "model": model,
        "prompt": prompt,
        "stream": stream,
        "max_tokens": max_tokens,
        "temperature": temperature,
    });
    if stream {
        body["stream_options"] = json!({ "include_usage": true });
    }
    if !stop.is_empty() {
        body["stop"] = json!(stop);
    }
    body
}

/// Builds the JSON payload for Inception Mercury `/v1/edit/completions`.
pub fn build_inception_edit_payload(
    model: &str,
    payload: &PromptPayload,
    max_tokens: usize,
    temperature: f32,
    stream: bool,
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
    if !chat.stop.is_empty() {
        body["stop"] = json!(chat.stop);
    }
    Ok(body)
}

/// Parses llama.cpp `/completion` and `/infill` JSON usage fields.
pub(crate) fn parse_llamacpp_usage(val: &Value) -> TokenUsage {
    let timings = val.get("timings");
    let input_tokens = val
        .get("tokens_evaluated")
        .and_then(Value::as_u64)
        .or_else(|| timings.and_then(|t| t.get("prompt_n")).and_then(Value::as_u64))
        .unwrap_or(0);
    let output_tokens = val
        .get("tokens_predicted")
        .and_then(Value::as_u64)
        .or_else(|| timings.and_then(|t| t.get("predicted_n")).and_then(Value::as_u64))
        .unwrap_or(0);
    let cached_input_tokens = val
        .get("tokens_cached")
        .and_then(Value::as_u64)
        .or_else(|| timings.and_then(|t| t.get("cache_n")).and_then(Value::as_u64))
        .unwrap_or(0);

    TokenUsage {
        input_tokens,
        cached_input_tokens,
        cache_write_tokens: 0,
        output_tokens,
        billing_multiplier: None,
        provider_cost_units: None,
    }
}

/// Shared SSE mapper for llama.cpp `/completion` and `/infill`.
#[derive(Debug, Default)]
pub(crate) struct LlamaCppSseMapper {
    emitted_completed: bool,
    last_usage: TokenUsage,
}

impl LlamaCppSseMapper {
    pub(crate) fn new() -> Self {
        Self::default()
    }
}

impl SseMapper for LlamaCppSseMapper {
    fn on_frame(&mut self, frame: SseFrame) -> Result<Vec<StreamEvent>, BackendError> {
        let data = frame.data.trim();
        if data.is_empty() {
            return Ok(Vec::new());
        }
        if data == "[DONE]" {
            if !self.emitted_completed {
                self.emitted_completed = true;
                return Ok(vec![StreamEvent::Completed {
                    finish_reason: FinishReason::Stop,
                    usage: std::mem::take(&mut self.last_usage),
                }]);
            }
            return Ok(Vec::new());
        }

        let val: Value = serde_json::from_str(data)?;
        if let Some(err) = val.get("error").filter(|v| !v.is_null()) {
            return Err(BackendError::Stream(format!("llama.cpp stream error: {err}")));
        }

        let mut events = Vec::new();
        if let Some(content) = val.get("content").and_then(Value::as_str) {
            if !content.is_empty() {
                events.push(StreamEvent::TextDelta(content.to_owned()));
            }
        }

        self.last_usage = parse_llamacpp_usage(&val);

        if val.get("stop").and_then(Value::as_bool).unwrap_or(false) && !self.emitted_completed {
            let finish_reason = if val.get("stopped_limit").and_then(Value::as_bool).unwrap_or(false)
            {
                FinishReason::Length
            } else {
                FinishReason::Stop
            };
            self.emitted_completed = true;
            events.push(StreamEvent::Completed {
                finish_reason,
                usage: std::mem::take(&mut self.last_usage),
            });
        }

        Ok(events)
    }

    fn on_eof(&mut self) -> Result<Vec<StreamEvent>, BackendError> {
        if !self.emitted_completed {
            self.emitted_completed = true;
            return Ok(vec![StreamEvent::Completed {
                finish_reason: FinishReason::Stop,
                usage: std::mem::take(&mut self.last_usage),
            }]);
        }
        Ok(Vec::new())
    }
}

/// Parses Ollama `/api/generate` JSON usage fields.
pub(crate) fn parse_ollama_usage(val: &Value) -> TokenUsage {
    TokenUsage {
        input_tokens: val
            .get("prompt_eval_count")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        cached_input_tokens: 0,
        cache_write_tokens: 0,
        output_tokens: val.get("eval_count").and_then(Value::as_u64).unwrap_or(0),
        billing_multiplier: None,
        provider_cost_units: None,
    }
}

/// Shared NDJSON mapper for Ollama `/api/generate` (both next-edit and FIM).
#[derive(Debug, Default)]
pub(crate) struct OllamaNdjsonMapper {
    emitted_completed: bool,
    last_usage: TokenUsage,
}

impl OllamaNdjsonMapper {
    pub(crate) fn new() -> Self {
        Self::default()
    }
}

impl NdjsonMapper for OllamaNdjsonMapper {
    fn on_line(&mut self, line: &str) -> Result<Vec<StreamEvent>, BackendError> {
        let val: Value = serde_json::from_str(line)?;
        if let Some(err) = val.get("error").and_then(Value::as_str) {
            return Err(BackendError::Stream(format!("ollama stream error: {err}")));
        }

        let mut events = Vec::new();
        if let Some(resp) = val.get("response").and_then(Value::as_str) {
            if !resp.is_empty() {
                events.push(StreamEvent::TextDelta(resp.to_owned()));
            }
        }

        self.last_usage = parse_ollama_usage(&val);

        if val.get("done").and_then(Value::as_bool).unwrap_or(false) && !self.emitted_completed {
            let finish_reason = match val.get("done_reason").and_then(Value::as_str) {
                Some("length") => FinishReason::Length,
                Some("cancelled") | Some("canceled") => FinishReason::Cancelled,
                _ => FinishReason::Stop,
            };
            self.emitted_completed = true;
            events.push(StreamEvent::Completed {
                finish_reason,
                usage: std::mem::take(&mut self.last_usage),
            });
        }

        Ok(events)
    }

    fn on_eof(&mut self) -> Result<Vec<StreamEvent>, BackendError> {
        if !self.emitted_completed {
            self.emitted_completed = true;
            return Ok(vec![StreamEvent::Completed {
                finish_reason: FinishReason::Stop,
                usage: std::mem::take(&mut self.last_usage),
            }]);
        }
        Ok(Vec::new())
    }
}

/// Adapter for native next-edit and completion endpoints (`llama.cpp`, `ollama`, `vllm`, `inception`).
pub struct NativeNextEditAdapter {
    provider: NativeNextEditProvider,
    base_url: String,
    credentials: CredentialResolver,
    model: String,
    capabilities: BackendCapabilities,
    client: reqwest::Client,
    endpoint_summary: String,
}

impl NativeNextEditAdapter {
    /// Builds a [`NativeNextEditAdapter`] from [`BackendConfig`].
    pub fn from_config(
        provider: NativeNextEditProvider,
        cfg: &BackendConfig,
    ) -> Result<Self, BackendError> {
        let base_url = cfg
            .base_url
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| provider.default_base_url().to_owned());
        let caps = apply_capability_overrides(BackendCapabilities::native_next_edit(), cfg);
        let endpoint_summary = match provider {
            NativeNextEditProvider::LlamaCpp => join_endpoint(&base_url, "/completion"),
            NativeNextEditProvider::Ollama => join_endpoint(&base_url, "/api/generate"),
            NativeNextEditProvider::Vllm => join_v1_endpoint(&base_url, "/completions"),
            NativeNextEditProvider::Inception => join_v1_endpoint(&base_url, "/edit/completions"),
        };
        let default_env = match provider {
            NativeNextEditProvider::LlamaCpp
            | NativeNextEditProvider::Ollama
            | NativeNextEditProvider::Vllm => None,
            NativeNextEditProvider::Inception => Some("INCEPTION_API_KEY"),
        };

        Ok(Self {
            provider,
            base_url,
            credentials: CredentialResolver::from_config(cfg, default_env),
            model: cfg.model.clone(),
            capabilities: caps,
            client: build_http_client()?,
            endpoint_summary,
        })
    }

    fn post_request(&self, url: &str, body: &Value) -> Result<reqwest::RequestBuilder, BackendError> {
        self.credentials
            .apply_auth(self.client.post(url).json(body), AuthScheme::Bearer)
    }

    fn build_request_body(&self, req: &BackendRequest, stream: bool) -> Result<Value, BackendError> {
        match self.provider {
            NativeNextEditProvider::LlamaCpp => {
                let (prompt, stop) = payload_to_raw_text(&req.payload)?;
                let t_max = if req.tier == ModelTier::Deep {
                    2000
                } else {
                    800
                };
                Ok(build_llamacpp_completion_payload(
                    &prompt,
                    req.max_tokens,
                    req.temperature,
                    &stop,
                    t_max,
                    stream,
                ))
            }
            NativeNextEditProvider::Ollama => {
                let (prompt, stop) = payload_to_raw_text(&req.payload)?;
                Ok(build_ollama_generate_payload(
                    &self.model,
                    &prompt,
                    req.max_tokens,
                    req.temperature,
                    &stop,
                    stream,
                ))
            }
            NativeNextEditProvider::Vllm => {
                let (prompt, stop) = payload_to_raw_text(&req.payload)?;
                Ok(build_vllm_completion_payload(
                    &self.model,
                    &prompt,
                    req.max_tokens,
                    req.temperature,
                    &stop,
                    stream,
                ))
            }
            NativeNextEditProvider::Inception => build_inception_edit_payload(
                &self.model,
                &req.payload,
                req.max_tokens,
                req.temperature,
                stream,
            ),
        }
    }
}

#[async_trait]
impl BackendAdapter for NativeNextEditAdapter {
    fn id(&self) -> &str {
        self.provider.id()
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
        let body = self.build_request_body(&req, true)?;
        let req_builder = self.post_request(&self.endpoint_summary, &body)?;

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
            NativeNextEditProvider::LlamaCpp => Ok(sse_stream_from_response(
                resp,
                cancel,
                LlamaCppSseMapper::new(),
            )),
            NativeNextEditProvider::Ollama => Ok(ndjson_stream_from_response(
                resp,
                cancel,
                OllamaNdjsonMapper::new(),
            )),
            NativeNextEditProvider::Vllm | NativeNextEditProvider::Inception => Ok(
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

        let body = match self.provider {
            NativeNextEditProvider::LlamaCpp => {
                let (prompt, stop) = payload_to_raw_text(&req.payload)?;
                build_llamacpp_completion_payload(&prompt, 0, 0.0, &stop, 500, false)
            }
            NativeNextEditProvider::Ollama => {
                let (prompt, stop) = payload_to_raw_text(&req.payload)?;
                build_ollama_generate_payload(&self.model, &prompt, 1, 0.0, &stop, false)
            }
            NativeNextEditProvider::Vllm => {
                let (prompt, stop) = payload_to_raw_text(&req.payload)?;
                build_vllm_completion_payload(&self.model, &prompt, 1, 0.0, &stop, false)
            }
            NativeNextEditProvider::Inception => {
                build_inception_edit_payload(&self.model, &req.payload, 1, 0.0, false)?
            }
        };

        let req_builder = self.post_request(&self.endpoint_summary, &body)?;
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
            NativeNextEditProvider::LlamaCpp => parse_llamacpp_usage(&val),
            NativeNextEditProvider::Ollama => parse_ollama_usage(&val),
            NativeNextEditProvider::Vllm | NativeNextEditProvider::Inception => val
                .get("usage")
                .map(parse_openai_usage)
                .unwrap_or_default(),
        };
        Ok(Some(usage))
    }

    async fn health_check(&self) -> Result<(), BackendError> {
        let health_url = match self.provider {
            NativeNextEditProvider::LlamaCpp => join_endpoint(&self.base_url, "/health"),
            NativeNextEditProvider::Ollama => join_endpoint(&self.base_url, "/api/tags"),
            NativeNextEditProvider::Vllm | NativeNextEditProvider::Inception => {
                join_v1_endpoint(&self.base_url, "/models")
            }
        };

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
    use crate::adapter::ChatMessage;

    #[test]
    fn llamacpp_completion_payload_includes_cache_prompt_and_limits() {
        let stops = vec!["<|end|>".to_owned()];
        let body = build_llamacpp_completion_payload("fn main() {}", 160, 0.2, &stops, 800, true);
        assert_eq!(body["prompt"], "fn main() {}");
        assert_eq!(body["cache_prompt"], true);
        assert_eq!(body["t_max_predict_ms"], 800);
        assert_eq!(body["n_predict"], 160);
        assert_eq!(body["stream"], true);
        assert_eq!(body["stop"], json!(["<|end|>"]));
    }

    #[test]
    fn ollama_generate_payload_sets_keep_alive_raw_and_stream() {
        let stops = vec!["\n\n".to_owned()];
        let body =
            build_ollama_generate_payload("qwen2.5-coder:3b", "let x = ", 128, 0.0, &stops, true);
        assert_eq!(body["model"], "qwen2.5-coder:3b");
        assert_eq!(body["raw"], true);
        assert_eq!(body["stream"], true);
        assert_eq!(body["keep_alive"], "10m");
        assert_eq!(body["options"]["num_predict"], 128);
        assert_eq!(body["options"]["stop"], json!(["\n\n"]));
    }

    #[test]
    fn vllm_and_inception_payloads_serialize_cleanly() {
        let stops = vec!["</s>".to_owned()];
        let vllm = build_vllm_completion_payload("qwen-7b", "hello", 64, 0.1, &stops, true);
        assert_eq!(vllm["model"], "qwen-7b");
        assert_eq!(vllm["max_tokens"], 64);
        assert_eq!(vllm["stream_options"]["include_usage"], true);

        let chat_payload = PromptPayload::Chat {
            messages: vec![ChatMessage::user("edit this")],
            predicted_output: None,
            stop: stops,
            session_id: "s1".to_owned(),
        };
        let inc =
            build_inception_edit_payload("mercury-coder-small", &chat_payload, 160, 0.0, true)
                .unwrap();
        assert_eq!(inc["model"], "mercury-coder-small");
        assert_eq!(inc["messages"][0]["role"], "user");
        assert_eq!(inc["messages"][0]["content"], "edit this");
    }

    #[test]
    fn llamacpp_sse_and_ollama_ndjson_mappers_parse_deltas_and_usage() {
        let mut lcpp = LlamaCppSseMapper::new();
        let ev1 = lcpp
            .on_frame(SseFrame {
                event: None,
                data: r#"{"content":"let x = ","stop":false}"#.to_owned(),
            })
            .unwrap();
        assert_eq!(ev1, vec![StreamEvent::TextDelta("let x = ".to_owned())]);

        let ev2 = lcpp
            .on_frame(SseFrame {
                event: None,
                data: r#"{"content":"42;","stop":true,"stopped_eos":true,"tokens_evaluated":20,"tokens_predicted":4,"tokens_cached":15}"#.to_owned(),
            })
            .unwrap();
        assert_eq!(
            ev2,
            vec![
                StreamEvent::TextDelta("42;".to_owned()),
                StreamEvent::Completed {
                    finish_reason: FinishReason::Stop,
                    usage: TokenUsage {
                        input_tokens: 20,
                        cached_input_tokens: 15,
                        cache_write_tokens: 0,
                        output_tokens: 4,
                        billing_multiplier: None,
                        provider_cost_units: None,
                    },
                }
            ]
        );

        let mut ollama = OllamaNdjsonMapper::new();
        let o1 = ollama
            .on_line(r#"{"response":"foo","done":false}"#)
            .unwrap();
        assert_eq!(o1, vec![StreamEvent::TextDelta("foo".to_owned())]);
        let o2 = ollama
            .on_line(r#"{"response":"","done":true,"done_reason":"length","prompt_eval_count":30,"eval_count":10}"#)
            .unwrap();
        assert_eq!(
            o2,
            vec![StreamEvent::Completed {
                finish_reason: FinishReason::Length,
                usage: TokenUsage {
                    input_tokens: 30,
                    cached_input_tokens: 0,
                    cache_write_tokens: 0,
                    output_tokens: 10,
                    billing_multiplier: None,
                    provider_cost_units: None,
                },
            }]
        );
    }
}

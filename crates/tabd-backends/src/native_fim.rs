//! Native Fill-in-the-Middle (FIM) adapters (`llamacpp-infill`, `ollama-fim`,
//! `mistral-fim`, `deepseek-fim`) and model `fim_template` resolution.

use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};
use tabd_core::{is_loopback_url, AuthScheme, BackendCapabilities, BackendConfig, TokenUsage};
use tokio_util::sync::CancellationToken;

use crate::adapter::{
    apply_capability_overrides, BackendAdapter, BackendError, BackendRequest, FimExtraChunk,
    PromptPayload, StreamBox, WarmRequest,
};
use crate::http::{
    build_http_client, ensure_success, join_endpoint, join_v1_endpoint, CredentialResolver,
    OpenAiSseMapper,
};
use crate::ndjson::ndjson_stream_from_response;
use crate::native_next_edit::{LlamaCppSseMapper, OllamaNdjsonMapper};
use crate::sse::sse_stream_from_response;

const DEFAULT_LLAMACPP_URL: &str = "http://127.0.0.1:8080";
const DEFAULT_OLLAMA_URL: &str = "http://127.0.0.1:11434";
const DEFAULT_MISTRAL_URL: &str = "https://api.mistral.ai";
const DEFAULT_DEEPSEEK_URL: &str = "https://api.deepseek.com";

/// Token specification for a model family's Fill-in-the-Middle prompt format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FimTemplate {
    pub name: &'static str,
    pub prefix_token: &'static str,
    pub suffix_token: &'static str,
    pub middle_token: &'static str,
    pub file_sep_token: Option<&'static str>,
    pub default_stops: &'static [&'static str],
    /// Codestral places `[SUFFIX]` before `[PREFIX]` (`[SUFFIX]{suffix}[PREFIX]{prefix}`).
    pub suffix_first: bool,
}

impl FimTemplate {
    /// Formats `prefix`, `suffix`, and `extra_chunks` into a raw FIM token prompt.
    pub fn format_raw_prompt(
        &self,
        prefix: &str,
        suffix: &str,
        extra_chunks: &[FimExtraChunk],
    ) -> String {
        let mut out = String::new();
        for chunk in extra_chunks {
            if let Some(sep) = self.file_sep_token {
                out.push_str(sep);
                out.push_str(&chunk.filename);
                out.push('\n');
                out.push_str(&chunk.text);
                if !chunk.text.ends_with('\n') {
                    out.push('\n');
                }
            } else {
                out.push_str("// ");
                out.push_str(&chunk.filename);
                out.push('\n');
                out.push_str(&chunk.text);
                if !chunk.text.ends_with('\n') {
                    out.push('\n');
                }
            }
        }

        if self.suffix_first {
            out.push_str(self.suffix_token);
            out.push_str(suffix);
            out.push_str(self.prefix_token);
            out.push_str(prefix);
        } else {
            out.push_str(self.prefix_token);
            out.push_str(prefix);
            out.push_str(self.suffix_token);
            out.push_str(suffix);
            out.push_str(self.middle_token);
        }
        out
    }
}

const QWEN_FIM: FimTemplate = FimTemplate {
    name: "qwen",
    prefix_token: "<|fim_prefix|>",
    suffix_token: "<|fim_suffix|>",
    middle_token: "<|fim_middle|>",
    file_sep_token: Some("<|file_sep|>"),
    default_stops: &["<|endoftext|>", "<|fim_pad|>", "<|file_sep|>"],
    suffix_first: false,
};

const CODESTRAL_FIM: FimTemplate = FimTemplate {
    name: "codestral",
    prefix_token: "[PREFIX]",
    suffix_token: "[SUFFIX]",
    middle_token: "[MIDDLE]",
    file_sep_token: None,
    default_stops: &["</s>"],
    suffix_first: true,
};

const DEEPSEEK_FIM: FimTemplate = FimTemplate {
    name: "deepseek",
    prefix_token: "<｜fim▁begin｜>",
    suffix_token: "<｜fim▁hole｜>",
    middle_token: "<｜fim▁end｜>",
    file_sep_token: None,
    default_stops: &["<｜end▁of▁sentence｜>", "<|EOT|>"],
    suffix_first: false,
};

const LLAMA3_FIM: FimTemplate = FimTemplate {
    name: "llama3",
    prefix_token: "<PRE>",
    suffix_token: "<SUF>",
    middle_token: "<MID>",
    file_sep_token: None,
    default_stops: &["<EOT>", "<|eot_id|>"],
    suffix_first: false,
};

const STARCODER_FIM: FimTemplate = FimTemplate {
    name: "starcoder",
    prefix_token: "<fim_prefix>",
    suffix_token: "<fim_suffix>",
    middle_token: "<fim_middle>",
    file_sep_token: Some("<file_sep>"),
    default_stops: &["<|endoftext|>", "<file_sep>"],
    suffix_first: false,
};

/// Looks up an explicit `fim_template` name (`qwen`, `codestral`, `deepseek`, `llama3`, `starcoder`).
pub fn lookup_fim_template(name: &str) -> Option<FimTemplate> {
    match name.trim().to_ascii_lowercase().as_str() {
        "qwen" | "qwen2.5-coder" | "qwen-coder" => Some(QWEN_FIM),
        "codestral" | "mistral" => Some(CODESTRAL_FIM),
        "deepseek" | "deepseek-coder" => Some(DEEPSEEK_FIM),
        "llama3" | "codellama" | "llama" => Some(LLAMA3_FIM),
        "starcoder" | "starcoder2" | "santacoder" => Some(STARCODER_FIM),
        _ => None,
    }
}

/// Resolves the [`FimTemplate`] from an optional `fim_template` setting (`None` or `"auto"`
/// infers from `model`; explicit names must match a supported template family).
pub fn resolve_fim_template(
    fim_template: Option<&str>,
    model: &str,
) -> Result<FimTemplate, BackendError> {
    if let Some(spec) = fim_template.map(str::trim).filter(|s| !s.is_empty()) {
        if !spec.eq_ignore_ascii_case("auto") {
            return lookup_fim_template(spec).ok_or_else(|| {
                BackendError::Config(format!("unknown fim_template '{spec}'"))
            });
        }
    }

    let m = model.to_ascii_lowercase();
    if m.contains("qwen") {
        Ok(QWEN_FIM)
    } else if m.contains("codestral") || m.contains("mistral") {
        Ok(CODESTRAL_FIM)
    } else if m.contains("deepseek") {
        Ok(DEEPSEEK_FIM)
    } else if m.contains("llama") {
        Ok(LLAMA3_FIM)
    } else if m.contains("starcoder") || m.contains("santacoder") {
        Ok(STARCODER_FIM)
    } else {
        Ok(QWEN_FIM)
    }
}

/// Concrete provider dialect served by [`NativeFimAdapter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeFimProvider {
    LlamaCppInfill,
    OllamaFim,
    MistralFim,
    DeepSeekFim,
}

impl NativeFimProvider {
    pub const fn id(self) -> &'static str {
        match self {
            Self::LlamaCppInfill => "llamacpp-infill",
            Self::OllamaFim => "ollama-fim",
            Self::MistralFim => "mistral-fim",
            Self::DeepSeekFim => "deepseek-fim",
        }
    }

    pub const fn default_base_url(self) -> &'static str {
        match self {
            Self::LlamaCppInfill => DEFAULT_LLAMACPP_URL,
            Self::OllamaFim => DEFAULT_OLLAMA_URL,
            Self::MistralFim => DEFAULT_MISTRAL_URL,
            Self::DeepSeekFim => DEFAULT_DEEPSEEK_URL,
        }
    }
}

/// Borrowed inputs for constructing a native FIM request payload.
#[derive(Debug, Clone, Copy)]
pub struct FimPayloadInput<'a> {
    pub prefix: &'a str,
    pub suffix: &'a str,
    pub extra_chunks: &'a [FimExtraChunk],
    pub max_tokens: usize,
    pub temperature: f32,
    pub stop: &'a [String],
    pub stream: bool,
}

/// Builds the JSON payload for llama.cpp `/infill`.
pub fn build_llamacpp_infill_payload(input: FimPayloadInput<'_>) -> Value {
    json!({
        "input_prefix": input.prefix,
        "input_suffix": input.suffix,
        "input_extra": input.extra_chunks,
        "stream": input.stream,
        "cache_prompt": true,
        "n_predict": input.max_tokens,
        "temperature": input.temperature,
        "stop": input.stop,
    })
}

/// Builds the JSON payload for Ollama `/api/generate` with native `suffix`.
pub fn build_ollama_fim_payload(model: &str, input: FimPayloadInput<'_>) -> Value {
    let prompt = prepend_extra_chunks_as_comments(input.prefix, input.extra_chunks);
    let mut options = json!({
        "num_predict": input.max_tokens,
        "temperature": input.temperature,
    });
    if !input.stop.is_empty() {
        options["stop"] = json!(input.stop);
    }
    json!({
        "model": model,
        "prompt": prompt,
        "suffix": input.suffix,
        "stream": input.stream,
        "keep_alive": "10m",
        "options": options,
    })
}

fn build_hosted_fim_payload(model: &str, input: FimPayloadInput<'_>) -> Value {
    let prompt = prepend_extra_chunks_as_comments(input.prefix, input.extra_chunks);
    let mut body = json!({
        "model": model,
        "prompt": prompt,
        "suffix": input.suffix,
        "stream": input.stream,
        "max_tokens": input.max_tokens,
        "temperature": input.temperature,
    });
    if !input.stop.is_empty() {
        body["stop"] = json!(input.stop);
    }
    body
}

/// Builds the JSON payload for Mistral Codestral `/v1/fim/completions`.
pub fn build_mistral_fim_payload(model: &str, input: FimPayloadInput<'_>) -> Value {
    build_hosted_fim_payload(model, input)
}

/// Builds the JSON payload for DeepSeek `/beta/completions` FIM.
pub fn build_deepseek_fim_payload(model: &str, input: FimPayloadInput<'_>) -> Value {
    build_hosted_fim_payload(model, input)
}

fn prepend_extra_chunks_as_comments(prefix: &str, extra_chunks: &[FimExtraChunk]) -> String {
    if extra_chunks.is_empty() {
        return prefix.to_owned();
    }
    let mut out = String::new();
    for chunk in extra_chunks {
        out.push_str("// file: ");
        out.push_str(&chunk.filename);
        out.push('\n');
        out.push_str(&chunk.text);
        if !chunk.text.ends_with('\n') {
            out.push('\n');
        }
    }
    out.push_str(prefix);
    out
}

fn join_beta_completions_endpoint(base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    if base.ends_with("/beta") {
        format!("{base}/completions")
    } else {
        format!("{base}/beta/completions")
    }
}

/// Adapter for native Fill-in-the-Middle backends (`llamacpp-infill`, `ollama-fim`,
/// `mistral-fim`, `deepseek-fim`).
pub struct NativeFimAdapter {
    provider: NativeFimProvider,
    base_url: String,
    credentials: CredentialResolver,
    model: String,
    fim_template: FimTemplate,
    capabilities: BackendCapabilities,
    client: reqwest::Client,
    endpoint_summary: String,
}

impl NativeFimAdapter {
    /// Builds a [`NativeFimAdapter`] from [`BackendConfig`].
    pub fn from_config(provider: NativeFimProvider, cfg: &BackendConfig) -> Result<Self, BackendError> {
        let base_url = cfg
            .base_url
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| provider.default_base_url().to_owned());
        let fim_template = resolve_fim_template(cfg.fim_template.as_deref(), &cfg.model)?;
        let caps = apply_capability_overrides(BackendCapabilities::native_fim(), cfg);
        let endpoint_summary = match provider {
            NativeFimProvider::LlamaCppInfill => join_endpoint(&base_url, "/infill"),
            NativeFimProvider::OllamaFim => join_endpoint(&base_url, "/api/generate"),
            NativeFimProvider::MistralFim => join_v1_endpoint(&base_url, "/fim/completions"),
            NativeFimProvider::DeepSeekFim => join_beta_completions_endpoint(&base_url),
        };
        let default_env = match provider {
            NativeFimProvider::LlamaCppInfill | NativeFimProvider::OllamaFim => None,
            NativeFimProvider::MistralFim => Some("MISTRAL_API_KEY"),
            NativeFimProvider::DeepSeekFim => Some("DEEPSEEK_API_KEY"),
        };

        Ok(Self {
            provider,
            base_url,
            credentials: CredentialResolver::from_config(cfg, default_env),
            model: cfg.model.clone(),
            fim_template,
            capabilities: caps,
            client: build_http_client()?,
            endpoint_summary,
        })
    }

    /// Returns the resolved [`FimTemplate`] for this adapter's model/config.
    pub fn fim_template(&self) -> &FimTemplate {
        &self.fim_template
    }

    fn build_payload(&self, req: &BackendRequest, stream: bool) -> Result<Value, BackendError> {
        let (prefix, suffix, extra_chunks, stop) = match &req.payload {
            PromptPayload::Fim {
                prefix,
                suffix,
                extra_chunks,
                stop,
            } => (prefix.as_str(), suffix.as_str(), extra_chunks.as_slice(), stop.as_slice()),
            _ => {
                return Err(BackendError::InvalidPayload(
                    "native FIM adapter requires PromptPayload::Fim".to_owned(),
                ))
            }
        };

        let input = FimPayloadInput {
            prefix,
            suffix,
            extra_chunks,
            max_tokens: req.max_tokens,
            temperature: req.temperature,
            stop,
            stream,
        };

        let body = match self.provider {
            NativeFimProvider::LlamaCppInfill => build_llamacpp_infill_payload(input),
            NativeFimProvider::OllamaFim => build_ollama_fim_payload(&self.model, input),
            NativeFimProvider::MistralFim => build_mistral_fim_payload(&self.model, input),
            NativeFimProvider::DeepSeekFim => build_deepseek_fim_payload(&self.model, input),
        };
        Ok(body)
    }
}

#[async_trait]
impl BackendAdapter for NativeFimAdapter {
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
        let body = self.build_payload(&req, true)?;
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

        match self.provider {
            NativeFimProvider::LlamaCppInfill => Ok(sse_stream_from_response(
                resp,
                cancel,
                LlamaCppSseMapper::new(),
            )),
            NativeFimProvider::OllamaFim => Ok(ndjson_stream_from_response(
                resp,
                cancel,
                OllamaNdjsonMapper::new(),
            )),
            NativeFimProvider::MistralFim | NativeFimProvider::DeepSeekFim => Ok(
                sse_stream_from_response(resp, cancel, OpenAiSseMapper::new()),
            ),
        }
    }

    async fn warm_cache(
        &self,
        _req: WarmRequest,
        _cancel: CancellationToken,
    ) -> Result<Option<TokenUsage>, BackendError> {
        Ok(None)
    }

    async fn health_check(&self) -> Result<(), BackendError> {
        let health_url = match self.provider {
            NativeFimProvider::LlamaCppInfill => join_endpoint(&self.base_url, "/health"),
            NativeFimProvider::OllamaFim => join_endpoint(&self.base_url, "/api/tags"),
            NativeFimProvider::MistralFim => join_v1_endpoint(&self.base_url, "/models"),
            NativeFimProvider::DeepSeekFim => {
                let base = self.base_url.trim_end_matches('/').trim_end_matches("/beta");
                join_endpoint(base, "/models")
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

    #[test]
    fn fim_template_auto_resolution_and_explicit_override() {
        assert_eq!(
            resolve_fim_template(Some("auto"), "qwen2.5-coder:3b")
                .unwrap()
                .name,
            "qwen"
        );
        assert_eq!(
            resolve_fim_template(None, "codestral-latest").unwrap().name,
            "codestral"
        );
        assert_eq!(
            resolve_fim_template(Some("auto"), "deepseek-coder-v2")
                .unwrap()
                .name,
            "deepseek"
        );
        assert_eq!(
            resolve_fim_template(Some("auto"), "codellama-7b-instruct")
                .unwrap()
                .name,
            "llama3"
        );
        assert_eq!(
            resolve_fim_template(Some("auto"), "starcoder2-7b")
                .unwrap()
                .name,
            "starcoder"
        );

        // Explicit override beats model name
        let overridden = resolve_fim_template(Some("codestral"), "qwen2.5-coder:3b").unwrap();
        assert_eq!(overridden.name, "codestral");
        assert!(overridden.suffix_first);
        assert_eq!(
            overridden.format_raw_prompt("PRE", "SUF", &[]),
            "[SUFFIX]SUF[PREFIX]PRE"
        );

        let qwen_raw = QWEN_FIM.format_raw_prompt(
            "fn a() {",
            "}",
            &[FimExtraChunk {
                filename: "types.rs".to_owned(),
                text: "struct Foo;".to_owned(),
            }],
        );
        assert_eq!(
            qwen_raw,
            "<|file_sep|>types.rs\nstruct Foo;\n<|fim_prefix|>fn a() {<|fim_suffix|>}<|fim_middle|>"
        );

        // Unknown explicit template fails closed
        let err = resolve_fim_template(Some("totally-unknown-fim"), "qwen");
        assert!(matches!(err, Err(BackendError::Config(_))));
    }

    #[test]
    fn llamacpp_infill_ollama_mistral_and_deepseek_fim_payloads() {
        let extra = vec![FimExtraChunk {
            filename: "lib.rs".to_owned(),
            text: "pub const N: usize = 4;".to_owned(),
        }];
        let stops = vec!["\n\n".to_owned()];

        let infill = build_llamacpp_infill_payload(FimPayloadInput {
            prefix: "let a = ",
            suffix: ";",
            extra_chunks: &extra,
            max_tokens: 64,
            temperature: 0.0,
            stop: &stops,
            stream: true,
        });
        assert_eq!(infill["input_prefix"], "let a = ");
        assert_eq!(infill["input_suffix"], ";");
        assert_eq!(infill["input_extra"][0]["filename"], "lib.rs");
        assert_eq!(infill["input_extra"][0]["text"], "pub const N: usize = 4;");
        assert_eq!(infill["cache_prompt"], true);
        assert_eq!(infill["n_predict"], 64);

        let ollama = build_ollama_fim_payload(
            "qwen2.5-coder:3b",
            FimPayloadInput {
                prefix: "let a = ",
                suffix: ";",
                extra_chunks: &extra,
                max_tokens: 64,
                temperature: 0.0,
                stop: &stops,
                stream: true,
            },
        );
        assert_eq!(ollama["suffix"], ";");
        assert!(ollama["prompt"]
            .as_str()
            .unwrap()
            .contains("// file: lib.rs"));
        assert_eq!(ollama["keep_alive"], "10m");

        let mistral = build_mistral_fim_payload(
            "codestral-latest",
            FimPayloadInput {
                prefix: "fn f() {",
                suffix: "}",
                extra_chunks: &[],
                max_tokens: 128,
                temperature: 0.0,
                stop: &stops,
                stream: true,
            },
        );
        assert_eq!(mistral["model"], "codestral-latest");
        assert_eq!(mistral["prompt"], "fn f() {");
        assert_eq!(mistral["suffix"], "}");

        let deepseek = build_deepseek_fim_payload(
            "deepseek-chat",
            FimPayloadInput {
                prefix: "fn g() {",
                suffix: "}",
                extra_chunks: &[],
                max_tokens: 128,
                temperature: 0.0,
                stop: &[],
                stream: true,
            },
        );
        assert_eq!(deepseek["model"], "deepseek-chat");
        assert_eq!(deepseek["prompt"], "fn g() {");
        assert_eq!(deepseek["suffix"], "}");
    }
}

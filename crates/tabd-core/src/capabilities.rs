//! Prompt formats, prompt caching modes, and backend capability descriptors.

use serde::{Deserialize, Serialize};

/// Supported prompt formatting dialects across local and hosted backends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PromptFormat {
    #[serde(rename = "zeta2_1", alias = "zeta2-1", alias = "Zeta2_1")]
    Zeta2_1,
    #[serde(rename = "sweep", alias = "Sweep")]
    Sweep,
    #[serde(rename = "instinct", alias = "Instinct")]
    Instinct,
    #[serde(rename = "marker-chat", alias = "marker_chat", alias = "MarkerChat")]
    MarkerChat,
    #[serde(
        rename = "window-rewrite",
        alias = "window_rewrite",
        alias = "WindowRewrite"
    )]
    WindowRewrite,
    #[serde(rename = "fim", alias = "Fim")]
    Fim,
}

/// Prompt prefix caching support mode advertised by a backend adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum PromptCacheMode {
    #[default]
    #[serde(rename = "none", alias = "None")]
    None,
    #[serde(rename = "implicit", alias = "Implicit")]
    Implicit,
    #[serde(
        rename = "explicit-breakpoints",
        alias = "explicit_breakpoints",
        alias = "ExplicitBreakpoints"
    )]
    ExplicitBreakpoints,
}

/// Runtime capabilities of a configured model backend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

impl Default for BackendCapabilities {
    fn default() -> Self {
        Self {
            fim: false,
            predicted_output: false,
            prompt_cache: PromptCacheMode::None,
            warm: false,
            grammar_prefix: false,
            supports_streaming: true,
            supports_stop_sequences: true,
            context_tokens: 8192,
            max_output_tokens: 160,
            billing_tracked: false,
        }
    }
}

impl BackendCapabilities {
    /// Capabilities for local/dedicated next-edit endpoints (`llama.cpp`, `ollama`, `vllm`, `inception`).
    pub fn native_next_edit() -> Self {
        Self {
            fim: false,
            predicted_output: false,
            prompt_cache: PromptCacheMode::Implicit,
            warm: true,
            grammar_prefix: false,
            supports_streaming: true,
            supports_stop_sequences: true,
            context_tokens: 16384,
            max_output_tokens: 160,
            billing_tracked: false,
        }
    }

    /// Capabilities for native Fill-in-the-Middle backends (`/infill`, Codestral, DeepSeek FIM).
    pub fn native_fim() -> Self {
        Self {
            fim: true,
            predicted_output: false,
            prompt_cache: PromptCacheMode::Implicit,
            warm: false,
            grammar_prefix: false,
            supports_streaming: true,
            supports_stop_sequences: true,
            context_tokens: 16384,
            max_output_tokens: 128,
            billing_tracked: false,
        }
    }

    /// Capabilities for Chat Completions with Predicted Outputs (`gpt-4.1`, `gpt-4o`, Fireworks, Cerebras).
    pub fn chat_predicted() -> Self {
        Self {
            fim: false,
            predicted_output: true,
            prompt_cache: PromptCacheMode::Implicit,
            warm: false,
            grammar_prefix: false,
            supports_streaming: true,
            supports_stop_sequences: true,
            context_tokens: 32768,
            max_output_tokens: 512,
            billing_tracked: false,
        }
    }

    /// Capabilities for prompt-cached chat backends (Anthropic Claude with explicit breakpoints,
    /// or OpenAI / OpenRouter with implicit prefix caching).
    pub fn chat_cached(explicit_breakpoints: bool) -> Self {
        Self {
            fim: false,
            predicted_output: false,
            prompt_cache: if explicit_breakpoints {
                PromptCacheMode::ExplicitBreakpoints
            } else {
                PromptCacheMode::Implicit
            },
            warm: true,
            grammar_prefix: false,
            supports_streaming: true,
            supports_stop_sequences: true,
            context_tokens: 65536,
            max_output_tokens: 512,
            billing_tracked: false,
        }
    }

    /// Capabilities for kept-alive Copilot SDK / Claude Agent SDK subprocess bridges.
    pub fn agent_sdk() -> Self {
        Self {
            fim: false,
            predicted_output: false,
            prompt_cache: PromptCacheMode::Implicit,
            warm: false,
            grammar_prefix: false,
            supports_streaming: true,
            supports_stop_sequences: false,
            context_tokens: 32768,
            max_output_tokens: 512,
            billing_tracked: true,
        }
    }

    /// Capabilities for deterministic in-memory `MockBackend` testing and replay.
    pub fn mock() -> Self {
        Self {
            fim: true,
            predicted_output: true,
            prompt_cache: PromptCacheMode::Implicit,
            warm: true,
            grammar_prefix: true,
            supports_streaming: true,
            supports_stop_sequences: true,
            context_tokens: 32768,
            max_output_tokens: 512,
            billing_tracked: false,
        }
    }
}

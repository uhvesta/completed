//! Configuration schema, presets, TOML serialization, validation, and scoped overrides.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use globset::Glob;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::capabilities::{BackendCapabilities, PromptFormat};
use crate::security::consent::validate_local_only_url;
use crate::security::ignore::DEFAULT_MAX_FILE_BYTES;
use crate::types::TokenUsage;

/// High-level backend preset controlling local vs hosted tier defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum BackendPreset {
    #[default]
    #[serde(rename = "local-small", alias = "local_small", alias = "LocalSmall")]
    LocalSmall,
    #[serde(rename = "hosted-fast", alias = "hosted_fast", alias = "HostedFast")]
    HostedFast,
    #[serde(rename = "quality", alias = "Quality")]
    Quality,
}

/// High-level trigger debounce preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum TriggerPreset {
    #[serde(rename = "eager", alias = "Eager")]
    Eager,
    #[default]
    #[serde(rename = "balanced", alias = "Balanced")]
    Balanced,
    #[serde(rename = "frugal", alias = "Frugal")]
    Frugal,
}

/// Optional reasoning/thinking effort level for models that support it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    Low,
    Medium,
    High,
}

impl ReasoningEffort {
    /// Returns the lowercase wire representation (`"low"`, `"medium"`, or `"high"`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
}

/// HTTP authentication header scheme for hosted model backends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AuthScheme {
    Bearer,
    XApiKey,
}

/// Per-million-token USD pricing rates for cost estimation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PricingConfig {
    pub input_per_million_usd: f64,
    pub cached_input_per_million_usd: f64,
    pub cache_write_per_million_usd: f64,
    pub output_per_million_usd: f64,
}

impl Default for PricingConfig {
    fn default() -> Self {
        Self {
            input_per_million_usd: 0.0,
            cached_input_per_million_usd: 0.0,
            cache_write_per_million_usd: 0.0,
            output_per_million_usd: 0.0,
        }
    }
}

/// Computed USD cost breakdown for a [`TokenUsage`] sample.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct CostBreakdown {
    pub input_usd: f64,
    pub cached_input_usd: f64,
    pub cache_write_usd: f64,
    pub output_usd: f64,
    pub total_usd: f64,
    pub cache_savings_usd: f64,
}

impl PricingConfig {
    /// Returns built-in per-million-token USD pricing defaults for well-known models.
    pub fn default_for_model(model: &str, is_local: bool) -> Self {
        if is_local {
            return Self::default();
        }
        let m = model.to_ascii_lowercase();
        if m.contains("haiku") {
            Self {
                input_per_million_usd: 1.00,
                cached_input_per_million_usd: 0.10,
                cache_write_per_million_usd: 1.25,
                output_per_million_usd: 5.00,
            }
        } else if m.contains("sonnet") {
            Self {
                input_per_million_usd: 3.00,
                cached_input_per_million_usd: 0.30,
                cache_write_per_million_usd: 3.75,
                output_per_million_usd: 15.00,
            }
        } else if m.contains("opus") {
            Self {
                input_per_million_usd: 15.00,
                cached_input_per_million_usd: 1.50,
                cache_write_per_million_usd: 18.75,
                output_per_million_usd: 75.00,
            }
        } else if m.contains("gpt-4.1-mini") || m.contains("gpt-4o-mini") {
            Self {
                input_per_million_usd: 0.40,
                cached_input_per_million_usd: 0.10,
                cache_write_per_million_usd: 0.40,
                output_per_million_usd: 1.60,
            }
        } else if m.contains("gpt-4.1") || m.contains("gpt-4o") {
            Self {
                input_per_million_usd: 2.00,
                cached_input_per_million_usd: 0.50,
                cache_write_per_million_usd: 2.00,
                output_per_million_usd: 8.00,
            }
        } else if m.contains("codestral") || m.contains("mistral") {
            Self {
                input_per_million_usd: 0.30,
                cached_input_per_million_usd: 0.30,
                cache_write_per_million_usd: 0.30,
                output_per_million_usd: 0.90,
            }
        } else if m.contains("deepseek") {
            Self {
                input_per_million_usd: 0.27,
                cached_input_per_million_usd: 0.07,
                cache_write_per_million_usd: 0.27,
                output_per_million_usd: 1.10,
            }
        } else {
            Self::default()
        }
    }

    /// Computes dollar cost breakdown and prompt-cache savings for `usage`.
    pub fn compute_cost(&self, usage: &TokenUsage) -> CostBreakdown {
        let uncached_input = usage
            .input_tokens
            .saturating_sub(usage.cached_input_tokens)
            .saturating_sub(usage.cache_write_tokens);
        let input_usd = (uncached_input as f64 / 1_000_000.0) * self.input_per_million_usd;
        let cached_input_usd =
            (usage.cached_input_tokens as f64 / 1_000_000.0) * self.cached_input_per_million_usd;
        let cache_write_usd =
            (usage.cache_write_tokens as f64 / 1_000_000.0) * self.cache_write_per_million_usd;
        let output_usd = (usage.output_tokens as f64 / 1_000_000.0) * self.output_per_million_usd;
        let total_usd = input_usd + cached_input_usd + cache_write_usd + output_usd;
        let cache_savings_usd = (usage.cached_input_tokens as f64 / 1_000_000.0)
            * (self.input_per_million_usd - self.cached_input_per_million_usd).max(0.0);
        CostBreakdown {
            input_usd,
            cached_input_usd,
            cache_write_usd,
            output_usd,
            total_usd,
            cache_savings_usd,
        }
    }
}

/// Configuration for a single model backend tier (`fast`, `deep`, or named `[models.<name>]` profile).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BackendConfig {
    /// Adapter class identifier (`openai-compatible`, `anthropic`, `ollama`,
    /// `llamacpp-infill`, `mistral-fim`, `deepseek-fim`, `inception`,
    /// `copilot-sdk`, `claude-agent-sdk`, `mock`).
    pub adapter: String,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// Account name under OS keychain service `"tabd"` (e.g. `"anthropic"`).
    #[serde(default)]
    pub api_key_keychain: Option<String>,
    /// External credential helper command executed directly without shell interpolation.
    #[serde(default)]
    pub api_key_command: Option<Vec<String>>,
    /// Override HTTP authentication header style (`bearer` or `x-api-key`).
    #[serde(default)]
    pub auth_scheme: Option<AuthScheme>,
    pub model: String,
    pub format: PromptFormat,
    #[serde(default)]
    pub fim_template: Option<String>,
    #[serde(default)]
    pub capabilities: Option<BackendCapabilities>,
    #[serde(default)]
    pub context_tokens: Option<usize>,
    #[serde(default)]
    pub max_output_tokens: Option<usize>,
    #[serde(default)]
    pub requests_per_hour: Option<u32>,
    #[serde(default)]
    pub tokens_per_day: Option<u64>,
    /// Enforced `"none"` for agent SDK adapters.
    #[serde(default)]
    pub tools: Option<String>,
    /// Enforced `1` for agent SDK adapters.
    #[serde(default)]
    pub max_turns: Option<u32>,
    /// Optional reasoning effort (`low`, `medium`, `high`).
    #[serde(default)]
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Optional per-million-token USD pricing override (`[models.<name>.pricing]`).
    #[serde(default)]
    pub pricing: Option<PricingConfig>,
}

/// Per-role routing table (`[routing]`) mapping engine roles to named `[models.<name>]` profiles.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RoutingConfig {
    pub fast: Option<String>,
    pub deep: Option<String>,
    pub plan: Option<String>,
    pub on_demand: Option<String>,
    pub speculative: Option<String>,
    pub fim: Option<String>,
}

/// Prompt context assembly budgets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ContextConfig {
    pub window_lines_above: usize,
    pub window_lines_below: usize,
    pub history_max_events: usize,
    pub history_max_tokens: usize,
    pub retrieval_max_tokens: usize,
    pub diagnostic_lines_radius: usize,
    pub recent_files_limit: usize,
    pub workspace_index_enabled: bool,
}

impl Default for ContextConfig {
    fn default() -> Self {
        Self {
            window_lines_above: 5,
            window_lines_below: 10,
            history_max_events: 10,
            history_max_tokens: 1500,
            retrieval_max_tokens: 1000,
            diagnostic_lines_radius: 20,
            recent_files_limit: 16,
            workspace_index_enabled: true,
        }
    }
}

/// Suggestion show/suppress filter configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FilterConfig {
    pub enabled: bool,
    pub cost_ratio: f32,
    pub model_path: Option<PathBuf>,
}

impl Default for FilterConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            cost_ratio: 0.25,
            model_path: None,
        }
    }
}

/// Multi-site edit propagation plan configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PlanConfig {
    pub enabled: bool,
    pub max_sites: usize,
    pub deep_budget_ms: u64,
    pub reanchor_search_radius: u32,
    pub consecutive_rejects_rebuild: u8,
}

impl Default for PlanConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_sites: 8,
            deep_budget_ms: 2000,
            reanchor_search_radius: 64,
            consecutive_rejects_rebuild: 2,
        }
    }
}

/// Security, ignore, file size, and fallback quota settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SecurityConfig {
    pub extra_ignore_globs: Vec<String>,
    pub max_file_bytes: usize,
    pub default_requests_per_hour: Option<u32>,
    pub default_tokens_per_day: Option<u64>,
    pub consent_store_path: Option<PathBuf>,
    #[serde(default)]
    pub require_egress_consent: bool,
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            extra_ignore_globs: Vec::new(),
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            default_requests_per_hour: Some(600),
            default_tokens_per_day: Some(2_000_000),
            consent_store_path: None,
            require_egress_consent: false,
        }
    }
}

/// Configurable custom LSP JSON-RPC method names (`[protocol.methods]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProtocolMethodsConfig {
    pub suggest: String,
    pub suggest_aliases: Vec<String>,
    pub context: String,
    pub plan: String,
    pub outcome: String,
    pub status: String,
    pub consent: String,
    pub notify_suggestion: String,
    pub notify_clear_suggestion: String,
    pub notify_plan: String,
    pub notify_consent_required: String,
    pub notify_status_update: String,
}

impl Default for ProtocolMethodsConfig {
    fn default() -> Self {
        Self {
            suggest: "tabd/suggest".to_owned(),
            suggest_aliases: vec![
                "textDocument/inlineEdit".to_owned(),
                "copilot/nes".to_owned(),
            ],
            context: "tabd/context".to_owned(),
            plan: "tabd/plan".to_owned(),
            outcome: "tabd/outcome".to_owned(),
            status: "tabd/status".to_owned(),
            consent: "tabd/consent".to_owned(),
            notify_suggestion: "tabd/suggestion".to_owned(),
            notify_clear_suggestion: "tabd/clearSuggestion".to_owned(),
            notify_plan: "tabd/plan".to_owned(),
            notify_consent_required: "tabd/consentRequired".to_owned(),
            notify_status_update: "tabd/statusUpdate".to_owned(),
        }
    }
}

/// LSP protocol customization.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ProtocolConfig {
    pub methods: ProtocolMethodsConfig,
}

/// Optional loopback OpenAI-compatible HTTP proxy settings (disabled by default).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HttpProxyConfig {
    pub enabled: bool,
    pub bind: String,
    pub rate_limit_rpm: u32,
}

impl Default for HttpProxyConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind: "127.0.0.1:0".to_owned(),
            rate_limit_rpm: 60,
        }
    }
}

/// Local-only JSONL trace logging settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TraceConfig {
    pub enabled: bool,
    pub retention_days: u32,
    pub dir: Option<PathBuf>,
}

impl Default for TraceConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            retention_days: 30,
            dir: None,
        }
    }
}

/// Per-language and/or per-path configuration override.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ScopedOverride {
    pub language: Option<String>,
    pub path_glob: Option<String>,
    pub enabled: Option<bool>,
    pub trigger_preset: Option<TriggerPreset>,
    pub window_lines_above: Option<usize>,
    pub window_lines_below: Option<usize>,
    pub history_max_tokens: Option<usize>,
    pub retrieval_max_tokens: Option<usize>,
    pub cost_ratio: Option<f32>,
    pub plan_enabled: Option<bool>,
    pub fast_model: Option<String>,
    pub deep_model: Option<String>,
    pub plan_model: Option<String>,
    pub on_demand_model: Option<String>,
}

/// Resolved effective settings for a given `(language_id, path)` after applying [`ScopedOverride`]s.
#[derive(Debug, Clone, PartialEq)]
pub struct EffectiveConfig {
    pub enabled: bool,
    pub trigger_preset: TriggerPreset,
    pub window_lines_above: usize,
    pub window_lines_below: usize,
    pub history_max_tokens: usize,
    pub retrieval_max_tokens: usize,
    pub cost_ratio: f32,
    pub plan_enabled: bool,
    pub fast_model: Option<String>,
    pub deep_model: Option<String>,
    pub plan_model: Option<String>,
    pub on_demand_model: Option<String>,
}

/// Errors loading, saving, or validating [`Config`].
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read/write config at {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("TOML parse error: {0}")]
    TomlDe(#[from] toml::de::Error),
    #[error("TOML serialize error: {0}")]
    TomlSer(#[from] toml::ser::Error),
    #[error("invalid configuration: {0}")]
    Validation(String),
}

/// Top-level `tabd` configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub backend_preset: BackendPreset,
    pub trigger_preset: TriggerPreset,
    pub local_only: bool,
    pub fast: Option<BackendConfig>,
    pub deep: Option<BackendConfig>,
    #[serde(default)]
    pub models: BTreeMap<String, BackendConfig>,
    #[serde(default)]
    pub routing: RoutingConfig,
    pub context: ContextConfig,
    pub filter: FilterConfig,
    pub plan: PlanConfig,
    pub security: SecurityConfig,
    pub protocol: ProtocolConfig,
    pub http_proxy: HttpProxyConfig,
    pub trace: TraceConfig,
    pub overrides: Vec<ScopedOverride>,
}

impl Default for Config {
    fn default() -> Self {
        Self::from_presets(BackendPreset::LocalSmall, TriggerPreset::Balanced)
    }
}

impl Config {
    /// Constructs a complete [`Config`] initialized for the given backend and trigger presets.
    pub fn from_presets(backend: BackendPreset, trigger: TriggerPreset) -> Self {
        let mut cfg = Self {
            backend_preset: backend,
            trigger_preset: trigger,
            local_only: matches!(backend, BackendPreset::LocalSmall),
            fast: None,
            deep: None,
            models: BTreeMap::new(),
            routing: RoutingConfig::default(),
            context: ContextConfig::default(),
            filter: FilterConfig::default(),
            plan: PlanConfig::default(),
            security: SecurityConfig::default(),
            protocol: ProtocolConfig::default(),
            http_proxy: HttpProxyConfig::default(),
            trace: TraceConfig::default(),
            overrides: Vec::new(),
        };
        cfg.apply_presets(backend, trigger);
        cfg
    }

    /// Applies `backend` and `trigger` presets to `self`, updating backend tier configs and `local_only`.
    pub fn apply_presets(&mut self, backend: BackendPreset, trigger: TriggerPreset) {
        self.backend_preset = backend;
        self.trigger_preset = trigger;

        match backend {
            BackendPreset::LocalSmall => {
                self.local_only = true;
                self.fast = Some(BackendConfig {
                    adapter: "ollama".to_owned(),
                    base_url: Some("http://127.0.0.1:11434".to_owned()),
                    api_key_env: None,
                    api_key_keychain: None,
                    api_key_command: None,
                    auth_scheme: None,
                    model: "qwen2.5-coder:3b".to_owned(),
                    format: PromptFormat::Zeta2_1,
                    fim_template: None,
                    capabilities: Some(BackendCapabilities::native_next_edit()),
                    context_tokens: Some(8192),
                    max_output_tokens: Some(160),
                    requests_per_hour: None,
                    tokens_per_day: None,
                    tools: None,
                    max_turns: None,
                    reasoning_effort: None,
                    pricing: None,
                });
                self.deep = None;
            }
            BackendPreset::HostedFast => {
                self.local_only = false;
                self.fast = Some(BackendConfig {
                    adapter: "openai-compatible".to_owned(),
                    base_url: Some("https://api.openai.com/v1".to_owned()),
                    api_key_env: Some("OPENAI_API_KEY".to_owned()),
                    api_key_keychain: None,
                    api_key_command: None,
                    auth_scheme: None,
                    model: "gpt-4.1-mini".to_owned(),
                    format: PromptFormat::WindowRewrite,
                    fim_template: None,
                    capabilities: Some(BackendCapabilities::chat_predicted()),
                    context_tokens: Some(32768),
                    max_output_tokens: Some(256),
                    requests_per_hour: Some(600),
                    tokens_per_day: Some(2_000_000),
                    tools: None,
                    max_turns: None,
                    reasoning_effort: None,
                    pricing: None,
                });
                self.deep = Some(BackendConfig {
                    adapter: "anthropic".to_owned(),
                    base_url: Some("https://api.anthropic.com".to_owned()),
                    api_key_env: Some("ANTHROPIC_API_KEY".to_owned()),
                    api_key_keychain: None,
                    api_key_command: None,
                    auth_scheme: None,
                    model: "claude-sonnet-4-5".to_owned(),
                    format: PromptFormat::MarkerChat,
                    fim_template: None,
                    capabilities: Some(BackendCapabilities::chat_cached(true)),
                    context_tokens: Some(65536),
                    max_output_tokens: Some(512),
                    requests_per_hour: Some(240),
                    tokens_per_day: Some(2_000_000),
                    tools: None,
                    max_turns: None,
                    reasoning_effort: None,
                    pricing: None,
                });
            }
            BackendPreset::Quality => {
                self.local_only = false;
                self.fast = Some(BackendConfig {
                    adapter: "openai-compatible".to_owned(),
                    base_url: Some("https://api.openai.com/v1".to_owned()),
                    api_key_env: Some("OPENAI_API_KEY".to_owned()),
                    api_key_keychain: None,
                    api_key_command: None,
                    auth_scheme: None,
                    model: "gpt-4.1".to_owned(),
                    format: PromptFormat::WindowRewrite,
                    fim_template: None,
                    capabilities: Some(BackendCapabilities::chat_predicted()),
                    context_tokens: Some(65536),
                    max_output_tokens: Some(512),
                    requests_per_hour: Some(600),
                    tokens_per_day: Some(3_000_000),
                    tools: None,
                    max_turns: None,
                    reasoning_effort: None,
                    pricing: None,
                });
                self.deep = Some(BackendConfig {
                    adapter: "anthropic".to_owned(),
                    base_url: Some("https://api.anthropic.com".to_owned()),
                    api_key_env: Some("ANTHROPIC_API_KEY".to_owned()),
                    api_key_keychain: None,
                    api_key_command: None,
                    auth_scheme: None,
                    model: "claude-sonnet-4-5".to_owned(),
                    format: PromptFormat::MarkerChat,
                    fim_template: None,
                    capabilities: Some(BackendCapabilities::chat_cached(true)),
                    context_tokens: Some(65536),
                    max_output_tokens: Some(1024),
                    requests_per_hour: Some(300),
                    tokens_per_day: Some(3_000_000),
                    tools: None,
                    max_turns: None,
                    reasoning_effort: None,
                    pricing: None,
                });
            }
        }
    }

    /// Parses a [`Config`] from a TOML string and validates it.
    pub fn from_toml_str(s: &str) -> Result<Self, ConfigError> {
        let cfg: Self = toml::from_str(s)?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Loads and validates a [`Config`] from a TOML file on disk.
    pub fn load_toml(path: &Path) -> Result<Self, ConfigError> {
        let raw = fs::read_to_string(path).map_err(|source| ConfigError::Io {
            path: path.display().to_string(),
            source,
        })?;
        Self::from_toml_str(&raw)
    }

    /// Serializes this [`Config`] to a pretty TOML string.
    pub fn to_toml_string(&self) -> Result<String, ConfigError> {
        Ok(toml::to_string_pretty(self)?)
    }

    /// Saves this [`Config`] as TOML to `path`, creating parent directories if needed.
    pub fn save_toml(&self, path: &Path) -> Result<(), ConfigError> {
        self.validate()?;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|source| ConfigError::Io {
                    path: parent.display().to_string(),
                    source,
                })?;
            }
        }
        let body = self.to_toml_string()?;
        fs::write(path, body).map_err(|source| ConfigError::Io {
            path: path.display().to_string(),
            source,
        })?;
        Ok(())
    }

    /// Generates default TOML text for the given presets.
    pub fn default_config_toml(
        backend: BackendPreset,
        trigger: TriggerPreset,
    ) -> Result<String, ConfigError> {
        Self::from_presets(backend, trigger).to_toml_string()
    }

    /// Validates configuration invariants (including `local_only` loopback URL enforcement).
    pub fn validate(&self) -> Result<(), ConfigError> {
        if !(0.0..=1.0).contains(&self.filter.cost_ratio) || self.filter.cost_ratio.is_nan() {
            return Err(ConfigError::Validation(format!(
                "filter.cost_ratio ({}) must be in [0.0, 1.0]",
                self.filter.cost_ratio
            )));
        }

        for (tier, backend) in [("fast", &self.fast), ("deep", &self.deep)] {
            if let Some(b) = backend {
                validate_backend_credentials(tier, b)?;
            }
        }
        for (name, b) in &self.models {
            validate_backend_credentials(&format!("models.{name}"), b)?;
        }

        if self.local_only {
            for (tier, backend) in [("fast", &self.fast), ("deep", &self.deep)] {
                if let Some(b) = backend {
                    validate_backend_local_only(tier, b)?;
                }
            }
            for (name, b) in &self.models {
                validate_backend_local_only(&format!("models.{name}"), b)?;
            }
        }

        for (role, target) in [
            ("fast", &self.routing.fast),
            ("deep", &self.routing.deep),
            ("plan", &self.routing.plan),
            ("on_demand", &self.routing.on_demand),
            ("speculative", &self.routing.speculative),
            ("fim", &self.routing.fim),
        ] {
            if let Some(name) = target {
                if !self.models.contains_key(name) {
                    return Err(ConfigError::Validation(format!(
                        "routing.{role} references unknown model profile '{name}'"
                    )));
                }
            }
        }

        for (idx, ov) in self.overrides.iter().enumerate() {
            if let Some(pat) = &ov.path_glob {
                Glob::new(pat).map_err(|e| {
                    ConfigError::Validation(format!(
                        "overrides[{idx}].path_glob '{pat}' is invalid: {e}"
                    ))
                })?;
            }
            if let Some(cr) = ov.cost_ratio {
                if !(0.0..=1.0).contains(&cr) || cr.is_nan() {
                    return Err(ConfigError::Validation(format!(
                        "overrides[{idx}].cost_ratio ({cr}) must be in [0.0, 1.0]"
                    )));
                }
            }
            for (field, target) in [
                ("fast_model", &ov.fast_model),
                ("deep_model", &ov.deep_model),
                ("plan_model", &ov.plan_model),
                ("on_demand_model", &ov.on_demand_model),
            ] {
                if let Some(name) = target {
                    if !self.models.contains_key(name) {
                        return Err(ConfigError::Validation(format!(
                            "overrides[{idx}].{field} references unknown model profile '{name}'"
                        )));
                    }
                }
            }
        }

        Ok(())
    }

    /// Resolves effective per-file settings by layering matching [`ScopedOverride`] entries in order.
    pub fn resolve_for(&self, language_id: &str, path: Option<&Path>) -> EffectiveConfig {
        let mut eff = EffectiveConfig {
            enabled: true,
            trigger_preset: self.trigger_preset,
            window_lines_above: self.context.window_lines_above,
            window_lines_below: self.context.window_lines_below,
            history_max_tokens: self.context.history_max_tokens,
            retrieval_max_tokens: self.context.retrieval_max_tokens,
            cost_ratio: self.filter.cost_ratio,
            plan_enabled: self.plan.enabled,
            fast_model: self.routing.fast.clone(),
            deep_model: self.routing.deep.clone(),
            plan_model: self.routing.plan.clone(),
            on_demand_model: self.routing.on_demand.clone(),
        };

        for ov in &self.overrides {
            if !override_matches(ov, language_id, path) {
                continue;
            }
            if let Some(enabled) = ov.enabled {
                eff.enabled = enabled;
            }
            if let Some(tp) = ov.trigger_preset {
                eff.trigger_preset = tp;
            }
            if let Some(above) = ov.window_lines_above {
                eff.window_lines_above = above;
            }
            if let Some(below) = ov.window_lines_below {
                eff.window_lines_below = below;
            }
            if let Some(hist) = ov.history_max_tokens {
                eff.history_max_tokens = hist;
            }
            if let Some(ret) = ov.retrieval_max_tokens {
                eff.retrieval_max_tokens = ret;
            }
            if let Some(cr) = ov.cost_ratio {
                eff.cost_ratio = cr;
            }
            if let Some(pe) = ov.plan_enabled {
                eff.plan_enabled = pe;
            }
            if let Some(m) = &ov.fast_model {
                eff.fast_model = Some(m.clone());
            }
            if let Some(m) = &ov.deep_model {
                eff.deep_model = Some(m.clone());
            }
            if let Some(m) = &ov.plan_model {
                eff.plan_model = Some(m.clone());
            }
            if let Some(m) = &ov.on_demand_model {
                eff.on_demand_model = Some(m.clone());
            }
        }

        eff
    }

    /// Resolves the named `[models.<name>]` profile key for `role` (`fast`, `deep`, `plan`,
    /// `on_demand`, `speculative`, `fim`), taking matching [`ScopedOverride`]s and `[routing]`
    /// into account. Returns `None` when falling back to legacy `[fast]`/`[deep]`.
    pub fn resolve_profile_name<'a>(
        &'a self,
        role: &str,
        language: Option<&str>,
        path: Option<&Path>,
    ) -> Option<&'a str> {
        let name = match role {
            "fast" => self
                .resolve_override_model(language, path, |ov| ov.fast_model.as_deref())
                .or(self.routing.fast.as_deref()),
            "deep" => self
                .resolve_override_model(language, path, |ov| ov.deep_model.as_deref())
                .or(self.routing.deep.as_deref()),
            "speculative" => self
                .routing
                .speculative
                .as_deref()
                .or_else(|| self.resolve_profile_name("fast", language, path)),
            "fim" => self
                .routing
                .fim
                .as_deref()
                .or_else(|| self.resolve_profile_name("fast", language, path)),
            "plan" => self
                .resolve_override_model(language, path, |ov| ov.plan_model.as_deref())
                .or(self.routing.plan.as_deref())
                .or_else(|| self.resolve_profile_name("deep", language, path)),
            "on_demand" | "on-demand" => self
                .resolve_override_model(language, path, |ov| ov.on_demand_model.as_deref())
                .or(self.routing.on_demand.as_deref())
                .or_else(|| self.resolve_profile_name("deep", language, path)),
            _ => None,
        };
        name.filter(|n| self.models.contains_key(*n))
    }

    /// Resolves the effective [`BackendConfig`] for `role` (`fast`, `deep`, `plan`, `on_demand`,
    /// `speculative`, `fim`), checking per-language/path overrides -> `[routing.<role>]` ->
    /// `[models.<name>]` -> fallback `deep` (for `plan`/`on_demand`) or `fast` (for
    /// `fast`/`speculative`/`fim`).
    pub fn resolve_backend<'a>(
        &'a self,
        role: &str,
        language: Option<&str>,
        path: Option<&Path>,
    ) -> Option<&'a BackendConfig> {
        if let Some(name) = self.resolve_profile_name(role, language, path) {
            if let Some(cfg) = self.models.get(name) {
                return Some(cfg);
            }
        }
        match role {
            "fast" | "speculative" | "fim" => self.fast.as_ref(),
            "deep" | "plan" | "on_demand" | "on-demand" => self.deep.as_ref(),
            _ => None,
        }
    }

    fn resolve_override_model<'a>(
        &'a self,
        language: Option<&str>,
        path: Option<&Path>,
        picker: impl Fn(&'a ScopedOverride) -> Option<&'a str>,
    ) -> Option<&'a str> {
        let lang = language.unwrap_or("");
        let mut chosen = None;
        for ov in &self.overrides {
            if override_matches(ov, lang, path) {
                if let Some(name) = picker(ov) {
                    chosen = Some(name);
                }
            }
        }
        chosen
    }

    /// Returns the default XDG config file path (`$XDG_CONFIG_HOME/tabd/config.toml`).
    pub fn default_path() -> Option<PathBuf> {
        dirs::config_dir().map(|d| d.join("tabd").join("config.toml"))
    }
}

fn validate_backend_credentials(label: &str, b: &BackendConfig) -> Result<(), ConfigError> {
    if let Some(cmd) = &b.api_key_command {
        if cmd.is_empty() || cmd[0].trim().is_empty() {
            return Err(ConfigError::Validation(format!(
                "{label}.api_key_command must be a non-empty command vector with a non-empty executable"
            )));
        }
    }
    if let Some(account) = &b.api_key_keychain {
        if account.trim().is_empty() {
            return Err(ConfigError::Validation(format!(
                "{label}.api_key_keychain must not be empty"
            )));
        }
    }
    Ok(())
}

fn validate_backend_local_only(label: &str, b: &BackendConfig) -> Result<(), ConfigError> {
    if let Some(url) = &b.base_url {
        validate_local_only_url(url).map_err(|e| {
            ConfigError::Validation(format!("{label}.base_url rejected: {e}"))
        })?;
    } else if !matches!(b.adapter.as_str(), "mock" | "ollama" | "llamacpp-infill") {
        return Err(ConfigError::Validation(format!(
            "local_only=true forbids hosted adapter '{}' on '{label}' without loopback base_url",
            b.adapter
        )));
    }
    Ok(())
}

fn override_matches(ov: &ScopedOverride, language_id: &str, path: Option<&Path>) -> bool {
    if let Some(lang) = &ov.language {
        if !language_id.eq_ignore_ascii_case(lang) {
            return false;
        }
    }

    if let Some(pat) = &ov.path_glob {
        let Some(p) = path else {
            return false;
        };
        let Ok(glob) = Glob::new(pat) else {
            return false;
        };
        let matcher = glob.compile_matcher();
        let norm = p.to_string_lossy().replace('\\', "/");
        let file_name = p.file_name().and_then(|s| s.to_str()).unwrap_or_default();
        let matched = matcher.is_match(&norm)
            || (!file_name.is_empty() && matcher.is_match(file_name))
            || (!pat.starts_with("**/")
                && Glob::new(&format!("**/{}", pat.trim_start_matches("./")))
                    .map(|g| g.compile_matcher().is_match(&norm))
                    .unwrap_or(false));
        if !matched {
            return false;
        }
    }

    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toml_roundtrip_and_presets() {
        for backend in [
            BackendPreset::LocalSmall,
            BackendPreset::HostedFast,
            BackendPreset::Quality,
        ] {
            for trigger in [
                TriggerPreset::Eager,
                TriggerPreset::Balanced,
                TriggerPreset::Frugal,
            ] {
                let cfg = Config::from_presets(backend, trigger);
                cfg.validate().unwrap();
                let toml_str = cfg.to_toml_string().unwrap();
                let parsed = Config::from_toml_str(&toml_str).unwrap();
                assert_eq!(cfg, parsed);
            }
        }

        let dir = std::env::temp_dir().join(format!("tabd_cfg_test_{}", std::process::id()));
        let path = dir.join("config.toml");
        let cfg = Config::from_presets(BackendPreset::HostedFast, TriggerPreset::Frugal);
        cfg.save_toml(&path).unwrap();
        let loaded = Config::load_toml(&path).unwrap();
        assert_eq!(cfg, loaded);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_only_rejects_hosted_url_in_config() {
        let mut cfg = Config::from_presets(BackendPreset::LocalSmall, TriggerPreset::Balanced);
        cfg.fast.as_mut().unwrap().base_url = Some("https://api.openai.com/v1".to_owned());
        assert!(matches!(cfg.validate(), Err(ConfigError::Validation(_))));
    }

    #[test]
    fn language_and_path_overrides_resolve_in_order() {
        let toml_str = r#"
            backend_preset = "local-small"
            trigger_preset = "balanced"
            local_only = true

            [[overrides]]
            language = "markdown"
            trigger_preset = "frugal"
            plan_enabled = false
            cost_ratio = 0.40

            [[overrides]]
            path_glob = "**/tests/*.rs"
            window_lines_above = 12
            window_lines_below = 20

            [[overrides]]
            language = "rust"
            path_glob = "generated/**"
            enabled = false
        "#;

        let cfg = Config::from_toml_str(toml_str).unwrap();

        let md = cfg.resolve_for("markdown", Some(Path::new("docs/README.md")));
        assert!(md.enabled);
        assert_eq!(md.trigger_preset, TriggerPreset::Frugal);
        assert!(!md.plan_enabled);
        assert!((md.cost_ratio - 0.40).abs() < 1e-6);

        let rs_test = cfg.resolve_for("rust", Some(Path::new("/repo/crates/foo/tests/basic.rs")));
        assert!(rs_test.enabled);
        assert_eq!(rs_test.trigger_preset, TriggerPreset::Balanced);
        assert_eq!(rs_test.window_lines_above, 12);
        assert_eq!(rs_test.window_lines_below, 20);

        let rs_gen = cfg.resolve_for("rust", Some(Path::new("generated/schema.rs")));
        assert!(!rs_gen.enabled);
    }

    #[test]
    fn protocol_methods_are_configurable_via_toml() {
        let toml_str = r#"
            [protocol.methods]
            suggest = "custom/suggest"
            notify_suggestion = "custom/suggestion"
        "#;
        let cfg = Config::from_toml_str(toml_str).unwrap();
        assert_eq!(cfg.protocol.methods.suggest, "custom/suggest");
        assert_eq!(cfg.protocol.methods.notify_suggestion, "custom/suggestion");
        assert_eq!(cfg.protocol.methods.context, "tabd/context");
    }

    #[test]
    fn validation_catches_bad_cost_ratio_and_bad_glob() {
        let mut cfg = Config::default();
        cfg.filter.cost_ratio = 1.5;
        assert!(matches!(cfg.validate(), Err(ConfigError::Validation(_))));

        let mut cfg2 = Config::default();
        cfg2.overrides.push(ScopedOverride {
            path_glob: Some("[unclosed".into()),
            ..Default::default()
        });
        assert!(matches!(cfg2.validate(), Err(ConfigError::Validation(_))));
    }

    #[test]
    fn named_models_routing_reasoning_effort_and_overrides() {
        let toml_str = r#"
            backend_preset = "hosted-fast"
            trigger_preset = "balanced"
            local_only = false

            [models.haiku_low]
            adapter = "anthropic"
            model = "claude-haiku-5-5"
            format = "marker-chat"
            reasoning_effort = "low"
            context_tokens = 100000
            api_key_env = "ANTHROPIC_API_KEY"

            [models.haiku_high]
            adapter = "anthropic"
            model = "claude-haiku-5-5"
            format = "marker-chat"
            reasoning_effort = "high"
            context_tokens = 100000
            api_key_env = "ANTHROPIC_API_KEY"

            [models.local_fast]
            adapter = "ollama"
            model = "qwen2.5-coder:1.5b"
            format = "fim"
            base_url = "http://127.0.0.1:11434"

            [routing]
            fast = "haiku_low"
            speculative = "haiku_low"
            deep = "haiku_high"
            plan = "haiku_high"
            on_demand = "haiku_high"
            fim = "local_fast"

            [[overrides]]
            language = "markdown"
            fast_model = "local_fast"
            plan_enabled = false
        "#;

        let cfg = Config::from_toml_str(toml_str).unwrap();
        assert_eq!(cfg.models.len(), 3);
        assert_eq!(
            cfg.models["haiku_low"].reasoning_effort,
            Some(ReasoningEffort::Low)
        );
        assert_eq!(cfg.models["haiku_low"].context_tokens, Some(100_000));
        assert_eq!(
            cfg.models["haiku_high"].reasoning_effort,
            Some(ReasoningEffort::High)
        );

        let fast_rs = cfg
            .resolve_backend("fast", Some("rust"), Some(Path::new("src/main.rs")))
            .unwrap();
        assert_eq!(fast_rs.model, "claude-haiku-5-5");
        assert_eq!(fast_rs.reasoning_effort, Some(ReasoningEffort::Low));
        assert_eq!(fast_rs.context_tokens, Some(100_000));

        let fast_md = cfg
            .resolve_backend("fast", Some("markdown"), Some(Path::new("README.md")))
            .unwrap();
        assert_eq!(fast_md.model, "qwen2.5-coder:1.5b");
        assert_eq!(fast_md.format, PromptFormat::Fim);

        let plan_rs = cfg
            .resolve_backend("plan", Some("rust"), Some(Path::new("src/main.rs")))
            .unwrap();
        assert_eq!(plan_rs.reasoning_effort, Some(ReasoningEffort::High));

        let on_demand_rs = cfg
            .resolve_backend("on_demand", Some("rust"), None)
            .unwrap();
        assert_eq!(on_demand_rs.reasoning_effort, Some(ReasoningEffort::High));

        let fim_rs = cfg.resolve_backend("fim", Some("rust"), None).unwrap();
        assert_eq!(fim_rs.model, "qwen2.5-coder:1.5b");

        let eff_md = cfg.resolve_for("markdown", Some(Path::new("README.md")));
        assert_eq!(eff_md.fast_model.as_deref(), Some("local_fast"));
        assert!(!eff_md.plan_enabled);

        // Example TOML file in repo root must parse and validate cleanly.
        let example_path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/tabd.claude-haiku.toml");
        let example_cfg = Config::load_toml(&example_path).unwrap();
        assert_eq!(example_cfg.routing.fast.as_deref(), Some("haiku_low"));
        assert_eq!(example_cfg.routing.plan.as_deref(), Some("haiku_high"));
    }

    #[test]
    fn validation_rejects_missing_model_profile_and_local_only_in_models() {
        let missing_routing = r#"
            local_only = true
            [models.local_fast]
            adapter = "ollama"
            model = "qwen2.5-coder:1.5b"
            format = "fim"
            base_url = "http://127.0.0.1:11434"

            [routing]
            fast = "nonexistent"
        "#;
        assert!(matches!(
            Config::from_toml_str(missing_routing),
            Err(ConfigError::Validation(_))
        ));

        let missing_override = r#"
            local_only = true
            [models.local_fast]
            adapter = "ollama"
            model = "qwen2.5-coder:1.5b"
            format = "fim"
            base_url = "http://127.0.0.1:11434"

            [[overrides]]
            language = "rust"
            on_demand_model = "missing_profile"
        "#;
        assert!(matches!(
            Config::from_toml_str(missing_override),
            Err(ConfigError::Validation(_))
        ));

        let hosted_under_local_only = r#"
            local_only = true
            [models.haiku_low]
            adapter = "anthropic"
            model = "claude-haiku-5-5"
            format = "marker-chat"
            reasoning_effort = "low"
            context_tokens = 100000
        "#;
        assert!(matches!(
            Config::from_toml_str(hosted_under_local_only),
            Err(ConfigError::Validation(_))
        ));
    }

    #[test]
    fn resolve_backend_falls_back_to_legacy_fast_and_deep() {
        let cfg = Config::from_presets(BackendPreset::HostedFast, TriggerPreset::Balanced);
        let fast = cfg.resolve_backend("fast", Some("rust"), None).unwrap();
        assert_eq!(fast.model, "gpt-4.1-mini");
        let spec = cfg
            .resolve_backend("speculative", Some("rust"), None)
            .unwrap();
        assert_eq!(spec.model, "gpt-4.1-mini");
        let plan = cfg.resolve_backend("plan", Some("rust"), None).unwrap();
        assert_eq!(plan.model, "claude-sonnet-4-5");
        let od = cfg
            .resolve_backend("on_demand", Some("rust"), None)
            .unwrap();
        assert_eq!(od.model, "claude-sonnet-4-5");
    }

    #[test]
    fn credential_fields_roundtrip_and_validate() {
        let toml_str = r#"
            local_only = false

            [models.haiku_cmd]
            adapter = "anthropic"
            model = "claude-haiku-5-5"
            format = "marker-chat"
            api_key_command = ["ant", "auth", "print-credentials", "--access-token"]
            auth_scheme = "bearer"

            [models.haiku_kc]
            adapter = "anthropic"
            model = "claude-haiku-5-5"
            format = "marker-chat"
            api_key_keychain = "anthropic"
            auth_scheme = "x-api-key"
        "#;

        let cfg = Config::from_toml_str(toml_str).unwrap();
        assert_eq!(
            cfg.models["haiku_cmd"].api_key_command.as_deref(),
            Some(
                [
                    "ant".to_owned(),
                    "auth".to_owned(),
                    "print-credentials".to_owned(),
                    "--access-token".to_owned(),
                ]
                .as_slice()
            )
        );
        assert_eq!(cfg.models["haiku_cmd"].auth_scheme, Some(AuthScheme::Bearer));
        assert_eq!(
            cfg.models["haiku_kc"].api_key_keychain.as_deref(),
            Some("anthropic")
        );
        assert_eq!(cfg.models["haiku_kc"].auth_scheme, Some(AuthScheme::XApiKey));

        let serialized = cfg.to_toml_string().unwrap();
        let reparsed = Config::from_toml_str(&serialized).unwrap();
        assert_eq!(cfg, reparsed);

        let empty_cmd = r#"
            local_only = false
            [models.bad]
            adapter = "anthropic"
            model = "claude-haiku-5-5"
            format = "marker-chat"
            api_key_command = []
        "#;
        assert!(matches!(
            Config::from_toml_str(empty_cmd),
            Err(ConfigError::Validation(_))
        ));

        let blank_exe = r#"
            local_only = false
            [fast]
            adapter = "anthropic"
            model = "claude-haiku-5-5"
            format = "marker-chat"
            api_key_command = ["   ", "--flag"]
        "#;
        assert!(matches!(
            Config::from_toml_str(blank_exe),
            Err(ConfigError::Validation(_))
        ));
    }

    #[test]
    fn pricing_config_defaults_and_compute_cost() {
        let local = PricingConfig::default_for_model("claude-haiku-5-5", true);
        assert_eq!(local, PricingConfig::default());
        let local_cost = local.compute_cost(&TokenUsage {
            input_tokens: 1_000_000,
            cached_input_tokens: 500_000,
            cache_write_tokens: 200_000,
            output_tokens: 100_000,
            ..Default::default()
        });
        assert_eq!(local_cost.total_usd, 0.0);
        assert_eq!(local_cost.cache_savings_usd, 0.0);

        let haiku = PricingConfig::default_for_model("claude-haiku-5-5", false);
        assert_eq!(haiku.input_per_million_usd, 1.00);
        assert_eq!(haiku.cached_input_per_million_usd, 0.10);
        assert_eq!(haiku.cache_write_per_million_usd, 1.25);
        assert_eq!(haiku.output_per_million_usd, 5.00);

        // 1M total input = 200k uncached + 600k cached_read + 200k cache_write; 100k output
        let breakdown = haiku.compute_cost(&TokenUsage {
            input_tokens: 1_000_000,
            cached_input_tokens: 600_000,
            cache_write_tokens: 200_000,
            output_tokens: 100_000,
            ..Default::default()
        });
        assert!((breakdown.input_usd - 0.20).abs() < 1e-12);
        assert!((breakdown.cached_input_usd - 0.06).abs() < 1e-12);
        assert!((breakdown.cache_write_usd - 0.25).abs() < 1e-12);
        assert!((breakdown.output_usd - 0.50).abs() < 1e-12);
        assert!((breakdown.total_usd - 1.01).abs() < 1e-12);
        assert!((breakdown.cache_savings_usd - 0.54).abs() < 1e-12);

        let sonnet = PricingConfig::default_for_model("claude-sonnet-4-5", false);
        assert_eq!(sonnet.input_per_million_usd, 3.00);
        assert_eq!(sonnet.output_per_million_usd, 15.00);

        let opus = PricingConfig::default_for_model("claude-opus-4-1", false);
        assert_eq!(opus.input_per_million_usd, 15.00);
        assert_eq!(opus.output_per_million_usd, 75.00);

        let gpt_mini = PricingConfig::default_for_model("gpt-4.1-mini", false);
        assert_eq!(gpt_mini.input_per_million_usd, 0.40);
        assert_eq!(gpt_mini.output_per_million_usd, 1.60);

        let gpt = PricingConfig::default_for_model("gpt-4.1", false);
        assert_eq!(gpt.input_per_million_usd, 2.00);
        assert_eq!(gpt.output_per_million_usd, 8.00);

        let codestral = PricingConfig::default_for_model("codestral-latest", false);
        assert_eq!(codestral.input_per_million_usd, 0.30);
        assert_eq!(codestral.output_per_million_usd, 0.90);

        let deepseek = PricingConfig::default_for_model("deepseek-coder", false);
        assert_eq!(deepseek.input_per_million_usd, 0.27);
        assert_eq!(deepseek.output_per_million_usd, 1.10);

        let unknown = PricingConfig::default_for_model("custom-unknown", false);
        assert_eq!(unknown, PricingConfig::default());
    }

    #[test]
    fn pricing_config_toml_override_parses() {
        let toml_str = r#"
            local_only = false

            [models.haiku_low]
            adapter = "anthropic"
            model = "claude-haiku-5-5"
            format = "marker-chat"

            [models.haiku_low.pricing]
            input_per_million_usd = 0.80
            cached_input_per_million_usd = 0.08
            cache_write_per_million_usd = 1.00
            output_per_million_usd = 4.00
        "#;
        let cfg = Config::from_toml_str(toml_str).unwrap();
        let pricing = cfg.models["haiku_low"].pricing.as_ref().unwrap();
        assert_eq!(pricing.input_per_million_usd, 0.80);
        assert_eq!(pricing.cached_input_per_million_usd, 0.08);
        assert_eq!(pricing.cache_write_per_million_usd, 1.00);
        assert_eq!(pricing.output_per_million_usd, 4.00);
    }
}

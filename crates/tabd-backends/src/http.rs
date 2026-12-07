//! Shared HTTP client, endpoint joining, credential resolution, and OpenAI usage parsing helpers.

use std::fmt;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::Value;
use tabd_core::{AuthScheme, BackendConfig, FinishReason, TokenUsage};

use crate::adapter::{BackendError, ChatMessage, PromptPayload, StreamEvent};
use crate::sse::{SseFrame, SseMapper};

const CREDENTIAL_CACHE_TTL: Duration = Duration::from_secs(60);
const KEYCHAIN_SERVICE: &str = "tabd";

/// Builds a shared `reqwest::Client` configured for streaming requests.
pub(crate) fn build_http_client() -> Result<reqwest::Client, BackendError> {
    Ok(reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .build()?)
}

/// Joins `base_url` with `path` using a single `/` separator.
pub(crate) fn join_endpoint(base_url: &str, path: &str) -> String {
    let base = base_url.trim_end_matches('/');
    let suffix = path.trim_start_matches('/');
    format!("{base}/{suffix}")
}

/// Joins `base_url` with `/v1/{path}`, avoiding duplicate `/v1` segments when
/// `base_url` already ends with `/v1`.
pub(crate) fn join_v1_endpoint(base_url: &str, path_after_v1: &str) -> String {
    let base = base_url.trim_end_matches('/');
    let suffix = path_after_v1.trim_start_matches('/');
    if base.ends_with("/v1") {
        format!("{base}/{suffix}")
    } else {
        format!("{base}/v1/{suffix}")
    }
}

#[derive(Clone)]
struct CachedCredential {
    value: String,
    fetched_at: Instant,
}

/// Resolves backend API credentials in priority order:
/// 1. `api_key_command` (direct subprocess without shell interpolation, cached 60s)
/// 2. `api_key_keychain` (macOS `/usr/bin/security` / Linux `secret-tool`, cached 60s)
/// 3. `api_key_env` (or optional provider default env var)
///
/// Resolved credential values are never formatted into `Debug` output or error messages.
pub(crate) struct CredentialResolver {
    api_key_command: Option<Vec<String>>,
    api_key_keychain: Option<String>,
    api_key_env: Option<String>,
    default_env: Option<&'static str>,
    auth_scheme: Option<AuthScheme>,
    cache: Mutex<Option<CachedCredential>>,
}

impl fmt::Debug for CredentialResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let cached = self
            .cache
            .lock()
            .map(|g| g.is_some())
            .unwrap_or(false);
        f.debug_struct("CredentialResolver")
            .field("has_command", &self.api_key_command.is_some())
            .field("api_key_keychain", &self.api_key_keychain)
            .field("api_key_env", &self.api_key_env)
            .field("default_env", &self.default_env)
            .field("auth_scheme", &self.auth_scheme)
            .field("has_cached_token", &cached)
            .finish()
    }
}

impl CredentialResolver {
    /// Builds a [`CredentialResolver`] from a [`BackendConfig`] and optional provider default env var.
    pub(crate) fn from_config(cfg: &BackendConfig, default_env: Option<&'static str>) -> Self {
        Self {
            api_key_command: cfg.api_key_command.clone(),
            api_key_keychain: cfg.api_key_keychain.clone(),
            api_key_env: cfg.api_key_env.clone(),
            default_env,
            auth_scheme: cfg.auth_scheme,
            cache: Mutex::new(None),
        }
    }

    /// Clears any cached subprocess/keychain credential so the next resolution refreshes it.
    pub(crate) fn invalidate_cache(&self) {
        if let Ok(mut guard) = self.cache.lock() {
            *guard = None;
        }
    }

    /// Resolves the raw API token/key if configured (or available via `default_env`).
    pub(crate) fn resolve_token(&self) -> Result<Option<String>, BackendError> {
        if let Some(cmd) = &self.api_key_command {
            return self.resolve_cached(|| run_credential_command(cmd)).map(Some);
        }

        if let Some(account) = &self.api_key_keychain {
            return self
                .resolve_cached(|| lookup_keychain_secret(account))
                .map(Some);
        }

        if let Some(env_name) = self
            .api_key_env
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return match std::env::var(env_name) {
                Ok(val) if !val.trim().is_empty() => Ok(Some(val.trim().to_owned())),
                _ => Err(BackendError::MissingApiKey {
                    env: env_name.to_owned(),
                }),
            };
        }

        if let Some(default_env) = self.default_env {
            if let Ok(val) = std::env::var(default_env) {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    return Ok(Some(trimmed.to_owned()));
                }
            }
        }

        Ok(None)
    }

    /// Resolves the HTTP header `(name, value)` according to `auth_scheme` and `default_scheme`.
    ///
    /// When `auth_scheme` is `None` and `api_key_command` is configured, defaults to
    /// `Authorization: Bearer <token>` (even for providers whose default scheme is `x-api-key`).
    pub(crate) fn resolved_auth_header(
        &self,
        default_scheme: AuthScheme,
    ) -> Result<Option<(&'static str, String)>, BackendError> {
        let Some(token) = self.resolve_token()? else {
            return Ok(None);
        };
        let scheme = match self.auth_scheme {
            Some(explicit) => explicit,
            None if self.api_key_command.is_some() => AuthScheme::Bearer,
            None => default_scheme,
        };
        let header = match scheme {
            AuthScheme::Bearer => ("Authorization", format!("Bearer {token}")),
            AuthScheme::XApiKey => ("x-api-key", token),
        };
        Ok(Some(header))
    }

    /// Applies the resolved authentication header (if any) to `req`.
    pub(crate) fn apply_auth(
        &self,
        req: reqwest::RequestBuilder,
        default_scheme: AuthScheme,
    ) -> Result<reqwest::RequestBuilder, BackendError> {
        if let Some((name, value)) = self.resolved_auth_header(default_scheme)? {
            Ok(req.header(name, value))
        } else {
            Ok(req)
        }
    }

    fn resolve_cached(
        &self,
        fetch: impl FnOnce() -> Result<String, BackendError>,
    ) -> Result<String, BackendError> {
        if let Ok(guard) = self.cache.lock() {
            if let Some(entry) = guard.as_ref() {
                if entry.fetched_at.elapsed() < CREDENTIAL_CACHE_TTL {
                    return Ok(entry.value.clone());
                }
            }
        }
        let fresh = fetch()?;
        if let Ok(mut guard) = self.cache.lock() {
            *guard = Some(CachedCredential {
                value: fresh.clone(),
                fetched_at: Instant::now(),
            });
        }
        Ok(fresh)
    }
}

fn run_credential_command(cmd: &[String]) -> Result<String, BackendError> {
    let Some(exe) = cmd
        .first()
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Err(BackendError::Config(
            "api_key_command must be a non-empty command vector".to_owned(),
        ));
    };

    let output = Command::new(exe)
        .args(&cmd[1..])
        .stdin(Stdio::null())
        .output()
        .map_err(|err| {
            BackendError::Subprocess(format!("failed to execute api_key_command '{exe}': {err}"))
        })?;
    if !output.status.success() {
        return Err(BackendError::Subprocess(format!(
            "api_key_command '{exe}' exited with status {}",
            output.status
        )));
    }
    let stdout = String::from_utf8(output.stdout).map_err(|_| {
        BackendError::Subprocess(format!(
            "api_key_command '{exe}' produced non-UTF-8 output"
        ))
    })?;
    let token = stdout.trim().to_owned();
    if token.is_empty() {
        return Err(BackendError::Subprocess(format!(
            "api_key_command '{exe}' returned empty output"
        )));
    }
    Ok(token)
}

fn lookup_keychain_secret(account: &str) -> Result<String, BackendError> {
    let account = account.trim();
    if account.is_empty() {
        return Err(BackendError::Config(
            "api_key_keychain account name must not be empty".to_owned(),
        ));
    }

    #[cfg(target_os = "macos")]
    let output = Command::new("/usr/bin/security")
        .args([
            "find-generic-password",
            "-s",
            KEYCHAIN_SERVICE,
            "-a",
            account,
            "-w",
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|err| {
            BackendError::Subprocess(format!(
                "failed to invoke /usr/bin/security for keychain account '{account}': {err}"
            ))
        })?;

    #[cfg(target_os = "linux")]
    let output = Command::new("secret-tool")
        .args(["lookup", "service", KEYCHAIN_SERVICE, "account", account])
        .stdin(Stdio::null())
        .output()
        .map_err(|err| {
            BackendError::Subprocess(format!(
                "failed to invoke secret-tool for keychain account '{account}': {err}"
            ))
        })?;

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    return Err(BackendError::Config(
        "api_key_keychain is only supported on macOS and Linux".to_owned(),
    ));

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        if !output.status.success() {
            return Err(BackendError::Subprocess(format!(
                "OS keychain lookup failed for service '{KEYCHAIN_SERVICE}', account '{account}' (exit {})",
                output.status
            )));
        }
        let stdout = String::from_utf8(output.stdout).map_err(|_| {
            BackendError::Subprocess(format!(
                "OS keychain entry for account '{account}' is not valid UTF-8"
            ))
        })?;
        let secret = stdout.trim().to_owned();
        if secret.is_empty() {
            return Err(BackendError::Subprocess(format!(
                "OS keychain entry for service '{KEYCHAIN_SERVICE}', account '{account}' is empty"
            )));
        }
        Ok(secret)
    }
}

/// Ensures an HTTP response has a 2xx status code, reading the error body otherwise.
pub(crate) async fn ensure_success(resp: reqwest::Response) -> Result<reqwest::Response, BackendError> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    let body = resp.text().await.unwrap_or_default();
    Err(BackendError::HttpStatus {
        status: status.as_u16(),
        body,
    })
}

/// Flattens a `RawText` or `Chat` payload into a raw prompt string and stop list.
pub(crate) fn payload_to_raw_text(payload: &PromptPayload) -> Result<(String, Vec<String>), BackendError> {
    match payload {
        PromptPayload::RawText { prompt, stop } => Ok((prompt.clone(), stop.clone())),
        PromptPayload::Chat { messages, stop, .. } => {
            let joined = messages
                .iter()
                .map(|m| m.content.as_str())
                .collect::<Vec<_>>()
                .join("\n\n");
            Ok((joined, stop.clone()))
        }
        PromptPayload::Fim { .. } => Err(BackendError::InvalidPayload(
            "FIM payload is not supported by non-FIM endpoint".to_owned(),
        )),
    }
}

/// Normalized chat fields extracted from [`PromptPayload::Chat`] or [`PromptPayload::RawText`].
pub(crate) struct ExtractedChatPayload {
    pub messages: Vec<ChatMessage>,
    pub predicted_output: Option<String>,
    pub stop: Vec<String>,
    pub session_id: String,
}

/// Extracts [`ExtractedChatPayload`] from `Chat` or `RawText`.
pub(crate) fn payload_to_chat(
    payload: &PromptPayload,
    fallback_session_id: &str,
) -> Result<ExtractedChatPayload, BackendError> {
    match payload {
        PromptPayload::Chat {
            messages,
            predicted_output,
            stop,
            session_id,
        } => {
            let sid = if session_id.is_empty() {
                fallback_session_id.to_owned()
            } else {
                session_id.clone()
            };
            Ok(ExtractedChatPayload {
                messages: messages.clone(),
                predicted_output: predicted_output.clone(),
                stop: stop.clone(),
                session_id: sid,
            })
        }
        PromptPayload::RawText { prompt, stop } => Ok(ExtractedChatPayload {
            messages: vec![ChatMessage::user(prompt.clone())],
            predicted_output: None,
            stop: stop.clone(),
            session_id: fallback_session_id.to_owned(),
        }),
        PromptPayload::Fim { .. } => Err(BackendError::InvalidPayload(
            "FIM payload is not supported by chat endpoint".to_owned(),
        )),
    }
}

/// Maps OpenAI-style `finish_reason` strings into [`FinishReason`].
pub(crate) fn parse_openai_finish_reason(raw: Option<&str>) -> Option<FinishReason> {
    match raw? {
        "stop" | "end_turn" | "stop_sequence" => Some(FinishReason::Stop),
        "length" | "max_tokens" => Some(FinishReason::Length),
        "cancelled" | "canceled" => Some(FinishReason::Cancelled),
        "error" | "content_filter" => Some(FinishReason::Error),
        _ => Some(FinishReason::Stop),
    }
}

/// Parses OpenAI-compatible `usage` JSON object (including `prompt_tokens_details.cached_tokens`).
pub(crate) fn parse_openai_usage(usage_val: &Value) -> TokenUsage {
    let input_tokens = usage_val
        .get("prompt_tokens")
        .or_else(|| usage_val.get("input_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output_tokens = usage_val
        .get("completion_tokens")
        .or_else(|| usage_val.get("output_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cached_input_tokens = usage_val
        .get("prompt_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .or_else(|| usage_val.get("cached_tokens"))
        .or_else(|| usage_val.get("cache_read_input_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let provider_cost_units = usage_val.get("cost").and_then(Value::as_f64);

    TokenUsage {
        input_tokens,
        cached_input_tokens,
        cache_write_tokens: 0,
        output_tokens,
        billing_multiplier: None,
        provider_cost_units,
    }
}

/// Shared SSE mapper for OpenAI-compatible `/v1/completions`, `/v1/chat/completions`,
/// `/v1/fim/completions`, `/beta/completions`, and `/v1/edit/completions` streams.
#[derive(Debug, Default)]
pub(crate) struct OpenAiSseMapper {
    pending_finish: Option<FinishReason>,
    usage: TokenUsage,
    emitted_completed: bool,
}

impl OpenAiSseMapper {
    pub(crate) fn new() -> Self {
        Self::default()
    }
}

impl SseMapper for OpenAiSseMapper {
    fn on_frame(&mut self, frame: SseFrame) -> Result<Vec<StreamEvent>, BackendError> {
        let data = frame.data.trim();
        if data.is_empty() {
            return Ok(Vec::new());
        }
        if data == "[DONE]" {
            if !self.emitted_completed {
                self.emitted_completed = true;
                return Ok(vec![StreamEvent::Completed {
                    finish_reason: self.pending_finish.unwrap_or(FinishReason::Stop),
                    usage: std::mem::take(&mut self.usage),
                }]);
            }
            return Ok(Vec::new());
        }

        let val: Value = serde_json::from_str(data)?;
        if let Some(err) = val.get("error").filter(|v| !v.is_null()) {
            return Err(BackendError::Stream(format!("provider stream error: {err}")));
        }

        if let Some(usage_val) = val.get("usage").filter(|v| !v.is_null()) {
            self.usage = parse_openai_usage(usage_val);
        }

        let mut events = Vec::new();
        if let Some(choice) = val.get("choices").and_then(Value::as_array).and_then(|a| a.first()) {
            if let Some(text) = choice
                .get("delta")
                .and_then(|d| d.get("content"))
                .and_then(Value::as_str)
                .or_else(|| choice.get("text").and_then(Value::as_str))
            {
                if !text.is_empty() {
                    events.push(StreamEvent::TextDelta(text.to_owned()));
                }
            }

            if let Some(fr) = choice
                .get("finish_reason")
                .and_then(Value::as_str)
                .and_then(|s| parse_openai_finish_reason(Some(s)))
            {
                self.pending_finish = Some(fr);
            }
        }

        Ok(events)
    }

    fn on_eof(&mut self) -> Result<Vec<StreamEvent>, BackendError> {
        if !self.emitted_completed {
            self.emitted_completed = true;
            return Ok(vec![StreamEvent::Completed {
                finish_reason: self.pending_finish.unwrap_or(FinishReason::Stop),
                usage: std::mem::take(&mut self.usage),
            }]);
        }
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use tabd_core::PromptFormat;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn base_cfg() -> BackendConfig {
        BackendConfig {
            adapter: "anthropic".to_owned(),
            base_url: None,
            api_key_env: None,
            api_key_keychain: None,
            api_key_command: None,
            auth_scheme: None,
            model: "claude-haiku-5-5".to_owned(),
            format: PromptFormat::MarkerChat,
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
    fn credential_resolver_command_trims_and_selects_anthropic_headers() {
        let mut cfg = base_cfg();
        cfg.api_key_command = Some(vec!["printf".to_owned(), "  tok_test_123\n".to_owned()]);

        let resolver = CredentialResolver::from_config(&cfg, Some("ANTHROPIC_API_KEY"));
        let dbg = format!("{resolver:?}");
        assert!(!dbg.contains("tok_test_123"));

        // Default for Anthropic + api_key_command (auth_scheme = None) is Bearer.
        assert_eq!(
            resolver.resolved_auth_header(AuthScheme::XApiKey).unwrap(),
            Some(("Authorization", "Bearer tok_test_123".to_owned()))
        );
        let dbg_after = format!("{resolver:?}");
        assert!(!dbg_after.contains("tok_test_123"));

        // Explicit auth_scheme = XApiKey overrides command default.
        let mut cfg_xapi = cfg.clone();
        cfg_xapi.auth_scheme = Some(AuthScheme::XApiKey);
        let resolver_xapi = CredentialResolver::from_config(&cfg_xapi, Some("ANTHROPIC_API_KEY"));
        assert_eq!(
            resolver_xapi.resolved_auth_header(AuthScheme::XApiKey).unwrap(),
            Some(("x-api-key", "tok_test_123".to_owned()))
        );

        // OpenAI-compatible default is Bearer, or x-api-key if explicitly requested.
        assert_eq!(
            resolver.resolved_auth_header(AuthScheme::Bearer).unwrap(),
            Some(("Authorization", "Bearer tok_test_123".to_owned()))
        );
        assert_eq!(
            resolver_xapi.resolved_auth_header(AuthScheme::Bearer).unwrap(),
            Some(("x-api-key", "tok_test_123".to_owned()))
        );
    }

    #[test]
    fn credential_resolver_env_fallback_and_anthropic_x_api_key_default() {
        let var_name = format!(
            "TABD_TEST_KEY_{}_{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        std::env::set_var(&var_name, "sk-ant-env-999\n");

        let mut cfg = base_cfg();
        cfg.api_key_env = Some(var_name.clone());
        let resolver = CredentialResolver::from_config(&cfg, None);
        assert_eq!(
            resolver.resolved_auth_header(AuthScheme::XApiKey).unwrap(),
            Some(("x-api-key", "sk-ant-env-999".to_owned()))
        );

        // Explicit Bearer override with env var
        cfg.auth_scheme = Some(AuthScheme::Bearer);
        let resolver_bearer = CredentialResolver::from_config(&cfg, None);
        assert_eq!(
            resolver_bearer
                .resolved_auth_header(AuthScheme::XApiKey)
                .unwrap(),
            Some(("Authorization", "Bearer sk-ant-env-999".to_owned()))
        );

        // api_key_command takes priority over api_key_env
        cfg.auth_scheme = None;
        cfg.api_key_command = Some(vec!["printf".to_owned(), "tok_cmd_wins\n".to_owned()]);
        let resolver_pri = CredentialResolver::from_config(&cfg, None);
        assert_eq!(
            resolver_pri
                .resolved_auth_header(AuthScheme::XApiKey)
                .unwrap(),
            Some(("Authorization", "Bearer tok_cmd_wins".to_owned()))
        );

        std::env::remove_var(&var_name);
    }

    #[test]
    fn credential_resolver_command_errors_on_failure_and_empty_output() {
        let mut cfg_fail = base_cfg();
        cfg_fail.api_key_command = Some(vec!["false".to_owned()]);
        let res_fail = CredentialResolver::from_config(&cfg_fail, None).resolve_token();
        assert!(matches!(res_fail, Err(BackendError::Subprocess(_))));

        let mut cfg_empty = base_cfg();
        cfg_empty.api_key_command = Some(vec!["printf".to_owned(), "   \n".to_owned()]);
        let res_empty = CredentialResolver::from_config(&cfg_empty, None).resolve_token();
        assert!(matches!(res_empty, Err(BackendError::Subprocess(_))));
    }

    #[cfg(unix)]
    #[test]
    fn credential_resolver_caches_command_output_and_refreshes_on_invalidate() {
        use std::os::unix::fs::PermissionsExt;

        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("tabd_cred_cache_{}_{}", std::process::id(), seq));
        fs::create_dir_all(&dir).unwrap();
        let count_file = dir.join("invocations.txt");
        let script_path = dir.join("helper.sh");

        let script = format!(
            "#!/bin/sh\necho x >> \"{}\"\nwc -l < \"{}\" | tr -d ' '\n",
            count_file.display(),
            count_file.display()
        );
        fs::write(&script_path, script).unwrap();
        let mut perms = fs::metadata(&script_path).unwrap().permissions();
        perms.set_mode(0o700);
        fs::set_permissions(&script_path, perms).unwrap();

        let mut cfg = base_cfg();
        cfg.api_key_command = Some(vec![script_path.to_str().unwrap().to_owned()]);
        let resolver = CredentialResolver::from_config(&cfg, None);

        let first = resolver.resolve_token().unwrap().unwrap();
        let second = resolver.resolve_token().unwrap().unwrap();
        assert_eq!(first, "1");
        assert_eq!(second, "1", "second call within 60s should hit in-memory cache");

        resolver.invalidate_cache();
        let third = resolver.resolve_token().unwrap().unwrap();
        assert_eq!(third, "2", "invalidate_cache should force fresh command execution");

        let _ = fs::remove_dir_all(&dir);
    }
}

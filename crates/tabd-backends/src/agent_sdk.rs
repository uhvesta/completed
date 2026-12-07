//! Kept-alive stdio subprocess adapters for `copilot-sdk` and `claude-agent-sdk`.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use async_trait::async_trait;
use futures_util::stream;
use serde_json::{json, Value};
use tabd_core::{
    BackendCapabilities, BackendConfig, FinishReason, ReasoningEffort, TokenUsage,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use tokio_util::sync::CancellationToken;

use crate::adapter::{
    apply_capability_overrides, BackendAdapter, BackendError, BackendRequest, StreamBox,
    StreamEvent, WarmRequest,
};
use crate::http::payload_to_chat;

const TABD_AGENT_SYSTEM_PROMPT: &str = "You are Tabd, a low-latency inline code completion and edit engine. Respond strictly in the requested output format with no tool calls and no conversational prose.";

/// Supported kept-alive agent SDK subprocess dialects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentSdkKind {
    Copilot,
    ClaudeAgent,
}

impl AgentSdkKind {
    pub const fn id(self) -> &'static str {
        match self {
            Self::Copilot => "copilot-sdk",
            Self::ClaudeAgent => "claude-agent-sdk",
        }
    }
}

struct ChildSession {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl ChildSession {
    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

fn split_command_line(raw: &str) -> Result<Vec<String>, BackendError> {
    let trimmed = raw.trim().strip_prefix("stdio://").unwrap_or(raw.trim());
    if trimmed.is_empty() {
        return Err(BackendError::Config(
            "agent SDK command string cannot be empty".to_owned(),
        ));
    }

    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut has_token = false;

    for ch in trimmed.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            has_token = true;
            continue;
        }
        match ch {
            '\\' if !in_single => {
                escaped = true;
                has_token = true;
            }
            '\'' if !in_double => {
                in_single = !in_single;
                has_token = true;
            }
            '"' if !in_single => {
                in_double = !in_double;
                has_token = true;
            }
            c if c.is_whitespace() && !in_single && !in_double => {
                if has_token {
                    args.push(std::mem::take(&mut current));
                    has_token = false;
                }
            }
            other => {
                current.push(other);
                has_token = true;
            }
        }
    }

    if in_single || in_double || escaped {
        return Err(BackendError::Config(format!(
            "unterminated quote or escape in command '{trimmed}'"
        )));
    }
    if has_token {
        args.push(current);
    }
    if args.is_empty() {
        return Err(BackendError::Config(
            "agent SDK command resolved to zero tokens".to_owned(),
        ));
    }
    Ok(args)
}

/// Builds the single-turn JSON-RPC request payload enforcing `max_turns = 1` and `tools = "none"`.
pub fn build_agent_sdk_request(
    kind: AgentSdkKind,
    model: &str,
    rpc_id: u64,
    req: &BackendRequest,
) -> Result<Value, BackendError> {
    let chat = payload_to_chat(&req.payload, &req.workspace_session_id)?;
    let mut system_parts = vec![TABD_AGENT_SYSTEM_PROMPT.to_owned()];
    let mut user_messages = Vec::new();

    for msg in chat.messages {
        match msg.role {
            crate::adapter::ChatRole::System => system_parts.push(msg.content),
            _ => user_messages.push(json!({
                "role": msg.role.as_str(),
                "content": msg.content,
            })),
        }
    }

    let mut params = json!({
        "sdk": kind.id(),
        "model": model,
        "system_prompt": system_parts.join("\n\n"),
        "messages": user_messages,
        "max_tokens": req.max_tokens,
        "temperature": req.temperature,
        "stop": chat.stop,
        "max_turns": 1,
        "tools": "none",
        "workspace_session_id": chat.session_id,
    });
    if let Some(effort) = req.reasoning_effort {
        params["reasoning_effort"] = json!(effort.as_str());
    }

    Ok(json!({
        "jsonrpc": "2.0",
        "id": rpc_id,
        "method": "tabd/complete",
        "params": params,
    }))
}

/// Parses one JSON-line/JSON-RPC stdout line from an agent SDK subprocess.
/// Returns `(events, turn_completed)`.
pub fn parse_agent_sdk_line(line: &str) -> Result<(Vec<StreamEvent>, bool), BackendError> {
    let val: Value = serde_json::from_str(line)?;

    if let Some(err) = val.get("error").filter(|v| !v.is_null()) {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| err.to_string());
        return Err(BackendError::Subprocess(format!(
            "agent SDK returned error: {msg}"
        )));
    }

    let line_type = val.get("type").and_then(Value::as_str);
    let method = val.get("method").and_then(Value::as_str);

    if line_type == Some("error") {
        let msg = val
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown agent SDK error");
        return Err(BackendError::Subprocess(msg.to_owned()));
    }

    // Incremental text delta variants
    if method == Some("delta") || line_type == Some("delta") {
        let text = val
            .get("params")
            .and_then(|p| p.get("text"))
            .and_then(Value::as_str)
            .or_else(|| val.get("text").and_then(Value::as_str))
            .unwrap_or_default();
        let events = if text.is_empty() {
            Vec::new()
        } else {
            vec![StreamEvent::TextDelta(text.to_owned())]
        };
        return Ok((events, false));
    }

    if line_type == Some("content_block_delta") {
        if let Some(text) = val
            .get("delta")
            .and_then(|d| d.get("text"))
            .and_then(Value::as_str)
        {
            if !text.is_empty() {
                return Ok((vec![StreamEvent::TextDelta(text.to_owned())], false));
            }
        }
        return Ok((Vec::new(), false));
    }

    // Terminal JSON-RPC `result` or `type == "result"`
    if val.get("result").is_some_and(|v| !v.is_null()) || line_type == Some("result") {
        let res_obj = val.get("result").filter(|v| v.is_object()).unwrap_or(&val);
        let mut events = Vec::new();

        if let Some(text) = val
            .get("result")
            .and_then(Value::as_str)
            .or_else(|| res_obj.get("text").and_then(Value::as_str))
        {
            if !text.is_empty() {
                events.push(StreamEvent::TextDelta(text.to_owned()));
            }
        }

        let finish_reason = match res_obj.get("finish_reason").and_then(Value::as_str) {
            Some("length") | Some("max_tokens") => FinishReason::Length,
            Some("cancelled") | Some("canceled") => FinishReason::Cancelled,
            Some("error") => FinishReason::Error,
            _ => FinishReason::Stop,
        };

        let usage = parse_agent_sdk_usage(res_obj, &val);
        events.push(StreamEvent::Completed {
            finish_reason,
            usage,
        });
        return Ok((events, true));
    }

    Ok((Vec::new(), false))
}

fn parse_agent_sdk_usage(res_obj: &Value, root: &Value) -> TokenUsage {
    let usage_obj = res_obj
        .get("usage")
        .or_else(|| root.get("usage"))
        .unwrap_or(&Value::Null);

    let input_tokens = usage_obj
        .get("input_tokens")
        .or_else(|| usage_obj.get("prompt_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cached_input_tokens = usage_obj
        .get("cache_read_input_tokens")
        .or_else(|| usage_obj.get("cached_input_tokens"))
        .or_else(|| usage_obj.get("cached_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output_tokens = usage_obj
        .get("output_tokens")
        .or_else(|| usage_obj.get("completion_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let billing_multiplier = usage_obj
        .get("billing_multiplier")
        .or_else(|| usage_obj.get("billingMultiplier"))
        .or_else(|| res_obj.get("billing_multiplier"))
        .or_else(|| res_obj.get("billingMultiplier"))
        .or_else(|| root.get("billing_multiplier"))
        .or_else(|| root.get("billingMultiplier"))
        .and_then(Value::as_f64);

    let provider_cost_units = usage_obj
        .get("provider_cost_units")
        .or_else(|| res_obj.get("total_cost_usd"))
        .or_else(|| root.get("total_cost_usd"))
        .and_then(Value::as_f64);

    TokenUsage {
        input_tokens,
        cached_input_tokens,
        cache_write_tokens: 0,
        output_tokens,
        billing_multiplier,
        provider_cost_units,
    }
}

/// Kept-alive stdio subprocess adapter for GitHub Copilot SDK and Claude Agent SDK.
pub struct AgentSdkAdapter {
    kind: AgentSdkKind,
    model: String,
    reasoning_effort: Option<ReasoningEffort>,
    program: String,
    args: Vec<String>,
    capabilities: BackendCapabilities,
    endpoint_summary: String,
    next_rpc_id: AtomicU64,
    sessions: StdMutex<HashMap<String, Arc<AsyncMutex<Option<ChildSession>>>>>,
}

impl AgentSdkAdapter {
    /// Builds an [`AgentSdkAdapter`] from [`BackendConfig`], strictly enforcing
    /// `max_turns = 1` and `tools = "none"`.
    pub fn from_config(kind: AgentSdkKind, cfg: &BackendConfig) -> Result<Self, BackendError> {
        if let Some(tools) = cfg.tools.as_deref() {
            if !tools.trim().eq_ignore_ascii_case("none") {
                return Err(BackendError::Config(format!(
                    "{} requires tools = \"none\" (got '{}')",
                    kind.id(),
                    tools
                )));
            }
        }
        if let Some(turns) = cfg.max_turns {
            if turns != 1 {
                return Err(BackendError::Config(format!(
                    "{} requires max_turns = 1 (got {})",
                    kind.id(),
                    turns
                )));
            }
        }

        let (program, args) = if let Some(cmd_spec) = cfg
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let mut parts = split_command_line(cmd_spec)?;
            let prog = parts.remove(0);
            (prog, parts)
        } else {
            match kind {
                AgentSdkKind::Copilot => (
                    "copilot".to_owned(),
                    vec![
                        "--stdio".to_owned(),
                        "--model".to_owned(),
                        cfg.model.clone(),
                        "--max-turns".to_owned(),
                        "1".to_owned(),
                        "--tools".to_owned(),
                        "none".to_owned(),
                    ],
                ),
                AgentSdkKind::ClaudeAgent => (
                    "claude".to_owned(),
                    vec![
                        "--input-format".to_owned(),
                        "stream-json".to_owned(),
                        "--output-format".to_owned(),
                        "stream-json".to_owned(),
                        "--verbose".to_owned(),
                        "--max-turns".to_owned(),
                        "1".to_owned(),
                        "--tools".to_owned(),
                        "none".to_owned(),
                        "--model".to_owned(),
                        cfg.model.clone(),
                    ],
                ),
            }
        };

        let caps = apply_capability_overrides(BackendCapabilities::agent_sdk(), cfg);
        let endpoint_summary = format!("stdio://{} {}", program, args.join(" "));

        Ok(Self {
            kind,
            model: cfg.model.clone(),
            reasoning_effort: cfg.reasoning_effort,
            program,
            args,
            capabilities: caps,
            endpoint_summary,
            next_rpc_id: AtomicU64::new(1),
            sessions: StdMutex::new(HashMap::new()),
        })
    }

    /// Constructs an [`AgentSdkAdapter`] with an explicit subprocess command and argument list
    /// (useful for tests with mock stdio scripts).
    pub fn with_command(
        kind: AgentSdkKind,
        model: impl Into<String>,
        program: impl Into<String>,
        args: Vec<String>,
    ) -> Self {
        let program = program.into();
        let endpoint_summary = format!("stdio://{} {}", program, args.join(" "));
        Self {
            kind,
            model: model.into(),
            reasoning_effort: None,
            program,
            args,
            capabilities: BackendCapabilities::agent_sdk(),
            endpoint_summary,
            next_rpc_id: AtomicU64::new(1),
            sessions: StdMutex::new(HashMap::new()),
        }
    }

    /// Enforced tool policy (`"none"`).
    pub const fn enforced_tools(&self) -> &'static str {
        "none"
    }

    /// Enforced turn cap (`1`).
    pub const fn enforced_max_turns(&self) -> u32 {
        1
    }

    fn session_slot(&self, workspace_session_id: &str) -> Arc<AsyncMutex<Option<ChildSession>>> {
        let mut guard = self.sessions.lock().expect("agent_sdk sessions mutex poisoned");
        guard
            .entry(workspace_session_id.to_owned())
            .or_insert_with(|| Arc::new(AsyncMutex::new(None)))
            .clone()
    }

    fn spawn_child(&self) -> Result<ChildSession, BackendError> {
        let mut child = Command::new(&self.program)
            .args(&self.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| {
                BackendError::Subprocess(format!(
                    "failed to spawn {} ({}): {e}",
                    self.kind.id(),
                    self.program
                ))
            })?;

        let stdin = child.stdin.take().ok_or_else(|| {
            BackendError::Subprocess("failed to acquire child stdin pipe".to_owned())
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            BackendError::Subprocess("failed to acquire child stdout pipe".to_owned())
        })?;

        Ok(ChildSession {
            child,
            stdin,
            stdout: BufReader::new(stdout),
        })
    }
}

fn find_executable_in_path(program: &str) -> bool {
    let p = std::path::Path::new(program);
    if p.components().count() > 1 {
        return p.is_file();
    }
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_var).any(|dir| dir.join(program).is_file())
}

struct AgentStreamState {
    guard: OwnedMutexGuard<Option<ChildSession>>,
    cancel: CancellationToken,
    pending: std::collections::VecDeque<Result<StreamEvent, BackendError>>,
    line_buf: String,
    done: bool,
}

#[async_trait]
impl BackendAdapter for AgentSdkAdapter {
    fn id(&self) -> &str {
        self.kind.id()
    }

    fn is_local(&self) -> bool {
        false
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

        let rpc_id = self.next_rpc_id.fetch_add(1, Ordering::Relaxed);
        let mut req = req;
        req.reasoning_effort = req.reasoning_effort.or(self.reasoning_effort);
        let rpc_req = build_agent_sdk_request(self.kind, &self.model, rpc_id, &req)?;
        let mut wire_line = serde_json::to_string(&rpc_req)?;
        wire_line.push('\n');

        let slot = self.session_slot(&req.workspace_session_id);
        let mut guard = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(BackendError::Cancelled),
            g = slot.lock_owned() => g,
        };

        let need_spawn = match guard.as_mut() {
            Some(child) => !child.is_alive(),
            None => true,
        };
        if need_spawn {
            *guard = Some(self.spawn_child()?);
        }

        {
            let session = guard.as_mut().expect("child session initialized");
            if let Err(err) = session.stdin.write_all(wire_line.as_bytes()).await {
                *guard = None;
                return Err(BackendError::Subprocess(format!(
                    "failed writing request to {} stdin: {err}",
                    self.kind.id()
                )));
            }
            if let Err(err) = session.stdin.flush().await {
                *guard = None;
                return Err(BackendError::Subprocess(format!(
                    "failed flushing {} stdin: {err}",
                    self.kind.id()
                )));
            }
        }

        let initial = AgentStreamState {
            guard,
            cancel,
            pending: std::collections::VecDeque::new(),
            line_buf: String::new(),
            done: false,
        };

        Ok(Box::pin(stream::unfold(initial, |mut state| async move {
            loop {
                if let Some(ev) = state.pending.pop_front() {
                    return Some((ev, state));
                }
                if state.done {
                    return None;
                }
                if state.cancel.is_cancelled() {
                    // Kill & drop the child so the next turn does not read stale stdout frames.
                    *state.guard = None;
                    state.done = true;
                    return Some((Err(BackendError::Cancelled), state));
                }

                state.line_buf.clear();
                let session = match state.guard.as_mut() {
                    Some(s) => s,
                    None => return None,
                };

                tokio::select! {
                    biased;
                    _ = state.cancel.cancelled() => {
                        *state.guard = None;
                        state.done = true;
                        return Some((Err(BackendError::Cancelled), state));
                    }
                    read_res = session.stdout.read_line(&mut state.line_buf) => {
                        match read_res {
                            Ok(0) => {
                                *state.guard = None;
                                state.done = true;
                                return Some((Err(BackendError::Subprocess("agent SDK subprocess closed stdout unexpectedly".to_owned())), state));
                            }
                            Ok(_) => {
                                let trimmed = state.line_buf.trim();
                                if trimmed.is_empty() {
                                    continue;
                                }
                                match parse_agent_sdk_line(trimmed) {
                                    Ok((events, turn_done)) => {
                                        for ev in events {
                                            state.pending.push_back(Ok(ev));
                                        }
                                        if turn_done {
                                            state.done = true;
                                        }
                                    }
                                    Err(err) => {
                                        *state.guard = None;
                                        state.done = true;
                                        return Some((Err(err), state));
                                    }
                                }
                            }
                            Err(err) => {
                                *state.guard = None;
                                state.done = true;
                                return Some((Err(BackendError::Io(err)), state));
                            }
                        }
                    }
                }
            }
        })))
    }

    async fn warm_cache(
        &self,
        _req: WarmRequest,
        _cancel: CancellationToken,
    ) -> Result<Option<TokenUsage>, BackendError> {
        Ok(None)
    }

    async fn health_check(&self) -> Result<(), BackendError> {
        if find_executable_in_path(&self.program) {
            Ok(())
        } else {
            Err(BackendError::HealthCheckFailed(format!(
                "executable '{}' for {} not found in PATH",
                self.program,
                self.kind.id()
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::{ChatMessage, PromptPayload};
    use futures_util::StreamExt;
    use tabd_core::{ModelTier, PromptFormat, RequestId};

    fn base_cfg(adapter: &str) -> BackendConfig {
        BackendConfig {
            adapter: adapter.to_owned(),
            base_url: None,
            api_key_env: None,
            api_key_keychain: None,
            api_key_command: None,
            auth_scheme: None,
            model: "gpt-4.1".to_owned(),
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
    fn enforces_max_turns_one_and_tools_none() {
        let ok_adapter = AgentSdkAdapter::from_config(AgentSdkKind::Copilot, &base_cfg("copilot-sdk"))
            .expect("default config should pass");
        assert_eq!(ok_adapter.enforced_max_turns(), 1);
        assert_eq!(ok_adapter.enforced_tools(), "none");
        assert!(ok_adapter.capabilities().billing_tracked);

        let mut bad_tools = base_cfg("copilot-sdk");
        bad_tools.tools = Some("bash".to_owned());
        assert!(matches!(
            AgentSdkAdapter::from_config(AgentSdkKind::Copilot, &bad_tools),
            Err(BackendError::Config(_))
        ));

        let mut bad_turns = base_cfg("claude-agent-sdk");
        bad_turns.max_turns = Some(3);
        assert!(matches!(
            AgentSdkAdapter::from_config(AgentSdkKind::ClaudeAgent, &bad_turns),
            Err(BackendError::Config(_))
        ));

        let req = BackendRequest {
            request_id: RequestId(7),
            tier: ModelTier::Deep,
            format: PromptFormat::MarkerChat,
            payload: PromptPayload::Chat {
                messages: vec![ChatMessage::user("fix span 1")],
                predicted_output: None,
                stop: Vec::new(),
                session_id: "ws-1".to_owned(),
            },
            max_tokens: 256,
            temperature: 0.0,
            required_prefix: None,
            workspace_session_id: "ws-1".to_owned(),
            reasoning_effort: None,
        };
        let wire = build_agent_sdk_request(AgentSdkKind::Copilot, "gpt-4.1", 1, &req).unwrap();
        assert_eq!(wire["params"]["max_turns"], 1);
        assert_eq!(wire["params"]["tools"], "none");
        assert!(wire["params"].get("reasoning_effort").is_none());
        assert!(wire["params"]["system_prompt"]
            .as_str()
            .unwrap()
            .contains("Tabd"));

        let mut req_high = req;
        req_high.reasoning_effort = Some(ReasoningEffort::High);
        let wire_high =
            build_agent_sdk_request(AgentSdkKind::ClaudeAgent, "claude-haiku-5-5", 2, &req_high)
                .unwrap();
        assert_eq!(wire_high["params"]["reasoning_effort"], "high");
    }

    #[tokio::test]
    async fn kept_alive_stdio_subprocess_reuses_pid_and_parses_billing_multiplier() {
        let script = r#"while IFS= read -r line; do
  case "$line" in
    *'"max_turns":1'*'"tools":"none"'*|*'"tools":"none"'*'"max_turns":1'*)
      printf '{"method":"delta","params":{"text":"pid=%s;"}}\n' "$$"
      printf '{"jsonrpc":"2.0","id":1,"result":{"finish_reason":"stop","usage":{"input_tokens":120,"cached_input_tokens":40,"output_tokens":15,"billing_multiplier":0.33}}}\n'
      ;;
    *)
      printf '{"type":"error","message":"missing enforced flags"}\n'
      ;;
  esac
done"#;

        let adapter = AgentSdkAdapter::with_command(
            AgentSdkKind::Copilot,
            "copilot-tab",
            "sh",
            vec!["-c".to_owned(), script.to_owned()],
        );
        adapter.health_check().await.unwrap();

        let make_req = |id: u64| BackendRequest {
            request_id: RequestId(id),
            tier: ModelTier::Deep,
            format: PromptFormat::MarkerChat,
            payload: PromptPayload::Chat {
                messages: vec![ChatMessage::user("update callsite")],
                predicted_output: None,
                stop: Vec::new(),
                session_id: "ws-kept-alive".to_owned(),
            },
            max_tokens: 256,
            temperature: 0.0,
            required_prefix: None,
            workspace_session_id: "ws-kept-alive".to_owned(),
            reasoning_effort: None,
        };

        let mut pids = Vec::new();
        for turn in 1..=2 {
            let mut stream = adapter
                .stream_complete(make_req(turn), CancellationToken::new())
                .await
                .unwrap();
            let mut text = String::new();
            let mut completed = None;
            while let Some(ev) = stream.next().await {
                match ev.unwrap() {
                    StreamEvent::TextDelta(d) => text.push_str(&d),
                    StreamEvent::Completed {
                        finish_reason,
                        usage,
                    } => {
                        completed = Some((finish_reason, usage));
                    }
                }
            }
            let (fr, usage) = completed.expect("completed event expected");
            assert_eq!(fr, FinishReason::Stop);
            assert_eq!(usage.input_tokens, 120);
            assert_eq!(usage.cached_input_tokens, 40);
            assert_eq!(usage.output_tokens, 15);
            assert_eq!(usage.billing_multiplier, Some(0.33));
            pids.push(text);
        }

        // Both turns executed on the exact same kept-alive child process PID.
        assert_eq!(pids[0], pids[1]);
        assert!(pids[0].starts_with("pid="));
    }
}

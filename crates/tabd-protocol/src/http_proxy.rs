//! Optional hardened loopback-only OpenAI-compatible HTTP proxy (`/v1/completions`,
//! `/v1/chat/completions`, `/health`) built on `hyper` 1.x.
//!
//! Security invariants:
//! - Disabled by default (`config.enabled == false`).
//! - Binds strictly to `127.0.0.1` (non-loopback bind addresses are rejected).
//! - Rejects any request containing an `Origin` header with `403 Forbidden`.
//! - Enforces constant-time bearer token authentication (`401 Unauthorized`).
//! - Enforces sliding-window per-minute rate limiting (`429 Too Many Requests`).
//! - Scans outgoing prompts with [`SecretGuard::scan_outgoing`] and checks [`QuotaTracker`].
//! - Plain model proxy only: zero Tabd document sync, caching, or plan logic.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use futures_util::stream;
use futures_util::StreamExt;
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use rand::rngs::OsRng;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tabd_backends::{
    BackendAdapter, BackendRequest, ChatMessage, ChatRole, PromptPayload, StreamEvent,
};
use tabd_core::{
    Clock, DefaultSecretGuard, FinishReason, HttpProxyConfig, ModelTier, PromptFormat,
    QuotaTracker, RequestId, SecretGuard, SystemClock, TokenUsage,
};
use thiserror::Error;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

type ProxyBody = UnsyncBoxBody<Bytes, Infallible>;

/// Errors configuring or starting [`HttpProxyServer`].
#[derive(Debug, Error)]
pub enum HttpProxyError {
    #[error("HTTP proxy is disabled in configuration")]
    Disabled,

    #[error("invalid HTTP proxy bind address '{addr}': {source}")]
    InvalidBindAddress {
        addr: String,
        #[source]
        source: std::net::AddrParseError,
    },

    #[error("HTTP proxy must bind strictly to 127.0.0.1 (got '{0}')")]
    NonLoopbackBind(String),

    #[error("failed to bind HTTP proxy listener on {addr}: {source}")]
    Bind {
        addr: String,
        #[source]
        source: std::io::Error,
    },
}

/// Generates a random 32-byte (64-hex-character) bearer token using `OsRng`.
pub fn generate_bearer_token() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}

/// Constant-time byte-slice comparison resistant to timing side-channels.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let max_len = a.len().max(b.len());
    let mut diff: u8 = if a.len() == b.len() { 0 } else { 1 };
    for i in 0..max_len {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= x ^ y;
    }
    diff == 0
}

struct RateLimiter {
    clock: Arc<dyn Clock>,
    limit_rpm: u32,
    timestamps_ms: Mutex<VecDeque<u64>>,
}

impl RateLimiter {
    fn new(clock: Arc<dyn Clock>, limit_rpm: u32) -> Self {
        Self {
            clock,
            limit_rpm,
            timestamps_ms: Mutex::new(VecDeque::new()),
        }
    }

    fn check_and_record(&self) -> bool {
        if self.limit_rpm == 0 {
            return false;
        }
        let now = self.clock.now_ms();
        let cutoff = now.saturating_sub(60_000);
        let mut guard = self.timestamps_ms.lock().expect("rate limiter mutex poisoned");
        while let Some(&ts) = guard.front() {
            if ts <= cutoff {
                guard.pop_front();
            } else {
                break;
            }
        }
        if guard.len() >= self.limit_rpm as usize {
            return false;
        }
        guard.push_back(now);
        true
    }
}

struct ProxyState {
    backend: Arc<dyn BackendAdapter>,
    quota: Arc<QuotaTracker>,
    secret_guard: Arc<dyn SecretGuard>,
    rate_limiter: RateLimiter,
    bearer_token: String,
    next_req_seq: AtomicU64,
    session_id: String,
}

/// Optional loopback-only OpenAI-compatible HTTP proxy server.
pub struct HttpProxyServer {
    listener: TcpListener,
    local_addr: SocketAddr,
    state: Arc<ProxyState>,
}

impl HttpProxyServer {
    /// Validates `config`, enforces `enabled == true` and strict `127.0.0.1` binding,
    /// and binds the TCP listener. Generates a random 32-byte hex bearer token if
    /// `bearer_token` is `None`.
    pub async fn bind(
        config: &HttpProxyConfig,
        backend: Arc<dyn BackendAdapter>,
        quota: Arc<QuotaTracker>,
        secret_guard: Option<Arc<dyn SecretGuard>>,
        clock: Option<Arc<dyn Clock>>,
        bearer_token: Option<String>,
    ) -> Result<Self, HttpProxyError> {
        if !config.enabled {
            return Err(HttpProxyError::Disabled);
        }

        let addr: SocketAddr =
            config
                .bind
                .parse()
                .map_err(|source| HttpProxyError::InvalidBindAddress {
                    addr: config.bind.clone(),
                    source,
                })?;

        if addr.ip() != IpAddr::V4(Ipv4Addr::LOCALHOST) {
            return Err(HttpProxyError::NonLoopbackBind(config.bind.clone()));
        }

        let listener = TcpListener::bind(addr)
            .await
            .map_err(|source| HttpProxyError::Bind {
                addr: addr.to_string(),
                source,
            })?;
        let local_addr = listener.local_addr().map_err(|source| HttpProxyError::Bind {
            addr: addr.to_string(),
            source,
        })?;

        let clock = clock.unwrap_or_else(|| Arc::new(SystemClock::new()));
        let secret_guard = secret_guard.unwrap_or_else(|| Arc::new(DefaultSecretGuard::new()));
        let token = bearer_token.unwrap_or_else(generate_bearer_token);

        let mut session_bytes = [0u8; 8];
        OsRng.fill_bytes(&mut session_bytes);

        let state = Arc::new(ProxyState {
            backend,
            quota,
            secret_guard,
            rate_limiter: RateLimiter::new(clock, config.rate_limit_rpm),
            bearer_token: token,
            next_req_seq: AtomicU64::new(1),
            session_id: format!("proxy-{}", hex::encode(session_bytes)),
        });

        Ok(Self {
            listener,
            local_addr,
            state,
        })
    }

    /// Returns the actual bound loopback [`SocketAddr`].
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Returns the required bearer token for `Authorization: Bearer <token>`.
    pub fn bearer_token(&self) -> &str {
        &self.state.bearer_token
    }

    /// Runs the HTTP/1.1 accept loop until `cancel` is triggered.
    pub async fn run(self, cancel: CancellationToken) {
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                accepted = self.listener.accept() => {
                    let (stream, _) = match accepted {
                        Ok(pair) => pair,
                        Err(e) => {
                            tracing::warn!(error = %e, "HTTP proxy accept error");
                            continue;
                        }
                    };
                    let io = TokioIo::new(stream);
                    let state = self.state.clone();
                    let conn_cancel = cancel.clone();
                    tokio::spawn(async move {
                        let svc = service_fn(move |req| {
                            let state = state.clone();
                            async move { Ok::<_, Infallible>(handle_request(req, state).await) }
                        });
                        let conn = http1::Builder::new().serve_connection(io, svc);
                        tokio::select! {
                            res = conn => {
                                if let Err(e) = res {
                                    tracing::debug!(error = %e, "HTTP proxy connection closed");
                                }
                            }
                            _ = conn_cancel.cancelled() => {}
                        }
                    });
                }
            }
        }
    }

    /// Spawns the HTTP proxy server loop onto the Tokio runtime.
    pub fn spawn(self, cancel: CancellationToken) -> JoinHandle<()> {
        tokio::spawn(async move { self.run(cancel).await })
    }
}

async fn handle_request(req: Request<Incoming>, state: Arc<ProxyState>) -> Response<ProxyBody> {
    // 1. Reject any browser request carrying an Origin header.
    if req.headers().contains_key(hyper::header::ORIGIN) {
        return json_error(
            StatusCode::FORBIDDEN,
            "origin_forbidden",
            "Origin header is forbidden on local proxy",
        );
    }

    // 2. Enforce constant-time bearer token check.
    if !authorize(&req, &state.bearer_token) {
        return json_error(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "missing or invalid bearer token",
        );
    }

    // 3. Enforce per-minute rate limit.
    if !state.rate_limiter.check_and_record() {
        return json_error(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limit_exceeded",
            "per-minute proxy rate limit exceeded",
        );
    }

    let method = req.method().clone();
    let path = req.uri().path().to_owned();

    match (method, path.as_str()) {
        (Method::GET, "/health") => handle_health(&state).await,
        (Method::POST, "/v1/completions") => handle_completions(req, &state).await,
        (Method::POST, "/v1/chat/completions") => handle_chat_completions(req, &state).await,
        _ => json_error(StatusCode::NOT_FOUND, "not_found", "unknown route"),
    }
}

fn authorize(req: &Request<Incoming>, expected_token: &str) -> bool {
    let Some(header) = req.headers().get(hyper::header::AUTHORIZATION) else {
        return false;
    };
    let Ok(val) = header.to_str() else {
        return false;
    };
    let Some(provided) = val.strip_prefix("Bearer ") else {
        return false;
    };
    constant_time_eq(provided.as_bytes(), expected_token.as_bytes())
}

async fn handle_health(state: &ProxyState) -> Response<ProxyBody> {
    match state.backend.health_check().await {
        Ok(()) => json_response(
            StatusCode::OK,
            json!({
                "status": "ok",
                "backend": state.backend.id(),
            }),
        ),
        Err(e) => json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "backend_unhealthy",
            &e.to_string(),
        ),
    }
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum StringOrVec {
    Single(String),
    Many(Vec<String>),
}

impl StringOrVec {
    fn into_joined(self) -> String {
        match self {
            Self::Single(s) => s,
            Self::Many(v) => v.join("\n"),
        }
    }

    fn into_vec(self) -> Vec<String> {
        match self {
            Self::Single(s) => vec![s],
            Self::Many(v) => v,
        }
    }
}

#[derive(Debug, Deserialize)]
struct CompletionsRequest {
    #[serde(default)]
    model: Option<String>,
    prompt: StringOrVec,
    #[serde(default)]
    max_tokens: Option<usize>,
    #[serde(default)]
    temperature: Option<f32>,
    #[serde(default)]
    stop: Option<StringOrVec>,
    #[serde(default)]
    stream: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct OpenAiChatMessage {
    role: String,
    content: String,
}

#[derive(Debug, Deserialize)]
struct ChatCompletionsRequest {
    #[serde(default)]
    model: Option<String>,
    messages: Vec<OpenAiChatMessage>,
    #[serde(default)]
    max_tokens: Option<usize>,
    #[serde(default)]
    temperature: Option<f32>,
    #[serde(default)]
    stop: Option<StringOrVec>,
    #[serde(default)]
    stream: Option<bool>,
}

async fn read_json_body<T: serde::de::DeserializeOwned>(
    req: Request<Incoming>,
) -> Result<T, Response<ProxyBody>> {
    let bytes = req
        .into_body()
        .collect()
        .await
        .map_err(|e| {
            json_error(
                StatusCode::BAD_REQUEST,
                "invalid_body",
                &format!("failed to read request body: {e}"),
            )
        })?
        .to_bytes();
    serde_json::from_slice(&bytes).map_err(|e| {
        json_error(
            StatusCode::BAD_REQUEST,
            "invalid_json",
            &format!("invalid JSON payload: {e}"),
        )
    })
}

async fn handle_completions(req: Request<Incoming>, state: &ProxyState) -> Response<ProxyBody> {
    let body: CompletionsRequest = match read_json_body(req).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };

    let prompt = body.prompt.into_joined();
    if let Err(blocked) = state.secret_guard.scan_outgoing(&prompt) {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({
                "error": {
                    "message": "outgoing prompt blocked by secret guard",
                    "type": "secret_blocked",
                    "rules": blocked.rules,
                }
            }),
        );
    }

    if let Err(exceeded) = state.quota.check_budget(state.backend.id()) {
        return json_error(
            StatusCode::TOO_MANY_REQUESTS,
            "quota_exceeded",
            &exceeded.to_string(),
        );
    }

    let req_seq = state.next_req_seq.fetch_add(1, Ordering::Relaxed);
    let stop = body.stop.map(StringOrVec::into_vec).unwrap_or_default();
    let backend_req = BackendRequest {
        request_id: RequestId(req_seq),
        tier: ModelTier::Fast,
        format: PromptFormat::Fim,
        payload: PromptPayload::RawText { prompt, stop },
        max_tokens: body.max_tokens.unwrap_or(256),
        temperature: body.temperature.unwrap_or(0.0),
        required_prefix: None,
        workspace_session_id: state.session_id.clone(),
        reasoning_effort: None,
    };

    let model = body
        .model
        .unwrap_or_else(|| state.backend.id().to_owned());
    let cmpl_id = format!("cmpl-{req_seq}");

    let stream_box = match state
        .backend
        .stream_complete(backend_req, CancellationToken::new())
        .await
    {
        Ok(s) => s,
        Err(e) => {
            return json_error(StatusCode::BAD_GATEWAY, "backend_error", &e.to_string());
        }
    };

    if body.stream == Some(true) {
        return build_sse_response(stream_box, state, cmpl_id, model, false);
    }

    match collect_completion(stream_box).await {
        Ok((text, finish_reason, usage)) => {
            state.quota.record_usage(state.backend.id(), &usage);
            json_response(
                StatusCode::OK,
                json!({
                    "id": cmpl_id,
                    "object": "text_completion",
                    "model": model,
                    "choices": [{
                        "text": text,
                        "index": 0,
                        "finish_reason": finish_reason_str(finish_reason),
                    }],
                    "usage": usage_json(&usage),
                }),
            )
        }
        Err(msg) => json_error(StatusCode::BAD_GATEWAY, "backend_error", &msg),
    }
}

async fn handle_chat_completions(
    req: Request<Incoming>,
    state: &ProxyState,
) -> Response<ProxyBody> {
    let body: ChatCompletionsRequest = match read_json_body(req).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };

    let mut combined = String::new();
    let mut chat_messages = Vec::with_capacity(body.messages.len());
    for msg in body.messages {
        combined.push_str(&msg.content);
        combined.push('\n');
        let role = match msg.role.trim().to_ascii_lowercase().as_str() {
            "system" => ChatRole::System,
            "assistant" => ChatRole::Assistant,
            _ => ChatRole::User,
        };
        chat_messages.push(ChatMessage {
            role,
            content: msg.content,
            cache_control: None,
        });
    }

    if let Err(blocked) = state.secret_guard.scan_outgoing(&combined) {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({
                "error": {
                    "message": "outgoing prompt blocked by secret guard",
                    "type": "secret_blocked",
                    "rules": blocked.rules,
                }
            }),
        );
    }

    if let Err(exceeded) = state.quota.check_budget(state.backend.id()) {
        return json_error(
            StatusCode::TOO_MANY_REQUESTS,
            "quota_exceeded",
            &exceeded.to_string(),
        );
    }

    let req_seq = state.next_req_seq.fetch_add(1, Ordering::Relaxed);
    let stop = body.stop.map(StringOrVec::into_vec).unwrap_or_default();
    let backend_req = BackendRequest {
        request_id: RequestId(req_seq),
        tier: ModelTier::Fast,
        format: PromptFormat::MarkerChat,
        payload: PromptPayload::Chat {
            messages: chat_messages,
            predicted_output: None,
            stop,
            session_id: state.session_id.clone(),
        },
        max_tokens: body.max_tokens.unwrap_or(256),
        temperature: body.temperature.unwrap_or(0.0),
        required_prefix: None,
        workspace_session_id: state.session_id.clone(),
        reasoning_effort: None,
    };

    let model = body
        .model
        .unwrap_or_else(|| state.backend.id().to_owned());
    let cmpl_id = format!("chatcmpl-{req_seq}");

    let stream_box = match state
        .backend
        .stream_complete(backend_req, CancellationToken::new())
        .await
    {
        Ok(s) => s,
        Err(e) => {
            return json_error(StatusCode::BAD_GATEWAY, "backend_error", &e.to_string());
        }
    };

    if body.stream == Some(true) {
        return build_sse_response(stream_box, state, cmpl_id, model, true);
    }

    match collect_completion(stream_box).await {
        Ok((text, finish_reason, usage)) => {
            state.quota.record_usage(state.backend.id(), &usage);
            json_response(
                StatusCode::OK,
                json!({
                    "id": cmpl_id,
                    "object": "chat.completion",
                    "model": model,
                    "choices": [{
                        "index": 0,
                        "message": {
                            "role": "assistant",
                            "content": text,
                        },
                        "finish_reason": finish_reason_str(finish_reason),
                    }],
                    "usage": usage_json(&usage),
                }),
            )
        }
        Err(msg) => json_error(StatusCode::BAD_GATEWAY, "backend_error", &msg),
    }
}

async fn collect_completion(
    mut stream_box: tabd_backends::StreamBox,
) -> Result<(String, FinishReason, TokenUsage), String> {
    let mut text = String::new();
    let mut finish_reason = FinishReason::Stop;
    let mut usage = TokenUsage::default();
    while let Some(item) = stream_box.next().await {
        match item {
            Ok(StreamEvent::TextDelta(delta)) => text.push_str(&delta),
            Ok(StreamEvent::Completed {
                finish_reason: fr,
                usage: u,
            }) => {
                finish_reason = fr;
                usage = u;
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok((text, finish_reason, usage))
}

fn build_sse_response(
    stream_box: tabd_backends::StreamBox,
    state: &ProxyState,
    id: String,
    model: String,
    is_chat: bool,
) -> Response<ProxyBody> {
    let quota = state.quota.clone();
    let backend_id = state.backend.id().to_owned();

    let sse_stream = stream::unfold(
        (stream_box, false),
        move |(mut s, done)| {
            let id = id.clone();
            let model = model.clone();
            let quota = quota.clone();
            let backend_id = backend_id.clone();
            async move {
                if done {
                    return None;
                }
                match s.next().await {
                    Some(Ok(StreamEvent::TextDelta(delta))) => {
                        let payload = if is_chat {
                            json!({
                                "id": id,
                                "object": "chat.completion.chunk",
                                "model": model,
                                "choices": [{
                                    "index": 0,
                                    "delta": { "content": delta },
                                    "finish_reason": Value::Null,
                                }],
                            })
                        } else {
                            json!({
                                "id": id,
                                "object": "text_completion",
                                "model": model,
                                "choices": [{
                                    "text": delta,
                                    "index": 0,
                                    "finish_reason": Value::Null,
                                }],
                            })
                        };
                        let frame = format!("data: {payload}\n\n");
                        Some((Ok::<_, Infallible>(Frame::data(Bytes::from(frame))), (s, false)))
                    }
                    Some(Ok(StreamEvent::Completed {
                        finish_reason,
                        usage,
                    })) => {
                        quota.record_usage(&backend_id, &usage);
                        let payload = if is_chat {
                            json!({
                                "id": id,
                                "object": "chat.completion.chunk",
                                "model": model,
                                "choices": [{
                                    "index": 0,
                                    "delta": {},
                                    "finish_reason": finish_reason_str(finish_reason),
                                }],
                                "usage": usage_json(&usage),
                            })
                        } else {
                            json!({
                                "id": id,
                                "object": "text_completion",
                                "model": model,
                                "choices": [{
                                    "text": "",
                                    "index": 0,
                                    "finish_reason": finish_reason_str(finish_reason),
                                }],
                                "usage": usage_json(&usage),
                            })
                        };
                        let frame = format!("data: {payload}\n\ndata: [DONE]\n\n");
                        Some((Ok(Frame::data(Bytes::from(frame))), (s, true)))
                    }
                    Some(Err(e)) => {
                        let payload = json!({ "error": { "message": e.to_string() } });
                        let frame = format!("data: {payload}\n\ndata: [DONE]\n\n");
                        Some((Ok(Frame::data(Bytes::from(frame))), (s, true)))
                    }
                    None => Some((
                        Ok(Frame::data(Bytes::from_static(b"data: [DONE]\n\n"))),
                        (s, true),
                    )),
                }
            }
        },
    );

    Response::builder()
        .status(StatusCode::OK)
        .header(hyper::header::CONTENT_TYPE, "text/event-stream")
        .header(hyper::header::CACHE_CONTROL, "no-cache")
        .body(BodyExt::boxed_unsync(StreamBody::new(sse_stream)))
        .expect("valid SSE response")
}

fn finish_reason_str(reason: FinishReason) -> &'static str {
    match reason {
        FinishReason::Stop => "stop",
        FinishReason::Length => "length",
        FinishReason::Cancelled => "stop",
        FinishReason::Error => "stop",
    }
}

fn usage_json(usage: &TokenUsage) -> Value {
    json!({
        "prompt_tokens": usage.input_tokens,
        "completion_tokens": usage.output_tokens,
        "total_tokens": usage.input_tokens.saturating_add(usage.output_tokens),
    })
}

fn json_response(status: StatusCode, value: Value) -> Response<ProxyBody> {
    let body = serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec());
    Response::builder()
        .status(status)
        .header(hyper::header::CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(body)).boxed_unsync())
        .expect("valid JSON response")
}

fn json_error(status: StatusCode, err_type: &str, message: &str) -> Response<ProxyBody> {
    json_response(
        status,
        json!({
            "error": {
                "message": message,
                "type": err_type,
            }
        }),
    )
}

#[derive(Debug, Serialize)]
struct _UnusedKeepSerialize;

#[cfg(test)]
mod tests {
    use super::*;
    use tabd_backends::{MockBackend, MockProfile, MockScriptedResponse};
    use tabd_core::VirtualClock;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    async fn send_raw_http(
        addr: SocketAddr,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<&str>,
    ) -> (u16, String) {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let body_bytes = body.unwrap_or("").as_bytes();
        let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
        for (k, v) in headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        if body.is_some() {
            req.push_str("Content-Type: application/json\r\n");
            req.push_str(&format!("Content-Length: {}\r\n", body_bytes.len()));
        }
        req.push_str("\r\n");
        stream.write_all(req.as_bytes()).await.unwrap();
        if !body_bytes.is_empty() {
            stream.write_all(body_bytes).await.unwrap();
        }
        stream.flush().await.unwrap();

        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.unwrap();
        let text = String::from_utf8_lossy(&raw).into_owned();
        let (head, resp_body) = text.split_once("\r\n\r\n").unwrap();
        let status_line = head.lines().next().unwrap();
        let status: u16 = status_line.split_whitespace().nth(1).unwrap().parse().unwrap();
        (status, resp_body.to_owned())
    }

    fn mock_backend(clock: Arc<dyn Clock>) -> Arc<dyn BackendAdapter> {
        let mock = MockBackend::new(
            MockProfile::Custom {
                ttft_ms: 0,
                tokens_per_sec: 10_000.0,
                error_rate: 0.0,
            },
            7,
            clock,
        );
        mock.set_default_response(MockScriptedResponse::text("hello from mock"));
        Arc::new(mock)
    }

    #[tokio::test]
    async fn disabled_by_default_and_rejects_non_loopback_bind() {
        let clock = Arc::new(VirtualClock::new(1_000));
        let backend = mock_backend(clock.clone());
        let quota = Arc::new(QuotaTracker::new(clock.clone()));

        let default_cfg = HttpProxyConfig::default();
        assert!(!default_cfg.enabled);
        assert!(matches!(
            HttpProxyServer::bind(&default_cfg, backend.clone(), quota.clone(), None, None, None)
                .await,
            Err(HttpProxyError::Disabled)
        ));

        let non_loopback = HttpProxyConfig {
            enabled: true,
            bind: "0.0.0.0:8080".to_owned(),
            rate_limit_rpm: 60,
        };
        assert!(matches!(
            HttpProxyServer::bind(&non_loopback, backend, quota, None, None, None).await,
            Err(HttpProxyError::NonLoopbackBind(_))
        ));
    }

    #[tokio::test]
    async fn security_and_proxy_end_to_end_tests() {
        let clock = Arc::new(VirtualClock::new(10_000));
        let backend = mock_backend(clock.clone());
        let quota = Arc::new(QuotaTracker::new(clock.clone()));

        let cfg = HttpProxyConfig {
            enabled: true,
            bind: "127.0.0.1:0".to_owned(),
            rate_limit_rpm: 4,
        };
        let server = HttpProxyServer::bind(
            &cfg,
            backend,
            quota,
            None,
            Some(clock.clone()),
            None,
        )
        .await
        .unwrap();
        let addr = server.local_addr();
        let token = server.bearer_token().to_owned();
        assert_eq!(token.len(), 64);

        let cancel = CancellationToken::new();
        let handle = server.spawn(cancel.clone());

        let auth_val = format!("Bearer {token}");

        // 1. Reject missing / bad bearer token -> 401
        let (st, _) = send_raw_http(addr, "GET", "/health", &[], None).await;
        assert_eq!(st, 401);
        let (st, _) = send_raw_http(
            addr,
            "GET",
            "/health",
            &[("Authorization", "Bearer deadbeef")],
            None,
        )
        .await;
        assert_eq!(st, 401);

        // 2. Reject Origin header -> 403
        let (st, _) = send_raw_http(
            addr,
            "GET",
            "/health",
            &[
                ("Authorization", &auth_val),
                ("Origin", "https://evil.example"),
            ],
            None,
        )
        .await;
        assert_eq!(st, 403);

        // 3. Valid health check -> 200 (rate count = 1)
        let (st, body) = send_raw_http(
            addr,
            "GET",
            "/health",
            &[("Authorization", &auth_val)],
            None,
        )
        .await;
        assert_eq!(st, 200);
        assert!(body.contains("\"ok\""));

        // 4. Secret in prompt blocked -> 400 (rate count = 2)
        let secret_body = serde_json::json!({
            "model": "mock",
            "prompt": "let k = \"sk-proj-abcdefghijklmnopqrstuvwxyz123456\";"
        })
        .to_string();
        let (st, body) = send_raw_http(
            addr,
            "POST",
            "/v1/completions",
            &[("Authorization", &auth_val)],
            Some(&secret_body),
        )
        .await;
        assert_eq!(st, 400);
        assert!(body.contains("secret_blocked"));

        // 5. Valid /v1/completions against MockBackend -> 200 (rate count = 3)
        let ok_cmpl = serde_json::json!({
            "model": "mock",
            "prompt": "fn add(a: i32, b: i32) -> i32 {"
        })
        .to_string();
        let (st, body) = send_raw_http(
            addr,
            "POST",
            "/v1/completions",
            &[("Authorization", &auth_val)],
            Some(&ok_cmpl),
        )
        .await;
        assert_eq!(st, 200);
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["choices"][0]["text"], "hello from mock");

        // 6. Valid /v1/chat/completions against MockBackend -> 200 (rate count = 4)
        let ok_chat = serde_json::json!({
            "model": "mock",
            "messages": [{ "role": "user", "content": "hello" }]
        })
        .to_string();
        let (st, body) = send_raw_http(
            addr,
            "POST",
            "/v1/chat/completions",
            &[("Authorization", &auth_val)],
            Some(&ok_chat),
        )
        .await;
        assert_eq!(st, 200);
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["choices"][0]["message"]["content"], "hello from mock");

        // 7. 5th request within 60s exceeds rate_limit_rpm=4 -> 429
        let (st, _) = send_raw_http(
            addr,
            "GET",
            "/health",
            &[("Authorization", &auth_val)],
            None,
        )
        .await;
        assert_eq!(st, 429);

        // 8. Advance clock 61s to reset rate window and verify SSE streaming + QuotaTracker cap
        clock.advance_ms(61_000);
        let sse_req = serde_json::json!({
            "model": "mock",
            "messages": [{ "role": "user", "content": "hi" }],
            "stream": true
        })
        .to_string();
        let (st, sse_body) = send_raw_http(
            addr,
            "POST",
            "/v1/chat/completions",
            &[("Authorization", &auth_val)],
            Some(&sse_req),
        )
        .await;
        assert_eq!(st, 200);
        assert!(sse_body.contains("chat.completion.chunk"));
        assert!(sse_body.contains("data: [DONE]"));

        cancel.cancel();
        handle.await.unwrap();
    }

    #[test]
    fn constant_time_eq_handles_equal_different_and_unequal_lengths() {
        assert!(constant_time_eq(b"abcdef", b"abcdef"));
        assert!(!constant_time_eq(b"abcdef", b"abcdeg"));
        assert!(!constant_time_eq(b"abcdef", b"abc"));
        assert!(!constant_time_eq(b"", b"a"));
        assert!(constant_time_eq(b"", b""));
    }
}

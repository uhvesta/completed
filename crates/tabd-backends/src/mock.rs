//! Deterministic `MockBackend` with latency profiles, seeded PRNG error injection,
//! scripted responses (by prompt hash, substring, or queue), and `Clock` integration.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::stream;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use sha2::{Digest, Sha256};
use tabd_core::{
    BackendCapabilities, Clock, FinishReason, ReasoningEffort, TokenUsage, VirtualClock,
};
use tokio_util::sync::CancellationToken;

use crate::adapter::{
    BackendAdapter, BackendError, BackendRequest, PromptPayload, StreamBox, StreamEvent,
    WarmRequest,
};

/// Latency and error-injection profile for [`MockBackend`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MockProfile {
    /// 100 ms TTFT, 250 tok/s, 0% error rate.
    Fast,
    /// 300 ms TTFT, 80 tok/s, 0% error rate.
    Slow,
    /// Explicit custom timing and error injection parameters.
    Custom {
        ttft_ms: u64,
        tokens_per_sec: f64,
        error_rate: f64,
    },
}

impl MockProfile {
    pub const fn ttft_ms(self) -> u64 {
        match self {
            Self::Fast => 100,
            Self::Slow => 300,
            Self::Custom { ttft_ms, .. } => ttft_ms,
        }
    }

    pub const fn tokens_per_sec(self) -> f64 {
        match self {
            Self::Fast => 250.0,
            Self::Slow => 80.0,
            Self::Custom { tokens_per_sec, .. } => tokens_per_sec,
        }
    }

    pub const fn error_rate(self) -> f64 {
        match self {
            Self::Fast | Self::Slow => 0.0,
            Self::Custom { error_rate, .. } => error_rate,
        }
    }

    /// Returns a [`MockProfile::Custom`] with the same timing and a new `error_rate` in `[0.0, 1.0]`.
    pub fn with_error_rate(self, error_rate: f64) -> Self {
        Self::Custom {
            ttft_ms: self.ttft_ms(),
            tokens_per_sec: self.tokens_per_sec(),
            error_rate: error_rate.clamp(0.0, 1.0),
        }
    }
}

/// A scripted completion outcome returned by [`MockBackend`].
#[derive(Debug, Clone, PartialEq)]
pub struct MockScriptedResponse {
    pub text: String,
    pub chunks: Vec<String>,
    pub finish_reason: FinishReason,
    pub usage: Option<TokenUsage>,
    pub cached_input_tokens: u64,
    pub error: Option<String>,
}

impl MockScriptedResponse {
    /// Creates a scripted successful response that streams `text` in small token-sized chunks.
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            chunks: Vec::new(),
            finish_reason: FinishReason::Stop,
            usage: None,
            cached_input_tokens: 0,
            error: None,
        }
    }

    /// Creates a scripted response with explicit chunk boundaries.
    pub fn with_chunks(chunks: Vec<String>) -> Self {
        let text = chunks.concat();
        Self {
            text,
            chunks,
            finish_reason: FinishReason::Stop,
            usage: None,
            cached_input_tokens: 0,
            error: None,
        }
    }

    /// Sets the terminal [`FinishReason`].
    pub fn with_finish_reason(mut self, reason: FinishReason) -> Self {
        self.finish_reason = reason;
        self
    }

    /// Overrides the reported [`TokenUsage`].
    pub fn with_usage(mut self, usage: TokenUsage) -> Self {
        self.usage = Some(usage);
        self
    }

    /// Sets cached input token count when `usage` is auto-computed.
    pub fn with_cached_input_tokens(mut self, cached: u64) -> Self {
        self.cached_input_tokens = cached;
        self
    }

    /// Causes matching requests to fail with [`BackendError::Injected`].
    pub fn injected_error(msg: impl Into<String>) -> Self {
        Self {
            text: String::new(),
            chunks: Vec::new(),
            finish_reason: FinishReason::Error,
            usage: None,
            cached_input_tokens: 0,
            error: Some(msg.into()),
        }
    }

    fn effective_chunks(&self) -> Vec<String> {
        if !self.chunks.is_empty() {
            return self.chunks.clone();
        }
        if self.text.is_empty() {
            return Vec::new();
        }
        // Split into ~4-char UTF-8 safe token-like chunks.
        let mut out = Vec::new();
        let mut current = String::new();
        for (idx, ch) in self.text.chars().enumerate() {
            current.push(ch);
            if (idx + 1) % 4 == 0 {
                out.push(std::mem::take(&mut current));
            }
        }
        if !current.is_empty() {
            out.push(current);
        }
        out
    }
}

/// Produces deterministic canonical text from a [`PromptPayload`] for hashing and matching.
pub fn canonical_prompt_text(payload: &PromptPayload) -> String {
    match payload {
        PromptPayload::RawText { prompt, .. } => prompt.clone(),
        PromptPayload::Fim {
            prefix,
            suffix,
            extra_chunks,
            ..
        } => {
            let mut s = String::new();
            for chunk in extra_chunks {
                s.push_str(&chunk.filename);
                s.push(':');
                s.push_str(&chunk.text);
                s.push('\n');
            }
            s.push_str(prefix);
            s.push_str("<|fim_hole|>");
            s.push_str(suffix);
            s
        }
        PromptPayload::Chat { messages, .. } => messages
            .iter()
            .map(|m| format!("{}:{}", m.role.as_str(), m.content))
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

/// Computes lowercase SHA-256 hex digest of a [`PromptPayload`]'s canonical text.
pub fn prompt_sha256_hex(payload: &PromptPayload) -> String {
    hash_str_hex(&canonical_prompt_text(payload))
}

/// Computes lowercase SHA-256 hex digest of a string.
pub fn hash_str_hex(text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    hex::encode(hasher.finalize())
}

fn estimate_tokens(text: &str) -> u64 {
    let chars = text.chars().count();
    if chars == 0 {
        0
    } else {
        (chars as u64).div_ceil(4)
    }
}

#[derive(Default)]
struct ScriptState {
    by_hash: HashMap<String, MockScriptedResponse>,
    by_substring: Vec<(String, MockScriptedResponse)>,
    queue: VecDeque<MockScriptedResponse>,
    default_response: Option<MockScriptedResponse>,
    warmed_hashes: HashSet<String>,
    total_usage: TokenUsage,
    recorded_hashes: Vec<String>,
    recorded_efforts: Vec<Option<ReasoningEffort>>,
}

/// Deterministic in-memory [`BackendAdapter`] for tests, benchmarks, and trace replay.
pub struct MockBackend {
    profile: MockProfile,
    clock: Arc<dyn Clock>,
    virtual_clock: Option<Arc<VirtualClock>>,
    real_sleep: bool,
    capabilities: BackendCapabilities,
    rng: Mutex<StdRng>,
    state: Arc<Mutex<ScriptState>>,
    healthy: AtomicBool,
    requests_count: AtomicU64,
    warm_count: AtomicU64,
}

impl MockBackend {
    /// Creates a new [`MockBackend`] using `clock` (sleeping via Tokio timers when
    /// `profile.ttft_ms() > 0`).
    pub fn new(profile: MockProfile, seed: u64, clock: Arc<dyn Clock>) -> Self {
        Self {
            profile,
            clock,
            virtual_clock: None,
            real_sleep: true,
            capabilities: BackendCapabilities::mock(),
            rng: Mutex::new(StdRng::seed_from_u64(seed)),
            state: Arc::new(Mutex::new(ScriptState::default())),
            healthy: AtomicBool::new(true),
            requests_count: AtomicU64::new(0),
            warm_count: AtomicU64::new(0),
        }
    }

    /// Creates a [`MockBackend`] bound directly to a [`VirtualClock`]; simulated TTFT and
    /// token delays advance `vclock` deterministically without wall-clock sleeping.
    pub fn with_virtual_clock(
        profile: MockProfile,
        seed: u64,
        vclock: Arc<VirtualClock>,
    ) -> Self {
        let clock: Arc<dyn Clock> = vclock.clone();
        Self {
            profile,
            clock,
            virtual_clock: Some(vclock),
            real_sleep: false,
            capabilities: BackendCapabilities::mock(),
            rng: Mutex::new(StdRng::seed_from_u64(seed)),
            state: Arc::new(Mutex::new(ScriptState::default())),
            healthy: AtomicBool::new(true),
            requests_count: AtomicU64::new(0),
            warm_count: AtomicU64::new(0),
        }
    }

    /// Overrides the advertised [`BackendCapabilities`].
    pub fn with_capabilities(mut self, caps: BackendCapabilities) -> Self {
        self.capabilities = caps;
        self
    }

    /// Enables or disables real `tokio::time::sleep` latency simulation.
    pub fn with_real_sleep(mut self, enabled: bool) -> Self {
        self.real_sleep = enabled;
        self
    }

    /// Registers a scripted response keyed by exact SHA-256 hex digest of canonical prompt text.
    pub fn script_by_hash(
        &self,
        sha256_hex: impl Into<String>,
        response: MockScriptedResponse,
    ) -> &Self {
        let mut guard = self.state.lock().expect("mock state mutex poisoned");
        guard.by_hash.insert(sha256_hex.into(), response);
        self
    }

    /// Registers a scripted response keyed by exact canonical prompt string (hashed via SHA-256).
    pub fn script_by_prompt(
        &self,
        prompt_text: &str,
        response: MockScriptedResponse,
    ) -> &Self {
        self.script_by_hash(hash_str_hex(prompt_text), response)
    }

    /// Registers a scripted response triggered whenever canonical prompt text contains `substr`.
    pub fn script_by_substring(
        &self,
        substr: impl Into<String>,
        response: MockScriptedResponse,
    ) -> &Self {
        let mut guard = self.state.lock().expect("mock state mutex poisoned");
        guard.by_substring.push((substr.into(), response));
        self
    }

    /// Appends a scripted response to the FIFO queue (used after hash/substring lookup).
    pub fn push_queued_response(&self, response: MockScriptedResponse) -> &Self {
        let mut guard = self.state.lock().expect("mock state mutex poisoned");
        guard.queue.push_back(response);
        self
    }

    /// Sets the fallback response returned when no hash, substring, or queued item matches.
    pub fn set_default_response(&self, response: MockScriptedResponse) -> &Self {
        let mut guard = self.state.lock().expect("mock state mutex poisoned");
        guard.default_response = Some(response);
        self
    }

    /// Controls whether [`BackendAdapter::health_check`] succeeds or fails.
    pub fn set_healthy(&self, healthy: bool) {
        self.healthy.store(healthy, Ordering::SeqCst);
    }

    /// Total `stream_complete` calls received.
    pub fn request_count(&self) -> u64 {
        self.requests_count.load(Ordering::SeqCst)
    }

    /// Total `warm_cache` calls received.
    pub fn warm_count(&self) -> u64 {
        self.warm_count.load(Ordering::SeqCst)
    }

    /// Snapshot of cumulative [`TokenUsage`] across completed mock streams and warms.
    pub fn accumulated_usage(&self) -> TokenUsage {
        self.state
            .lock()
            .expect("mock state mutex poisoned")
            .total_usage
            .clone()
    }

    /// Returns the list of prompt SHA-256 hex digests seen by `stream_complete`.
    pub fn recorded_prompt_hashes(&self) -> Vec<String> {
        self.state
            .lock()
            .expect("mock state mutex poisoned")
            .recorded_hashes
            .clone()
    }

    /// Returns the list of `reasoning_effort` values seen by `stream_complete`.
    pub fn recorded_reasoning_efforts(&self) -> Vec<Option<ReasoningEffort>> {
        self.state
            .lock()
            .expect("mock state mutex poisoned")
            .recorded_efforts
            .clone()
    }

    /// Current timestamp from the bound [`Clock`].
    pub fn now_ms(&self) -> u64 {
        self.clock.now_ms()
    }

    fn should_inject_error(&self) -> bool {
        let rate = self.profile.error_rate();
        if rate <= 0.0 {
            return false;
        }
        if rate >= 1.0 {
            return true;
        }
        let mut rng = self.rng.lock().expect("mock rng mutex poisoned");
        rng.gen::<f64>() < rate
    }
}

async fn wait_simulated_ms(
    ms: u64,
    vclock: Option<&VirtualClock>,
    real_sleep: bool,
    cancel: &CancellationToken,
) -> Result<(), BackendError> {
    if cancel.is_cancelled() {
        return Err(BackendError::Cancelled);
    }
    if ms == 0 {
        return Ok(());
    }
    if let Some(vc) = vclock {
        vc.advance_ms(ms);
        tokio::task::yield_now().await;
        if cancel.is_cancelled() {
            return Err(BackendError::Cancelled);
        }
        return Ok(());
    }
    if real_sleep {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(BackendError::Cancelled),
            _ = tokio::time::sleep(Duration::from_millis(ms)) => {}
        }
    }
    Ok(())
}

struct MockStreamState {
    chunks: Vec<String>,
    idx: usize,
    ttft_ms: u64,
    chunk_delay_ms: u64,
    first_chunk_pending: bool,
    finish_reason: FinishReason,
    usage: TokenUsage,
    vclock: Option<Arc<VirtualClock>>,
    real_sleep: bool,
    cancel: CancellationToken,
    state: Arc<Mutex<ScriptState>>,
    done: bool,
}

#[async_trait]
impl BackendAdapter for MockBackend {
    fn id(&self) -> &str {
        "mock"
    }

    fn is_local(&self) -> bool {
        true
    }

    fn endpoint_summary(&self) -> &str {
        "mock://in-memory"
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
        self.requests_count.fetch_add(1, Ordering::SeqCst);

        if self.should_inject_error() {
            return Err(BackendError::Injected(
                "seeded PRNG error injection triggered".to_owned(),
            ));
        }

        let canonical = canonical_prompt_text(&req.payload);
        let prompt_hash = hash_str_hex(&canonical);
        let _start_ts = self.clock.now_ms();

        let scripted = {
            let mut guard = self.state.lock().expect("mock state mutex poisoned");
            guard.recorded_hashes.push(prompt_hash.clone());
            guard.recorded_efforts.push(req.reasoning_effort);
            if let Some(resp) = guard.by_hash.get(&prompt_hash) {
                resp.clone()
            } else if let Some((_, resp)) = guard
                .by_substring
                .iter()
                .find(|(sub, _)| canonical.contains(sub.as_str()))
            {
                resp.clone()
            } else if let Some(resp) = guard.queue.pop_front() {
                resp
            } else if let Some(resp) = &guard.default_response {
                resp.clone()
            } else {
                MockScriptedResponse::text("NO_EDIT")
            }
        };

        if let Some(err_msg) = scripted.error {
            return Err(BackendError::Injected(err_msg));
        }

        let chunks = scripted.effective_chunks();
        let was_warmed = {
            let guard = self.state.lock().expect("mock state mutex poisoned");
            guard.warmed_hashes.contains(&prompt_hash)
        };

        let usage = if let Some(u) = scripted.usage {
            u
        } else {
            let input_tokens = estimate_tokens(&canonical);
            let output_tokens = estimate_tokens(&scripted.text);
            let cached_input_tokens = if scripted.cached_input_tokens > 0 {
                scripted.cached_input_tokens.min(input_tokens)
            } else if was_warmed {
                input_tokens
            } else {
                0
            };
            TokenUsage {
                input_tokens,
                cached_input_tokens,
                cache_write_tokens: 0,
                output_tokens,
                billing_multiplier: None,
                provider_cost_units: None,
            }
        };

        let tps = self.profile.tokens_per_sec().max(1.0);
        let chunk_delay_ms = ((1000.0 / tps).round() as u64).max(1);

        let initial = MockStreamState {
            chunks,
            idx: 0,
            ttft_ms: self.profile.ttft_ms(),
            chunk_delay_ms,
            first_chunk_pending: true,
            finish_reason: scripted.finish_reason,
            usage,
            vclock: self.virtual_clock.clone(),
            real_sleep: self.real_sleep,
            cancel,
            state: self.state.clone(),
            done: false,
        };

        Ok(Box::pin(stream::unfold(initial, |mut st| async move {
            if st.done {
                return None;
            }
            if st.cancel.is_cancelled() {
                st.done = true;
                return Some((Err(BackendError::Cancelled), st));
            }

            if st.idx < st.chunks.len() {
                let delay = if st.first_chunk_pending {
                    st.first_chunk_pending = false;
                    st.ttft_ms
                } else {
                    st.chunk_delay_ms
                };

                if let Err(err) =
                    wait_simulated_ms(delay, st.vclock.as_deref(), st.real_sleep, &st.cancel).await
                {
                    st.done = true;
                    return Some((Err(err), st));
                }

                let delta = st.chunks[st.idx].clone();
                st.idx += 1;
                return Some((Ok(StreamEvent::TextDelta(delta)), st));
            }

            if st.first_chunk_pending {
                st.first_chunk_pending = false;
                if let Err(err) = wait_simulated_ms(
                    st.ttft_ms,
                    st.vclock.as_deref(),
                    st.real_sleep,
                    &st.cancel,
                )
                .await
                {
                    st.done = true;
                    return Some((Err(err), st));
                }
            }

            st.done = true;
            {
                let mut guard = st.state.lock().expect("mock state mutex poisoned");
                guard.total_usage.input_tokens = guard
                    .total_usage
                    .input_tokens
                    .saturating_add(st.usage.input_tokens);
                guard.total_usage.cached_input_tokens = guard
                    .total_usage
                    .cached_input_tokens
                    .saturating_add(st.usage.cached_input_tokens);
                guard.total_usage.cache_write_tokens = guard
                    .total_usage
                    .cache_write_tokens
                    .saturating_add(st.usage.cache_write_tokens);
                guard.total_usage.output_tokens = guard
                    .total_usage
                    .output_tokens
                    .saturating_add(st.usage.output_tokens);
            }

            Some((
                Ok(StreamEvent::Completed {
                    finish_reason: st.finish_reason,
                    usage: st.usage.clone(),
                }),
                st,
            ))
        })))
    }

    async fn warm_cache(
        &self,
        req: WarmRequest,
        cancel: CancellationToken,
    ) -> Result<Option<TokenUsage>, BackendError> {
        if cancel.is_cancelled() {
            return Err(BackendError::Cancelled);
        }
        self.warm_count.fetch_add(1, Ordering::SeqCst);

        let canonical = canonical_prompt_text(&req.payload);
        let hash = hash_str_hex(&canonical);
        let tokens = estimate_tokens(&canonical);

        let mut guard = self.state.lock().expect("mock state mutex poisoned");
        let already_warmed = !guard.warmed_hashes.insert(hash);
        let usage = TokenUsage {
            input_tokens: tokens,
            cached_input_tokens: if already_warmed { tokens } else { 0 },
            cache_write_tokens: 0,
            output_tokens: 0,
            billing_multiplier: None,
            provider_cost_units: None,
        };
        guard.total_usage.input_tokens = guard.total_usage.input_tokens.saturating_add(tokens);
        guard.total_usage.cached_input_tokens = guard
            .total_usage
            .cached_input_tokens
            .saturating_add(usage.cached_input_tokens);

        Ok(Some(usage))
    }

    async fn health_check(&self) -> Result<(), BackendError> {
        if self.healthy.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(BackendError::HealthCheckFailed(
                "mock backend marked unhealthy".to_owned(),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::ChatMessage;
    use futures_util::StreamExt;
    use tabd_core::{ModelTier, PromptFormat, RequestId, SystemClock};

    fn raw_req(id: u64, prompt: &str) -> BackendRequest {
        BackendRequest {
            request_id: RequestId(id),
            tier: ModelTier::Fast,
            format: PromptFormat::Zeta2_1,
            payload: PromptPayload::RawText {
                prompt: prompt.to_owned(),
                stop: Vec::new(),
            },
            max_tokens: 160,
            temperature: 0.0,
            required_prefix: None,
            workspace_session_id: "ws-mock".to_owned(),
            reasoning_effort: None,
        }
    }

    #[tokio::test]
    async fn mock_virtual_clock_streaming_script_lookup_and_usage_accounting() {
        let vclock = Arc::new(VirtualClock::new(10_000));
        let mock = MockBackend::with_virtual_clock(MockProfile::Fast, 42, vclock.clone());

        // 1) Hash-matched response
        mock.script_by_prompt(
            "exact prompt",
            MockScriptedResponse::text("let answer = 42;"),
        );
        // 2) Substring-matched response
        mock.script_by_substring(
            "rename_target",
            MockScriptedResponse::with_chunks(vec!["foo".to_owned(), "_v2".to_owned()]),
        );
        // 3) Queued response
        mock.push_queued_response(MockScriptedResponse::text("queued_edit"));

        // Warm cache for "exact prompt" so subsequent request reports cached_input_tokens
        let warm_usage = mock
            .warm_cache(
                WarmRequest {
                    payload: PromptPayload::RawText {
                        prompt: "exact prompt".to_owned(),
                        stop: Vec::new(),
                    },
                    workspace_session_id: "ws-mock".to_owned(),
                },
                CancellationToken::new(),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(warm_usage.input_tokens, 3);
        assert_eq!(warm_usage.cached_input_tokens, 0);

        let mut stream = mock
            .stream_complete(raw_req(1, "exact prompt"), CancellationToken::new())
            .await
            .unwrap();
        let mut out = String::new();
        let mut completed_usage = None;
        while let Some(ev) = stream.next().await {
            match ev.unwrap() {
                StreamEvent::TextDelta(d) => out.push_str(&d),
                StreamEvent::Completed { usage, .. } => completed_usage = Some(usage),
            }
        }
        assert_eq!(out, "let answer = 42;");
        let u = completed_usage.unwrap();
        assert_eq!(u.input_tokens, 3);
        assert_eq!(u.cached_input_tokens, 3);
        assert_eq!(u.output_tokens, 4);
        // VirtualClock advanced by TTFT (100ms) + 3 subsequent chunks * 4ms = 112ms
        assert_eq!(vclock.now_ms(), 10_112);

        // Substring match
        let mut s2 = mock
            .stream_complete(raw_req(2, "prefix rename_target suffix"), CancellationToken::new())
            .await
            .unwrap();
        let mut out2 = String::new();
        while let Some(ev) = s2.next().await {
            if let StreamEvent::TextDelta(d) = ev.unwrap() {
                out2.push_str(&d);
            }
        }
        assert_eq!(out2, "foo_v2");

        // Queued match
        let mut s3 = mock
            .stream_complete(raw_req(3, "unmatched"), CancellationToken::new())
            .await
            .unwrap();
        let mut out3 = String::new();
        while let Some(ev) = s3.next().await {
            if let StreamEvent::TextDelta(d) = ev.unwrap() {
                out3.push_str(&d);
            }
        }
        assert_eq!(out3, "queued_edit");

        // Default fallback
        let mut s4 = mock
            .stream_complete(raw_req(4, "unmatched 2"), CancellationToken::new())
            .await
            .unwrap();
        let mut out4 = String::new();
        while let Some(ev) = s4.next().await {
            if let StreamEvent::TextDelta(d) = ev.unwrap() {
                out4.push_str(&d);
            }
        }
        assert_eq!(out4, "NO_EDIT");
        assert_eq!(mock.request_count(), 4);
        assert_eq!(mock.warm_count(), 1);
        assert!(mock.accumulated_usage().output_tokens > 0);
    }

    #[tokio::test]
    async fn mock_deterministic_error_injection_and_cancellation() {
        let vclock = Arc::new(VirtualClock::new(0));
        let profile = MockProfile::Slow.with_error_rate(0.5);
        assert_eq!(profile.ttft_ms(), 300);
        assert_eq!(profile.tokens_per_sec(), 80.0);

        let m1 = MockBackend::with_virtual_clock(profile, 999, vclock.clone());
        let m2 = MockBackend::with_virtual_clock(profile, 999, vclock.clone());

        let mut seq1 = Vec::new();
        let mut seq2 = Vec::new();
        for i in 0..10 {
            seq1.push(
                m1.stream_complete(raw_req(i, "p"), CancellationToken::new())
                    .await
                    .is_err(),
            );
            seq2.push(
                m2.stream_complete(raw_req(i, "p"), CancellationToken::new())
                    .await
                    .is_err(),
            );
        }
        assert_eq!(seq1, seq2);
        assert!(seq1.iter().any(|&e| e));
        assert!(seq1.iter().any(|&e| !e));

        // Mid-stream cancellation with SystemClock + real sleep disabled or zero TTFT
        let sys_mock = MockBackend::new(
            MockProfile::Custom {
                ttft_ms: 0,
                tokens_per_sec: 1000.0,
                error_rate: 0.0,
            },
            1,
            Arc::new(SystemClock::new()),
        );
        sys_mock.set_default_response(MockScriptedResponse::with_chunks(vec![
            "a".to_owned(),
            "b".to_owned(),
            "c".to_owned(),
        ]));

        let cancel = CancellationToken::new();
        let mut stream = sys_mock
            .stream_complete(
                BackendRequest {
                    request_id: RequestId(99),
                    tier: ModelTier::Fast,
                    format: PromptFormat::MarkerChat,
                    payload: PromptPayload::Chat {
                        messages: vec![ChatMessage::user("hi")],
                        predicted_output: None,
                        stop: Vec::new(),
                        session_id: "s".to_owned(),
                    },
                    max_tokens: 64,
                    temperature: 0.0,
                    required_prefix: None,
                    workspace_session_id: "s".to_owned(),
                    reasoning_effort: None,
                },
                cancel.clone(),
            )
            .await
            .unwrap();

        let first = stream.next().await.unwrap().unwrap();
        assert_eq!(first, StreamEvent::TextDelta("a".to_owned()));
        cancel.cancel();
        let second = stream.next().await.unwrap();
        assert!(matches!(second, Err(BackendError::Cancelled)));

        sys_mock.set_healthy(false);
        assert!(matches!(
            sys_mock.health_check().await,
            Err(BackendError::HealthCheckFailed(_))
        ));
    }
}

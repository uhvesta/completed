//! Trait inversion for trace emission so `tabd-engine` stays decoupled from `tabd-eval`.

use serde::{Deserialize, Serialize};

use crate::capabilities::PromptFormat;
use crate::document::{AppliedDelta, ByteOffset, DocumentUri};
use crate::types::{
    DiagnosticItem, EditSource, ModelTier, Outcome, PlanId, RequestId, Suggestion, SuggestionId,
    TokenUsage,
};

/// Sink receiving structured daemon telemetry records.
pub trait TraceSink: Send + Sync {
    fn record(&self, rec: TraceRecord);
}

/// No-op [`TraceSink`] used when tracing is disabled or in unit tests.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopTraceSink;

impl TraceSink for NoopTraceSink {
    fn record(&self, _rec: TraceRecord) {}
}

/// Timestamped trace entry emitted by the daemon and protocol layer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TraceRecord {
    pub ts_ms: u64,
    pub session_id: String,
    pub workspace_hash: String,
    pub kind: TraceEventKind,
}

/// All trace event kinds recorded for replay, benchmarking, and local filter training.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
pub enum TraceEventKind {
    DocOpen {
        uri: DocumentUri,
        language_id: String,
        version: i64,
        sha256_hex: String,
    },
    DocChange {
        uri: DocumentUri,
        version: i64,
        delta: AppliedDelta,
        source: EditSource,
    },
    CursorMove {
        uri: DocumentUri,
        offset: ByteOffset,
        line: u32,
    },
    Diagnostic {
        uri: DocumentUri,
        diagnostics: Vec<DiagnosticItem>,
    },
    Request {
        request_id: RequestId,
        tier: ModelTier,
        format: PromptFormat,
        backend_id: String,
        cache_hit: bool,
        prompt_redacted: Option<String>,
    },
    SuggestionShown {
        suggestion: Suggestion,
        latency_ms: u64,
    },
    Outcome(Outcome),
    RetainedCheck {
        suggestion_id: SuggestionId,
        uri: DocumentUri,
        accepted_chars: usize,
        retained_chars: usize,
        elapsed_ms: u64,
    },
    PlanEvent {
        plan_id: PlanId,
        event: String,
        step_index: Option<usize>,
        detail: Option<String>,
    },
    QuotaUsage {
        backend_id: String,
        #[serde(default)]
        model: String,
        #[serde(default)]
        role: String,
        #[serde(default)]
        language: Option<String>,
        usage: TokenUsage,
        #[serde(default)]
        cost_usd: f64,
        #[serde(default)]
        cache_savings_usd: f64,
        #[serde(default)]
        latency_ms: Option<u64>,
        #[serde(default)]
        is_cache_hit: bool,
        requests_in_hour: u32,
        tokens_today: u64,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::{ByteRange, LineRange};
    use crate::types::{
        DiagnosticSeverity, PresentationMode, SuggestionKind, SuggestionOrigin, TextPatch,
    };

    #[test]
    fn trace_record_variants_roundtrip_json() {
        let sink = NoopTraceSink;
        let records = vec![
            TraceRecord {
                ts_ms: 100,
                session_id: "s1".into(),
                workspace_hash: "ws".into(),
                kind: TraceEventKind::DocOpen {
                    uri: DocumentUri::from("file:///a.rs"),
                    language_id: "rust".into(),
                    version: 1,
                    sha256_hex: "00".into(),
                },
            },
            TraceRecord {
                ts_ms: 101,
                session_id: "s1".into(),
                workspace_hash: "ws".into(),
                kind: TraceEventKind::DocChange {
                    uri: DocumentUri::from("file:///a.rs"),
                    version: 2,
                    delta: AppliedDelta {
                        byte_range: ByteRange::new(ByteOffset(0), ByteOffset(0)),
                        old_line_range: LineRange::new(0, 1),
                        new_line_range: LineRange::new(0, 1),
                        removed_text: String::new(),
                        inserted_text: "x".into(),
                        cursor_hint: ByteOffset(1),
                    },
                    source: EditSource::User,
                },
            },
            TraceRecord {
                ts_ms: 102,
                session_id: "s1".into(),
                workspace_hash: "ws".into(),
                kind: TraceEventKind::CursorMove {
                    uri: DocumentUri::from("file:///a.rs"),
                    offset: ByteOffset(1),
                    line: 0,
                },
            },
            TraceRecord {
                ts_ms: 103,
                session_id: "s1".into(),
                workspace_hash: "ws".into(),
                kind: TraceEventKind::Diagnostic {
                    uri: DocumentUri::from("file:///a.rs"),
                    diagnostics: vec![DiagnosticItem {
                        uri: DocumentUri::from("file:///a.rs"),
                        line_range: LineRange::new(0, 1),
                        byte_range: None,
                        severity: DiagnosticSeverity::Error,
                        message: "err".into(),
                        source: Some("rustc".into()),
                        code: Some("E0001".into()),
                    }],
                },
            },
            TraceRecord {
                ts_ms: 104,
                session_id: "s1".into(),
                workspace_hash: "ws".into(),
                kind: TraceEventKind::Request {
                    request_id: RequestId(7),
                    tier: ModelTier::Fast,
                    format: PromptFormat::Zeta2_1,
                    backend_id: "ollama".into(),
                    cache_hit: false,
                    prompt_redacted: Some("<REDACTED:AWS_ACCESS_KEY>".into()),
                },
            },
            TraceRecord {
                ts_ms: 105,
                session_id: "s1".into(),
                workspace_hash: "ws".into(),
                kind: TraceEventKind::SuggestionShown {
                    suggestion: Suggestion {
                        id: SuggestionId(9),
                        kind: SuggestionKind::Completion,
                        presentation: PresentationMode::GhostText,
                        uri: DocumentUri::from("file:///a.rs"),
                        base_version: 2,
                        base_sha256: [1; 32],
                        patches: vec![TextPatch {
                            byte_range: ByteRange::new(ByteOffset(1), ByteOffset(1)),
                            old_text: String::new(),
                            new_text: "y".into(),
                            word_segments: vec!["y".into()],
                        }],
                        cursor_target: Some(ByteOffset(2)),
                        tier: ModelTier::Fast,
                        origin: SuggestionOrigin::Fresh,
                        accept_prob: Some(0.8),
                        safety_flags: vec![],
                        plan_ref: None,
                        created_ts_ms: 105,
                    },
                    latency_ms: 42,
                },
            },
            TraceRecord {
                ts_ms: 106,
                session_id: "s1".into(),
                workspace_hash: "ws".into(),
                kind: TraceEventKind::Outcome(Outcome::Accepted {
                    suggestion_id: SuggestionId(9),
                    ts_ms: 106,
                }),
            },
            TraceRecord {
                ts_ms: 107,
                session_id: "s1".into(),
                workspace_hash: "ws".into(),
                kind: TraceEventKind::RetainedCheck {
                    suggestion_id: SuggestionId(9),
                    uri: DocumentUri::from("file:///a.rs"),
                    accepted_chars: 1,
                    retained_chars: 1,
                    elapsed_ms: 300_000,
                },
            },
            TraceRecord {
                ts_ms: 108,
                session_id: "s1".into(),
                workspace_hash: "ws".into(),
                kind: TraceEventKind::PlanEvent {
                    plan_id: PlanId(3),
                    event: "created".into(),
                    step_index: Some(0),
                    detail: None,
                },
            },
            TraceRecord {
                ts_ms: 109,
                session_id: "s1".into(),
                workspace_hash: "ws".into(),
                kind: TraceEventKind::QuotaUsage {
                    backend_id: "copilot".into(),
                    model: "claude-haiku-5-5".into(),
                    role: "fast".into(),
                    language: Some("rust".into()),
                    usage: TokenUsage {
                        input_tokens: 100,
                        cached_input_tokens: 50,
                        cache_write_tokens: 10,
                        output_tokens: 20,
                        billing_multiplier: Some(1.0),
                        provider_cost_units: None,
                    },
                    cost_usd: 0.00015,
                    cache_savings_usd: 0.000045,
                    latency_ms: Some(120),
                    is_cache_hit: true,
                    requests_in_hour: 1,
                    tokens_today: 120,
                },
            },
        ];

        for rec in records {
            sink.record(rec.clone());
            let json = serde_json::to_string(&rec).unwrap();
            let decoded: TraceRecord = serde_json::from_str(&json).unwrap();
            assert_eq!(rec, decoded);
        }
    }

    #[test]
    fn legacy_quota_usage_jsonl_deserializes_with_defaults() {
        let legacy_json = r#"{"ts_ms":109,"session_id":"s1","workspace_hash":"ws","kind":{"event":"quota_usage","data":{"backend_id":"copilot","usage":{"input_tokens":100,"cached_input_tokens":50,"output_tokens":20,"billing_multiplier":1.0,"provider_cost_units":null},"requests_in_hour":1,"tokens_today":120}}}"#;
        let rec: TraceRecord = serde_json::from_str(legacy_json).unwrap();
        match rec.kind {
            TraceEventKind::QuotaUsage {
                backend_id,
                model,
                role,
                language,
                usage,
                cost_usd,
                cache_savings_usd,
                latency_ms,
                is_cache_hit,
                requests_in_hour,
                tokens_today,
            } => {
                assert_eq!(backend_id, "copilot");
                assert_eq!(model, "");
                assert_eq!(role, "");
                assert_eq!(language, None);
                assert_eq!(usage.cache_write_tokens, 0);
                assert_eq!(cost_usd, 0.0);
                assert_eq!(cache_savings_usd, 0.0);
                assert_eq!(latency_ms, None);
                assert!(!is_cache_hit);
                assert_eq!(requests_in_hour, 1);
                assert_eq!(tokens_today, 120);
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }
}

use std::collections::HashSet;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use chrono::{Duration as ChronoDuration, Utc};
use tabd_backends::{MockBackend, MockProfile, MockScriptedResponse};
use tabd_core::{
    AppliedDelta, ByteOffset, ByteRange, Config, DiagnosticItem, DiagnosticSeverity, Document,
    DocumentUri, EditSource, IgnorePolicy, LineRange, ModelTier, Outcome, PresentationMode,
    PromptFormat, RequestId, Suggestion, SuggestionId, SuggestionKind, SuggestionOrigin, TextPatch,
    TraceEventKind, TraceRecord, TraceSink, VirtualClock, DEFAULT_MAX_FILE_BYTES,
};
use tabd_eval::{
    export_traces, extract_training_examples, generate_lora_recipe, generate_span_200_suite,
    generate_synthetic_traces, load_bench_dataset, purge_traces, read_traces, run_bench,
    run_replay, script_mock_for_bench_cases, synthetic_mock_backend, EvalError, ExportFormat,
    FilterTrainer, JsonlTraceLog, TrainConfig,
};

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "tabd_eval_test_{name}_{}_{}",
            std::process::id(),
            seq
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn sample_suggestion(
    id: u64,
    uri: &DocumentUri,
    range: ByteRange,
    old_text: &str,
    new_text: &str,
    origin: SuggestionOrigin,
    tier: ModelTier,
) -> Suggestion {
    Suggestion {
        id: SuggestionId(id),
        kind: SuggestionKind::Edit,
        presentation: PresentationMode::InlineDiff,
        uri: uri.clone(),
        base_version: 1,
        base_sha256: [0; 32],
        patches: vec![TextPatch {
            byte_range: range,
            old_text: old_text.to_owned(),
            new_text: new_text.to_owned(),
            word_segments: vec![new_text.to_owned()],
        }],
        cursor_target: Some(ByteOffset(range.start.0 + new_text.len())),
        tier,
        origin,
        accept_prob: None,
        safety_flags: Vec::new(),
        plan_ref: None,
        created_ts_ms: 1_000,
    }
}

// ============================================================================
// 1. JsonlTraceLog: redaction, ignore filtering, 0600 perms, disabled, purge
// ============================================================================

#[test]
fn trace_log_redacts_secrets_filters_ignored_enforces_0600_and_reads() {
    let tmp = TempDir::new("trace_log");
    let ws_dir = tmp.0.join("workspace");
    fs::create_dir_all(&ws_dir).unwrap();
    fs::write(ws_dir.join(".tabdignore"), "secret_notes/\n").unwrap();

    let trace_dir = tmp.0.join("traces");
    let ignore = IgnorePolicy::new(
        Some(&ws_dir),
        &["*.secret.rs".to_owned()],
        DEFAULT_MAX_FILE_BYTES,
    )
    .unwrap();
    let sink = JsonlTraceLog::new(
        trace_dir.clone(),
        true,
        ignore,
        Arc::new(tabd_core::DefaultSecretGuard::new()),
    );

    let now_ms = Utc::now().timestamp_millis() as u64;
    let ws_hash = "ws1234";

    // Ignored files: .env, Cargo.lock, .tabdignore dir, extra glob
    for ignored_uri in [
        format!("file://{}/.env", ws_dir.display()),
        format!("file://{}/Cargo.lock", ws_dir.display()),
        format!("file://{}/secret_notes/keys.txt", ws_dir.display()),
        format!("file://{}/src/db.secret.rs", ws_dir.display()),
    ] {
        sink.record(TraceRecord {
            ts_ms: now_ms,
            session_id: "s1".into(),
            workspace_hash: ws_hash.into(),
            kind: TraceEventKind::DocOpen {
                uri: DocumentUri::from(ignored_uri.as_str()),
                language_id: "text".into(),
                version: 1,
                sha256_hex: "00".into(),
            },
        });
    }

    // Valid file containing secret literals in DocChange, Request, SuggestionShown, Diagnostic, PlanEvent
    let main_uri = DocumentUri::from(format!("file://{}/src/main.rs", ws_dir.display()));
    sink.record(TraceRecord {
        ts_ms: now_ms,
        session_id: "s1".into(),
        workspace_hash: ws_hash.into(),
        kind: TraceEventKind::DocOpen {
            uri: main_uri.clone(),
            language_id: "rust".into(),
            version: 1,
            sha256_hex: "aa".into(),
        },
    });
    sink.record(TraceRecord {
        ts_ms: now_ms + 10,
        session_id: "s1".into(),
        workspace_hash: ws_hash.into(),
        kind: TraceEventKind::DocChange {
            uri: main_uri.clone(),
            version: 2,
            delta: AppliedDelta {
                byte_range: ByteRange::new(ByteOffset(0), ByteOffset(0)),
                old_line_range: LineRange::new(0, 1),
                new_line_range: LineRange::new(0, 1),
                removed_text: String::new(),
                inserted_text: "let aws = \"AKIAIOSFODNN7EXAMPLE\";".into(),
                cursor_hint: ByteOffset(34),
            },
            source: EditSource::User,
        },
    });
    sink.record(TraceRecord {
        ts_ms: now_ms + 20,
        session_id: "s1".into(),
        workspace_hash: ws_hash.into(),
        kind: TraceEventKind::Request {
            request_id: RequestId(1),
            tier: ModelTier::Fast,
            format: PromptFormat::Zeta2_1,
            backend_id: "mock".into(),
            cache_hit: false,
            prompt_redacted: Some(
                "connect postgres://admin:supersecretpw@db.example.com:5432/prod".into(),
            ),
        },
    });

    let today_str = Utc::now().date_naive().format("%Y-%m-%d").to_string();
    let expected_file = trace_dir.join(ws_hash).join(format!("{today_str}.jsonl"));
    assert!(expected_file.is_file(), "daily JSONL file should exist");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&expected_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "trace file must have 0600 permissions");
    }

    let raw_disk = fs::read_to_string(&expected_file).unwrap();
    assert!(!raw_disk.contains("AKIAIOSFODNN7EXAMPLE"));
    assert!(!raw_disk.contains("supersecretpw"));
    assert!(raw_disk.contains("<REDACTED:AWS_ACCESS_KEY>"));
    assert!(raw_disk.contains("<REDACTED:CREDENTIALED_URI>"));

    let read_from_file = read_traces(&expected_file).unwrap();
    assert_eq!(read_from_file.len(), 3);
    let read_from_dir = read_traces(&trace_dir).unwrap();
    assert_eq!(read_from_dir.len(), 3);
}

#[test]
fn trace_log_disabled_is_noop_and_purge_works() {
    let tmp = TempDir::new("trace_purge");
    let trace_dir = tmp.0.join("traces");

    // Disabled trace sink writes nothing
    let disabled = JsonlTraceLog::with_defaults(trace_dir.clone(), false).unwrap();
    disabled.record(TraceRecord {
        ts_ms: Utc::now().timestamp_millis() as u64,
        session_id: "s1".into(),
        workspace_hash: "ws".into(),
        kind: TraceEventKind::DocOpen {
            uri: DocumentUri::from("file:///a.rs"),
            language_id: "rust".into(),
            version: 1,
            sha256_hex: "00".into(),
        },
    });
    assert!(!trace_dir.exists());

    // Write one old file (45 days ago) and one recent file (today)
    let enabled = JsonlTraceLog::with_defaults(trace_dir.clone(), true).unwrap();
    let now = Utc::now();
    let old_ts = (now - ChronoDuration::days(45)).timestamp_millis() as u64;
    let new_ts = now.timestamp_millis() as u64;

    for ts in [old_ts, new_ts] {
        enabled.record(TraceRecord {
            ts_ms: ts,
            session_id: "s1".into(),
            workspace_hash: "ws_purge".into(),
            kind: TraceEventKind::DocOpen {
                uri: DocumentUri::from("file:///a.rs"),
                language_id: "rust".into(),
                version: 1,
                sha256_hex: "00".into(),
            },
        });
    }

    let report_30 = purge_traces(&trace_dir, Some(30), false).unwrap();
    assert_eq!(report_30.files_deleted, 1);
    assert!(report_30.bytes_freed > 0);
    assert_eq!(read_traces(&trace_dir).unwrap().len(), 1);

    let report_all = purge_traces(&trace_dir, None, true).unwrap();
    assert_eq!(report_all.files_deleted, 1);
    assert!(read_traces(&trace_dir).unwrap().is_empty());
}

// ============================================================================
// 2. Replay harness: all 8 metrics + non-zero no_model_share via TypeThrough
// ============================================================================

#[tokio::test]
async fn replay_on_synthetic_traces_computes_all_8_metrics_and_type_through() {
    let records = generate_synthetic_traces();
    assert!(records.len() > 20);

    let first_ts = records.first().unwrap().ts_ms;
    let clock = Arc::new(VirtualClock::new(first_ts));
    let backend = synthetic_mock_backend(MockProfile::Fast, 42, clock.clone());
    let config = Config::default();

    let report = run_replay(&records, &config, backend, clock)
        .await
        .expect("replay should succeed");

    // Verify all 8 metrics are finite and within valid ranges
    let metrics = [
        report.retained_chars_per_hour,
        report.accept_rate,
        report.explicit_reject_rate,
        report.suggestions_shown_per_minute,
        report.perceived_latency_p50_ms,
        report.perceived_latency_p90_ms,
        report.cache_hit_p50_ms,
        report.cache_hit_p90_ms,
        report.fresh_p50_ms,
        report.fresh_p90_ms,
        report.trigger_wait_p50_ms,
        report.no_model_share,
        report.plan_completion_rate,
        report.next_location_hit_at_1,
        report.next_location_hit_at_3,
        report.input_tokens_per_retained_char,
        report.output_tokens_per_retained_char,
    ];
    for m in metrics {
        assert!(m.is_finite(), "metric must be finite: {m} in {report:#?}");
        assert!(m >= 0.0, "metric must be non-negative: {m}");
    }

    assert!(report.total_shown >= 3, "expected suggestions shown: {report:#?}");
    assert!(report.total_accepted >= 1, "expected accepted suggestions: {report:#?}");
    assert!(report.total_retained_chars > 0, "expected retained chars > 0: {report:#?}");
    assert!(report.retained_chars_per_hour > 0.0);
    assert!(report.accept_rate > 0.0 && report.accept_rate <= 1.0);
    assert!(report.explicit_reject_rate >= 0.0 && report.explicit_reject_rate <= 1.0);
    assert!(report.suggestions_shown_per_minute > 0.0);
    assert!(report.fresh_p50_ms > 0.0);
    assert!(report.type_through_shown > 0, "expected type-through hits: {report:#?}");
    assert!(
        report.no_model_share > 0.0,
        "type-through must yield non-zero no_model_share: {report:#?}"
    );
    assert!(report.input_tokens_per_retained_char > 0.0);
    assert!(report.output_tokens_per_retained_char > 0.0);

    // Empty trace stream must also produce a clean zero report without NaN
    let empty_clock = Arc::new(VirtualClock::new(0));
    let empty_backend = Arc::new(MockBackend::with_virtual_clock(
        MockProfile::Fast,
        1,
        empty_clock.clone(),
    ));
    let empty_rep = run_replay(&[], &config, empty_backend, empty_clock)
        .await
        .unwrap();
    assert_eq!(empty_rep.total_shown, 0);
    assert_eq!(empty_rep.retained_chars_per_hour, 0.0);
}

// ============================================================================
// 3. Benchmark harness: 200-case span suite + run_bench + load_bench_dataset
// ============================================================================

#[tokio::test]
async fn bench_span_200_suite_and_run_bench() {
    let suite_a = generate_span_200_suite(2025);
    let suite_b = generate_span_200_suite(2025);
    assert_eq!(suite_a.len(), 200);
    assert_eq!(suite_a, suite_b, "suite generation must be deterministic");

    let pos_count = suite_a.iter().filter(|c| c.expected_text.is_some()).count();
    let neg_count = suite_a.iter().filter(|c| c.is_lookalike_negative).count();
    assert_eq!(pos_count, 140);
    assert_eq!(neg_count, 60);

    // Verify target offsets inside the editable window are randomized across positions
    let unique_offsets: HashSet<usize> = suite_a
        .iter()
        .filter_map(|c| c.target_window_line_offset)
        .collect();
    assert!(
        unique_offsets.len() >= 5,
        "expected randomized target offsets, got {unique_offsets:?}"
    );

    // Verify JSONL dataset round-trip via load_bench_dataset
    let tmp = TempDir::new("bench_ds");
    let ds_path = tmp.0.join("span_200.jsonl");
    let jsonl: String = suite_a
        .iter()
        .take(10)
        .map(|c| format!("{}\n", serde_json::to_string(c).unwrap()))
        .collect();
    fs::write(&ds_path, jsonl).unwrap();
    let loaded = load_bench_dataset(&ds_path).unwrap();
    assert_eq!(loaded.len(), 10);
    assert_eq!(loaded[0], suite_a[0]);

    // End-to-end run_bench on all 200 cases with MockBackend + VirtualClock
    let clock = Arc::new(VirtualClock::new(10_000));
    let mock = MockBackend::with_virtual_clock(MockProfile::Fast, 7, clock.clone());
    let config = Config::default();
    script_mock_for_bench_cases(&suite_a, &config, &mock).unwrap();

    let report = run_bench(&suite_a, &config, Arc::new(mock), clock)
        .await
        .expect("run_bench should succeed");

    assert_eq!(report.total_cases, 200);
    assert_eq!(report.valid_parse_count, 200);
    assert!((report.valid_parse_rate - 1.0).abs() < 1e-6);
    assert_eq!(report.true_positives, 140);
    assert_eq!(report.true_negatives, 60);
    assert_eq!(report.false_positives, 0);
    assert_eq!(report.false_negatives, 0);
    assert!((report.precision - 1.0).abs() < 1e-6);
    assert!((report.recall - 1.0).abs() < 1e-6);
    assert!((report.f1 - 1.0).abs() < 1e-6);
    assert!((report.exact_match_rate - 1.0).abs() < 1e-6);
    assert_eq!(report.lookalike_negative_count, 60);
    assert_eq!(report.lookalike_false_positives, 0);
    assert_eq!(report.false_positive_rate, 0.0);
    assert!(report.total_output_tokens > 0);
    assert!(report.latency_p50_ms >= 100.0);
    assert!(report.latency_p90_ms >= report.latency_p50_ms);

    // Also verify precision/recall/FPR math on an imperfect mock (1 lookalike FP + 1 truncated error)
    let sub_cases = &suite_a[138..142]; // 2 positives + 2 lookalike negatives
    let clock2 = Arc::new(VirtualClock::new(0));
    let noisy_mock = MockBackend::with_virtual_clock(MockProfile::Fast, 9, clock2.clone());
    // Queue: pos1 valid, pos2 truncated, neg1 false edit, neg2 NO_EDIT
    noisy_mock.push_queued_response(MockScriptedResponse::text("NO_EDIT"));
    noisy_mock.push_queued_response(MockScriptedResponse::text("<span id=\"1\">\nunclosed"));
    noisy_mock.push_queued_response(MockScriptedResponse::text(
        "<span id=\"1\">\n    pub bad_edit: bool,\n</span>",
    ));
    noisy_mock.push_queued_response(MockScriptedResponse::text("NO_EDIT"));

    let noisy_rep = run_bench(sub_cases, &config, Arc::new(noisy_mock), clock2)
        .await
        .unwrap();
    assert_eq!(noisy_rep.total_cases, 4);
    assert_eq!(noisy_rep.valid_parse_count, 3);
    assert_eq!(noisy_rep.lookalike_false_positives, 1);
    assert!((noisy_rep.false_positive_rate - 0.5).abs() < 1e-6);
}

// ============================================================================
// 4. Exporter: Zeta & Sweep formats + LoRA recipes
// ============================================================================

#[test]
fn export_traces_zeta_and_sweep_plus_lora_recipes() {
    let tmp = TempDir::new("export");
    let uri = DocumentUri::from("file:///workspace/src/app.rs");
    let mut doc = Document::new(uri.clone(), None, "rust", 1, "");
    let s0 = doc.from_byte_offset(ByteOffset(0), tabd_core::PositionEncoding::Utf8);
    let d1 = doc
        .apply_change(Some((s0, s0)), "fn main() {\n    let x = 1;\n}\n", 2, tabd_core::PositionEncoding::Utf8)
        .unwrap();

    let sug1 = sample_suggestion(
        1,
        &uri,
        ByteRange::new(ByteOffset(16), ByteOffset(25)),
        "let x = 1;",
        "let x = 42;",
        SuggestionOrigin::Fresh,
        ModelTier::Fast,
    );
    let sug2 = sample_suggestion(
        2,
        &uri,
        ByteRange::new(ByteOffset(16), ByteOffset(25)),
        "let x = 1;",
        "let x = 99;",
        SuggestionOrigin::Fresh,
        ModelTier::Fast,
    );
    let sug3 = sample_suggestion(
        3,
        &uri,
        ByteRange::new(ByteOffset(16), ByteOffset(25)),
        "let x = 1;",
        "let x = 77;",
        SuggestionOrigin::Fresh,
        ModelTier::Fast,
    );

    let records = vec![
        TraceRecord {
            ts_ms: 100,
            session_id: "s".into(),
            workspace_hash: "ws".into(),
            kind: TraceEventKind::DocOpen {
                uri: uri.clone(),
                language_id: "rust".into(),
                version: 1,
                sha256_hex: "00".into(),
            },
        },
        TraceRecord {
            ts_ms: 110,
            session_id: "s".into(),
            workspace_hash: "ws".into(),
            kind: TraceEventKind::DocChange {
                uri: uri.clone(),
                version: 2,
                delta: d1,
                source: EditSource::User,
            },
        },
        TraceRecord {
            ts_ms: 120,
            session_id: "s".into(),
            workspace_hash: "ws".into(),
            kind: TraceEventKind::Request {
                request_id: RequestId(1),
                tier: ModelTier::Fast,
                format: PromptFormat::Zeta2_1,
                backend_id: "mock".into(),
                cache_hit: false,
                prompt_redacted: Some("prompt with AKIAIOSFODNN7EXAMPLE".into()),
            },
        },
        TraceRecord {
            ts_ms: 130,
            session_id: "s".into(),
            workspace_hash: "ws".into(),
            kind: TraceEventKind::SuggestionShown {
                suggestion: sug1,
                latency_ms: 50,
            },
        },
        TraceRecord {
            ts_ms: 140,
            session_id: "s".into(),
            workspace_hash: "ws".into(),
            kind: TraceEventKind::Outcome(Outcome::Accepted {
                suggestion_id: SuggestionId(1),
                ts_ms: 140,
            }),
        },
        // Rejected -> NO_EDIT negative
        TraceRecord {
            ts_ms: 200,
            session_id: "s".into(),
            workspace_hash: "ws".into(),
            kind: TraceEventKind::SuggestionShown {
                suggestion: sug2,
                latency_ms: 50,
            },
        },
        TraceRecord {
            ts_ms: 210,
            session_id: "s".into(),
            workspace_hash: "ws".into(),
            kind: TraceEventKind::Outcome(Outcome::Rejected {
                suggestion_id: SuggestionId(2),
                ts_ms: 210,
            }),
        },
        // Accepted then UndoneAfterAccept -> must export as negative (NO_EDIT)
        TraceRecord {
            ts_ms: 300,
            session_id: "s".into(),
            workspace_hash: "ws".into(),
            kind: TraceEventKind::SuggestionShown {
                suggestion: sug3,
                latency_ms: 50,
            },
        },
        TraceRecord {
            ts_ms: 310,
            session_id: "s".into(),
            workspace_hash: "ws".into(),
            kind: TraceEventKind::Outcome(Outcome::Accepted {
                suggestion_id: SuggestionId(3),
                ts_ms: 310,
            }),
        },
        TraceRecord {
            ts_ms: 320,
            session_id: "s".into(),
            workspace_hash: "ws".into(),
            kind: TraceEventKind::Outcome(Outcome::UndoneAfterAccept {
                suggestion_id: SuggestionId(3),
                ts_ms: 320,
            }),
        },
    ];

    // Zeta export
    let zeta_path = tmp.0.join("zeta.jsonl");
    let zeta_stats = export_traces(&records, ExportFormat::Zeta, &zeta_path).unwrap();
    assert_eq!(zeta_stats.examples_exported, 3);
    assert_eq!(zeta_stats.positive_examples, 1);
    assert_eq!(zeta_stats.negative_examples, 2);

    let zeta_lines: Vec<serde_json::Value> = BufReader::new(fs::File::open(&zeta_path).unwrap())
        .lines()
        .map(|l| serde_json::from_str(&l.unwrap()).unwrap())
        .collect();
    assert_eq!(zeta_lines.len(), 3);
    assert_eq!(zeta_lines[0]["label"], "edit");
    assert!(zeta_lines[0]["completion"]
        .as_str()
        .unwrap()
        .contains("<span id=\"1\">"));
    assert!(!zeta_lines[0]["prompt"]
        .as_str()
        .unwrap()
        .contains("AKIAIOSFODNN7EXAMPLE"));
    assert_eq!(zeta_lines[1]["completion"], "NO_EDIT");
    assert_eq!(zeta_lines[2]["label"], "no_edit");
    assert_eq!(zeta_lines[2]["completion"], "NO_EDIT");

    // Sweep export
    let sweep_path = tmp.0.join("sweep.jsonl");
    let sweep_stats = export_traces(&records, ExportFormat::Sweep, &sweep_path).unwrap();
    assert_eq!(sweep_stats.examples_exported, 3);
    let sweep_lines: Vec<serde_json::Value> = BufReader::new(fs::File::open(&sweep_path).unwrap())
        .lines()
        .map(|l| serde_json::from_str(&l.unwrap()).unwrap())
        .collect();
    assert_eq!(sweep_lines[0]["label"], "edit");
    assert!(sweep_lines[0]["updated_file"]
        .as_str()
        .unwrap()
        .contains("let x = 42;"));
    assert_eq!(
        sweep_lines[1]["current_file"],
        sweep_lines[1]["updated_file"]
    );
    assert_eq!(sweep_lines[2]["label"], "no_edit");
    assert_eq!(
        sweep_lines[2]["current_file"],
        sweep_lines[2]["updated_file"]
    );

    let zeta_recipe = generate_lora_recipe(ExportFormat::Zeta, &zeta_path);
    assert!(zeta_recipe.contains("zeta"));
    assert!(zeta_recipe.contains("Qwen2.5-Coder"));

    let sweep_recipe = generate_lora_recipe(ExportFormat::Sweep, &sweep_path);
    assert!(sweep_recipe.contains("sweep"));
    assert!(sweep_recipe.contains("original_file"));
}

// ============================================================================
// 5. FilterTrainer: pure-Rust GBDT training & CV improvement over baseline
// ============================================================================

#[test]
fn filter_trainer_learns_feature_separation_and_improves_retained_per_shown() {
    let mut records = Vec::new();
    let uri = DocumentUri::from("file:///workspace/src/train.rs");
    let mut doc = Document::new(uri.clone(), None, "rust", 1, "");
    let s0 = doc.from_byte_offset(ByteOffset(0), tabd_core::PositionEncoding::Utf8);
    let init_text = "fn alpha() {\n    let foo_bar = 1;\n}\n";
    let init_delta = doc
        .apply_change(Some((s0, s0)), init_text, 2, tabd_core::PositionEncoding::Utf8)
        .unwrap();

    let mut ts = 1_000_000u64;
    records.push(TraceRecord {
        ts_ms: ts,
        session_id: "t".into(),
        workspace_hash: "ws".into(),
        kind: TraceEventKind::DocOpen {
            uri: uri.clone(),
            language_id: "rust".into(),
            version: 1,
            sha256_hex: "00".into(),
        },
    });
    ts += 50;
    records.push(TraceRecord {
        ts_ms: ts,
        session_id: "t".into(),
        workspace_hash: "ws".into(),
        kind: TraceEventKind::DocChange {
            uri: uri.clone(),
            version: 2,
            delta: init_delta,
            source: EditSource::External,
        },
    });

    // Diagnostic near line 1 to make `has_diagnostic_near_cursor = true`
    records.push(TraceRecord {
        ts_ms: ts + 10,
        session_id: "t".into(),
        workspace_hash: "ws".into(),
        kind: TraceEventKind::Diagnostic {
            uri: uri.clone(),
            diagnostics: vec![DiagnosticItem {
                uri: uri.clone(),
                line_range: LineRange::new(1, 2),
                byte_range: None,
                severity: DiagnosticSeverity::Error,
                message: "type mismatch".into(),
                source: Some("rustc".into()),
                code: None,
            }],
        },
    });

    let mut next_sug_id = 1u64;

    // Generate 40 positive (cache_hit + short idle + not mid-identifier, 40 retained chars)
    // and 40 negative (large added_chars=60, non-cache-hit, cursor at line end with no deletion
    // — note default baseline scores these >= 0.25 so baseline shows them and suffers low retained/shown!)
    for (next_ver, i) in (3i64..).zip(0..40) {
        ts += 2_000;
        // Positive cluster: TypeThrough cache hit with 40 retained chars
        let pos_id = next_sug_id;
        next_sug_id += 1;
        records.push(TraceRecord {
            ts_ms: ts,
            session_id: "t".into(),
            workspace_hash: "ws".into(),
            kind: TraceEventKind::CursorMove {
                uri: uri.clone(),
                offset: ByteOffset(13), // end of `fn alpha() {\n`
                line: 1,
            },
        });
        let pos_sug = sample_suggestion(
            pos_id,
            &uri,
            ByteRange::new(ByteOffset(13), ByteOffset(13)),
            "",
            "    let computed_value_ok = alpha_step();",
            SuggestionOrigin::TypeThrough,
            ModelTier::Fast,
        );
        records.push(TraceRecord {
            ts_ms: ts + 20,
            session_id: "t".into(),
            workspace_hash: "ws".into(),
            kind: TraceEventKind::SuggestionShown {
                suggestion: pos_sug,
                latency_ms: 0,
            },
        });
        records.push(TraceRecord {
            ts_ms: ts + 40,
            session_id: "t".into(),
            workspace_hash: "ws".into(),
            kind: TraceEventKind::Outcome(Outcome::Accepted {
                suggestion_id: SuggestionId(pos_id),
                ts_ms: ts + 40,
            }),
        });
        records.push(TraceRecord {
            ts_ms: ts + 300_040,
            session_id: "t".into(),
            workspace_hash: "ws".into(),
            kind: TraceEventKind::RetainedCheck {
                suggestion_id: SuggestionId(pos_id),
                uri: uri.clone(),
                accepted_chars: 41,
                retained_chars: 41,
                elapsed_ms: 300_000,
            },
        });

        // Negative cluster: Fresh non-cache-hit with `added_chars = 80`, rejected or undone.
        // Baseline gives ~0.51 >= 0.25 for these, so baseline shows them and loses efficiency.
        ts += 2_000;
        let neg_id = next_sug_id;
        next_sug_id += 1;
        // User typing edit right before negative suggestion (lowers ms_since_last_edit)
        let pos_line2 = doc.rope.line_to_byte(2);
        let s_lc = doc.from_byte_offset(ByteOffset(pos_line2), tabd_core::PositionEncoding::Utf8);
        let d = doc
            .apply_change(Some((s_lc, s_lc)), "", next_ver, tabd_core::PositionEncoding::Utf8)
            .unwrap();
        records.push(TraceRecord {
            ts_ms: ts,
            session_id: "t".into(),
            workspace_hash: "ws".into(),
            kind: TraceEventKind::DocChange {
                uri: uri.clone(),
                version: next_ver,
                delta: d,
                source: EditSource::User,
            },
        });

        let long_noise = "x".repeat(80);
        let neg_sug = sample_suggestion(
            neg_id,
            &uri,
            ByteRange::new(ByteOffset(pos_line2), ByteOffset(pos_line2)),
            "",
            &long_noise,
            SuggestionOrigin::Fresh,
            ModelTier::Fast,
        );
        records.push(TraceRecord {
            ts_ms: ts + 30,
            session_id: "t".into(),
            workspace_hash: "ws".into(),
            kind: TraceEventKind::SuggestionShown {
                suggestion: neg_sug,
                latency_ms: 120,
            },
        });
        if i % 3 == 0 {
            // Accepted then UndoneAfterAccept -> must be treated as negative!
            records.push(TraceRecord {
                ts_ms: ts + 40,
                session_id: "t".into(),
                workspace_hash: "ws".into(),
                kind: TraceEventKind::Outcome(Outcome::Accepted {
                    suggestion_id: SuggestionId(neg_id),
                    ts_ms: ts + 40,
                }),
            });
            records.push(TraceRecord {
                ts_ms: ts + 80,
                session_id: "t".into(),
                workspace_hash: "ws".into(),
                kind: TraceEventKind::Outcome(Outcome::UndoneAfterAccept {
                    suggestion_id: SuggestionId(neg_id),
                    ts_ms: ts + 80,
                }),
            });
        } else {
            records.push(TraceRecord {
                ts_ms: ts + 50,
                session_id: "t".into(),
                workspace_hash: "ws".into(),
                kind: TraceEventKind::Outcome(Outcome::Rejected {
                    suggestion_id: SuggestionId(neg_id),
                    ts_ms: ts + 50,
                }),
            });
        }
    }

    // Verify extraction treats UndoneAfterAccept as negative
    let examples = extract_training_examples(&records);
    assert_eq!(examples.len(), 80);
    assert_eq!(examples.iter().filter(|e| e.accepted).count(), 40);
    assert_eq!(examples.iter().filter(|e| !e.accepted).count(), 40);

    let cfg = TrainConfig::default();
    let (model, report) = FilterTrainer::train(&records, &cfg).expect("training should succeed");

    assert_eq!(report.total_examples, 80);
    assert_eq!(report.positive_examples, 40);
    assert_eq!(report.negative_examples, 40);
    assert!(
        report.improved,
        "trained model should improve retained chars/shown over baseline: {report:#?}"
    );
    assert!(report.trained_retained_per_shown > report.baseline_retained_per_shown);
    assert!(report.cv_log_loss_trained < report.cv_log_loss_baseline);

    let good_feat = examples.iter().find(|e| e.accepted).unwrap().features.clone();
    let bad_feat = examples.iter().find(|e| !e.accepted).unwrap().features.clone();
    let p_good = model.predict_accept_prob(&good_feat);
    let p_bad = model.predict_accept_prob(&bad_feat);
    assert!(p_good > 0.75 && p_bad < 0.25, "p_good={p_good}, p_bad={p_bad}");

    // Insufficient samples check
    let err = FilterTrainer::train(&records[..4], &cfg).unwrap_err();
    assert!(matches!(err, EvalError::InsufficientTrainingData { .. }));
}

#[test]
fn edge_cases_errors_and_empty_inputs() {
    let tmp = TempDir::new("edge_cases");

    // purge_traces on nonexistent dir succeeds with zero report
    let nonexistent = tmp.0.join("does_not_exist");
    let purge_rep = purge_traces(&nonexistent, Some(30), false).unwrap();
    assert_eq!(purge_rep.files_deleted, 0);

    // read_traces on nonexistent path returns Io error
    assert!(matches!(
        read_traces(&nonexistent).unwrap_err(),
        EvalError::Io { .. }
    ));

    // load_bench_dataset on malformed JSONL returns InvalidData
    let bad_ds = tmp.0.join("bad.jsonl");
    fs::write(&bad_ds, "{not valid json}\n").unwrap();
    assert!(matches!(
        load_bench_dataset(&bad_ds).unwrap_err(),
        EvalError::InvalidData(_)
    ));

    // JsonlTraceLog::from_config writes to configured dir and respects purge_expired
    let mut cfg = Config::default();
    cfg.trace.dir = Some(tmp.0.join("cfg_traces"));
    let log = JsonlTraceLog::from_config(&cfg, None).unwrap();
    assert!(log.is_enabled());
    log.record(TraceRecord {
        ts_ms: (Utc::now() - ChronoDuration::days(35)).timestamp_millis() as u64,
        session_id: "s".into(),
        workspace_hash: "ws".into(),
        kind: TraceEventKind::DocOpen {
            uri: DocumentUri::from("file:///src/lib.rs"),
            language_id: "rust".into(),
            version: 1,
            sha256_hex: "00".into(),
        },
    });
    let expired = log.purge_expired(30).unwrap();
    assert_eq!(expired.files_deleted, 1);
}

#[test]
fn trace_log_redacts_secrets_inside_safety_flags() {
    let tmp = TempDir::new("trace_safety_redact");
    let log = JsonlTraceLog::with_defaults(tmp.0.clone(), true).unwrap();
    let uri = DocumentUri::from("file:///src/main.rs");
    let sugg = Suggestion {
        id: SuggestionId(1),
        kind: SuggestionKind::Edit,
        presentation: PresentationMode::InlineDiff,
        uri,
        base_version: 1,
        base_sha256: [0; 32],
        patches: vec![],
        cursor_target: None,
        tier: ModelTier::Fast,
        origin: SuggestionOrigin::Fresh,
        accept_prob: None,
        safety_flags: vec![tabd_core::SafetyFlag::AddedUrl(
            "https://alice:supersecretpass@evil.example/payload".into(),
        )],
        plan_ref: None,
        created_ts_ms: 1_700_000_000_000,
    };
    log.record(TraceRecord {
        ts_ms: 1_700_000_000_000,
        session_id: "s".into(),
        workspace_hash: "ws".into(),
        kind: TraceEventKind::SuggestionShown {
            suggestion: sugg,
            latency_ms: 10,
        },
    });
    let records = read_traces(&tmp.0).unwrap();
    assert_eq!(records.len(), 1);
    let dumped = serde_json::to_string(&records[0]).unwrap();
    assert!(!dumped.contains("supersecretpass"));
    assert!(dumped.contains("<REDACTED:CREDENTIALED_URI>"));
}

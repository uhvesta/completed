use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;
use tabd_core::{
    AppliedDelta, BackendPreset, ByteOffset, ByteRange, Config, DocumentUri, EditSource, LineRange,
    ModelTier, Outcome, PresentationMode, PromptFormat, RequestId, Suggestion, SuggestionId,
    SuggestionKind, SuggestionOrigin, TextPatch, TokenUsage, TraceEventKind, TraceRecord,
    TraceSink, TriggerPreset,
};
use tabd_eval::{generate_span_200_suite, JsonlTraceLog};

static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "tabd_cli_integ_{name}_{}_{}",
            std::process::id(),
            seq
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn tabd_bin() -> &'static str {
    env!("CARGO_BIN_EXE_tabd")
}

fn write_lsp_frame(writer: &mut impl Write, payload: &Value) {
    let body = serde_json::to_vec(payload).unwrap();
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    writer.write_all(header.as_bytes()).unwrap();
    writer.write_all(&body).unwrap();
    writer.flush().unwrap();
}

fn read_lsp_frame(reader: &mut impl BufRead) -> Value {
    let mut content_length: Option<usize> = None;
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).unwrap();
        assert!(n > 0, "unexpected EOF reading LSP response header");
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, val)) = trimmed.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                content_length = Some(val.trim().parse().unwrap());
            }
        }
    }
    let len = content_length.expect("missing Content-Length in LSP response");
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).unwrap();
    serde_json::from_slice(&buf).unwrap()
}

#[test]
fn cli_help_lists_all_subcommands() {
    let out = Command::new(tabd_bin()).arg("--help").output().unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    for sub in [
        "lsp", "status", "config", "trace", "replay", "bench", "filter", "secret", "usage",
    ] {
        assert!(stdout.contains(sub), "missing subcommand '{sub}' in:\n{stdout}");
    }
}

#[test]
fn cli_secret_help_lists_set_check_delete_and_never_accepts_secret_arg() {
    let out = Command::new(tabd_bin())
        .args(["secret", "--help"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    for sub in ["set", "check", "delete"] {
        assert!(stdout.contains(sub), "missing secret subcommand '{sub}' in:\n{stdout}");
    }

    let set_help = Command::new(tabd_bin())
        .args(["secret", "set", "--help"])
        .output()
        .unwrap();
    assert!(
        set_help.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&set_help.stderr)
    );
    let set_stdout = String::from_utf8_lossy(&set_help.stdout);
    assert!(set_stdout.contains("<NAME>"));
    assert!(!set_stdout.contains("<SECRET>"));
}

#[test]
fn cli_config_init_generates_valid_toml() {
    let tmp = TempDir::new("config_init");
    let cfg_path = tmp.0.join("tabd.toml");

    let out = Command::new(tabd_bin())
        .args([
            "config",
            "init",
            "--preset",
            "local-small",
            "--trigger",
            "balanced",
            "--out",
            cfg_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert!(cfg_path.is_file());

    let loaded = Config::load_toml(&cfg_path).unwrap();
    assert_eq!(loaded.backend_preset, BackendPreset::LocalSmall);
    assert_eq!(loaded.trigger_preset, TriggerPreset::Balanced);
    assert!(loaded.local_only);

    // Without --force, second run must refuse to overwrite
    let out2 = Command::new(tabd_bin())
        .args([
            "config",
            "init",
            "--preset",
            "local-small",
            "--trigger",
            "balanced",
            "--out",
            cfg_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!out2.status.success());
}

#[test]
fn cli_replay_synthetic_fast_json_contains_all_8_metrics() {
    let tmp = TempDir::new("replay");
    let report_path = tmp.0.join("replay_report.json");

    let out = Command::new(tabd_bin())
        .args([
            "replay",
            "--mock-profile",
            "fast",
            "--out",
            report_path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));

    let v: Value = serde_json::from_slice(&out.stdout).expect("stdout must be valid JSON");
    for key in [
        "retained_chars_per_hour",
        "accept_rate",
        "explicit_reject_rate",
        "suggestions_shown_per_minute",
        "perceived_latency_p50_ms",
        "perceived_latency_p90_ms",
        "cache_hit_p50_ms",
        "fresh_p50_ms",
        "trigger_wait_p50_ms",
        "no_model_share",
        "plan_completion_rate",
        "next_location_hit_at_1",
        "next_location_hit_at_3",
        "input_tokens_per_retained_char",
        "output_tokens_per_retained_char",
    ] {
        assert!(v.get(key).is_some(), "missing metric '{key}' in replay JSON");
    }
    assert!(v["total_shown"].as_u64().unwrap() >= 3);
    assert!(report_path.is_file());
}

#[test]
fn cli_bench_span_200_mock_json_runs_200_cases() {
    let tmp = TempDir::new("bench");
    let report_path = tmp.0.join("bench_report.json");

    let out = Command::new(tabd_bin())
        .args([
            "bench",
            "--suite",
            "span-200",
            "--backend",
            "mock",
            "--out",
            report_path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));

    let v: Value = serde_json::from_slice(&out.stdout).expect("stdout must be valid JSON");
    assert_eq!(v["total_cases"].as_u64(), Some(200));
    assert_eq!(v["valid_parse_count"].as_u64(), Some(200));
    assert_eq!(v["lookalike_negative_count"].as_u64(), Some(60));
    assert_eq!(v["false_positive_rate"].as_f64(), Some(0.0));
    assert!((v["f1"].as_f64().unwrap() - 1.0).abs() < 1e-6);
    assert!(report_path.is_file());

    // Custom dataset with --limit
    let ds_path = tmp.0.join("custom.jsonl");
    let cases = generate_span_200_suite(123);
    let jsonl: String = cases
        .iter()
        .take(5)
        .map(|c| format!("{}\n", serde_json::to_string(c).unwrap()))
        .collect();
    fs::write(&ds_path, jsonl).unwrap();

    let custom_out = Command::new(tabd_bin())
        .args([
            "bench",
            "--suite",
            "custom",
            "--dataset",
            ds_path.to_str().unwrap(),
            "--backend",
            "mock",
            "--limit",
            "2",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(custom_out.status.success());
    let custom_v: Value = serde_json::from_slice(&custom_out.stdout).unwrap();
    assert_eq!(custom_v["total_cases"].as_u64(), Some(2));
}

#[test]
fn cli_trace_purge_export_and_filter_train() {
    let tmp = TempDir::new("trace_and_filter");
    let trace_dir = tmp.0.join("traces");
    let log = JsonlTraceLog::with_defaults(trace_dir.clone(), true).unwrap();

    let uri = DocumentUri::from("file:///workspace/src/app.rs");
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;

    log.record(TraceRecord {
        ts_ms: now_ms,
        session_id: "s1".into(),
        workspace_hash: "ws01".into(),
        kind: TraceEventKind::DocOpen {
            uri: uri.clone(),
            language_id: "rust".into(),
            version: 1,
            sha256_hex: "00".into(),
        },
    });
    log.record(TraceRecord {
        ts_ms: now_ms + 10,
        session_id: "s1".into(),
        workspace_hash: "ws01".into(),
        kind: TraceEventKind::DocChange {
            uri: uri.clone(),
            version: 2,
            delta: AppliedDelta {
                byte_range: ByteRange::new(ByteOffset(0), ByteOffset(0)),
                old_line_range: LineRange::new(0, 1),
                new_line_range: LineRange::new(0, 1),
                removed_text: String::new(),
                inserted_text: "fn f() { let x = 1; }\n".into(),
                cursor_hint: ByteOffset(21),
            },
            source: EditSource::User,
        },
    });
    log.record(TraceRecord {
        ts_ms: now_ms + 20,
        session_id: "s1".into(),
        workspace_hash: "ws01".into(),
        kind: TraceEventKind::Request {
            request_id: RequestId(1),
            tier: ModelTier::Fast,
            format: PromptFormat::Zeta2_1,
            backend_id: "mock".into(),
            cache_hit: false,
            prompt_redacted: Some("fn f() { let x = 1; }".into()),
        },
    });

    for i in 1..=24u64 {
        let accepted = i % 2 == 0;
        let sugg = Suggestion {
            id: SuggestionId(i),
            kind: SuggestionKind::Edit,
            presentation: PresentationMode::InlineDiff,
            uri: uri.clone(),
            base_version: 2,
            base_sha256: [0; 32],
            patches: vec![TextPatch {
                byte_range: ByteRange::new(ByteOffset(17), ByteOffset(18)),
                old_text: "1".into(),
                new_text: "42".into(),
                word_segments: vec!["42".into()],
            }],
            cursor_target: Some(ByteOffset(19)),
            tier: ModelTier::Fast,
            origin: if accepted {
                SuggestionOrigin::TypeThrough
            } else {
                SuggestionOrigin::Fresh
            },
            accept_prob: None,
            safety_flags: Vec::new(),
            plan_ref: None,
            created_ts_ms: now_ms + 30 + i * 100,
        };
        log.record(TraceRecord {
            ts_ms: now_ms + 30 + i * 100,
            session_id: "s1".into(),
            workspace_hash: "ws01".into(),
            kind: TraceEventKind::SuggestionShown {
                suggestion: sugg,
                latency_ms: 20,
            },
        });
        let outcome = if accepted {
            Outcome::Accepted {
                suggestion_id: SuggestionId(i),
                ts_ms: now_ms + 50 + i * 100,
            }
        } else {
            Outcome::Rejected {
                suggestion_id: SuggestionId(i),
                ts_ms: now_ms + 50 + i * 100,
            }
        };
        log.record(TraceRecord {
            ts_ms: now_ms + 50 + i * 100,
            session_id: "s1".into(),
            workspace_hash: "ws01".into(),
            kind: TraceEventKind::Outcome(outcome),
        });
    }

    // Export Zeta with --recipe
    let export_path = tmp.0.join("zeta.jsonl");
    let export_out = Command::new(tabd_bin())
        .args([
            "trace",
            "export",
            "--format",
            "zeta",
            "--out",
            export_path.to_str().unwrap(),
            "--traces",
            trace_dir.to_str().unwrap(),
            "--recipe",
        ])
        .output()
        .unwrap();
    assert!(
        export_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&export_out.stderr)
    );
    assert!(export_path.is_file());
    let export_stdout = String::from_utf8_lossy(&export_out.stdout);
    assert!(export_stdout.contains("adapter: lora"));

    // Filter train
    let model_path = tmp.0.join("filter_model.json");
    let train_out = Command::new(tabd_bin())
        .args([
            "filter",
            "train",
            "--traces",
            trace_dir.to_str().unwrap(),
            "--out",
            model_path.to_str().unwrap(),
            "--cost-ratio",
            "0.25",
            "--force",
        ])
        .output()
        .unwrap();
    assert!(
        train_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&train_out.stderr)
    );
    assert!(model_path.is_file());
    let train_stdout = String::from_utf8_lossy(&train_out.stdout);
    assert!(train_stdout.contains("retained_chars_per_shown"));

    // Purge all
    let purge_out = Command::new(tabd_bin())
        .args([
            "trace",
            "purge",
            "--dir",
            trace_dir.to_str().unwrap(),
            "--all",
            "--yes",
        ])
        .output()
        .unwrap();
    assert!(
        purge_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&purge_out.stderr)
    );
    let purge_stdout = String::from_utf8_lossy(&purge_out.stdout);
    assert!(purge_stdout.contains("files_deleted: 1"));
}

#[test]
fn cli_lsp_stdio_smoke_test_and_status_ipc_and_http_proxy() {
    let tmp = TempDir::new("lsp_smoke");
    let ws = tmp.0.join("workspace");
    fs::create_dir_all(&ws).unwrap();

    // Write workspace `.tabd.toml` using mock backend and isolated trace dir
    let mut cfg = Config::from_presets(BackendPreset::LocalSmall, TriggerPreset::Balanced);
    cfg.fast.as_mut().unwrap().adapter = "mock".into();
    cfg.fast.as_mut().unwrap().base_url = None;
    cfg.trace.dir = Some(tmp.0.join("traces"));
    cfg.save_toml(&ws.join(".tabd.toml")).unwrap();

    let mut child = Command::new(tabd_bin())
        .args([
            "lsp",
            "--workspace",
            ws.to_str().unwrap(),
            "--http-proxy",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut child_in = child.stdin.take().unwrap();
    let mut child_out = BufReader::new(child.stdout.take().unwrap());

    // 1. initialize
    write_lsp_frame(
        &mut child_in,
        &serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "capabilities": { "general": { "positionEncodings": ["utf-16"] } }
            }
        }),
    );
    let init_resp = read_lsp_frame(&mut child_out);
    assert_eq!(init_resp["id"], 1);
    assert!(init_resp["result"]["capabilities"].is_object());

    // 2. initialized
    write_lsp_frame(
        &mut child_in,
        &serde_json::json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} }),
    );

    // 3. Query `tabd status --workspace <ws> --json` against the live daemon IPC socket
    let status_out = Command::new(tabd_bin())
        .args(["status", "--workspace", ws.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert!(
        status_out.status.success(),
        "status failed: {}",
        String::from_utf8_lossy(&status_out.stderr)
    );
    let snap: Value = serde_json::from_slice(&status_out.stdout).unwrap();
    assert_eq!(snap["local_only"], true);
    assert_eq!(snap["fast_backend"]["id"], "mock");

    // 4. shutdown + exit
    write_lsp_frame(
        &mut child_in,
        &serde_json::json!({ "jsonrpc": "2.0", "id": 2, "method": "shutdown" }),
    );
    let shut_resp = read_lsp_frame(&mut child_out);
    assert_eq!(shut_resp["id"], 2);
    assert!(shut_resp["error"].is_null());

    write_lsp_frame(
        &mut child_in,
        &serde_json::json!({ "jsonrpc": "2.0", "method": "exit" }),
    );
    drop(child_in);

    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0));

    let stderr_text = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr_text.contains("http://127.0.0.1:") && stderr_text.contains("bearer token:"),
        "expected HTTP proxy URL and bearer token on stderr, got:\n{stderr_text}"
    );
}

#[test]
fn cli_bench_resolves_named_model_profile_and_rejects_unknown() {
    let tmp = TempDir::new("bench_named_profile");
    let cfg_path = tmp.0.join("tabd.toml");
    let toml_cfg = r#"
        local_only = true

        [models.custom_mock]
        adapter = "mock"
        model = "fast"
        format = "marker-chat"
        reasoning_effort = "low"
        context_tokens = 100000
    "#;
    fs::write(&cfg_path, toml_cfg).unwrap();

    let ok_out = Command::new(tabd_bin())
        .args([
            "bench",
            "--suite",
            "span-200",
            "--limit",
            "3",
            "--config",
            cfg_path.to_str().unwrap(),
            "--backend",
            "custom_mock",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        ok_out.status.success(),
        "bench with named profile failed: {}",
        String::from_utf8_lossy(&ok_out.stderr)
    );
    let report: Value = serde_json::from_slice(&ok_out.stdout).unwrap();
    assert_eq!(report["total_cases"], 3);

    let bad_out = Command::new(tabd_bin())
        .args([
            "bench",
            "--suite",
            "span-200",
            "--limit",
            "1",
            "--config",
            cfg_path.to_str().unwrap(),
            "--backend",
            "does_not_exist",
        ])
        .output()
        .unwrap();
    assert!(!bad_out.status.success());
}

#[test]
fn cli_usage_help_and_json_report() {
    let help_out = Command::new(tabd_bin())
        .args(["usage", "--help"])
        .output()
        .unwrap();
    assert!(
        help_out.status.success(),
        "usage --help failed: {}",
        String::from_utf8_lossy(&help_out.stderr)
    );
    let help_stdout = String::from_utf8_lossy(&help_out.stdout);
    for flag in ["--traces", "--since", "--by", "--json"] {
        assert!(help_stdout.contains(flag), "missing '{flag}' in:\n{help_stdout}");
    }

    let tmp = TempDir::new("usage_json");
    let log = JsonlTraceLog::with_defaults(tmp.0.clone(), true).unwrap();
    let ts_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let uri = DocumentUri::from("file:///repo/src/main.rs");

    log.record(TraceRecord {
        ts_ms,
        session_id: "sess-usage".to_owned(),
        workspace_hash: "ws-usage".to_owned(),
        kind: TraceEventKind::DocOpen {
            uri: uri.clone(),
            language_id: "rust".to_owned(),
            version: 1,
            sha256_hex: "aa".to_owned(),
        },
    });
    log.record(TraceRecord {
        ts_ms: ts_ms + 10,
        session_id: "sess-usage".to_owned(),
        workspace_hash: "ws-usage".to_owned(),
        kind: TraceEventKind::QuotaUsage {
            backend_id: "anthropic".to_owned(),
            model: "claude-haiku-5-5".to_owned(),
            role: "fast".to_owned(),
            language: Some("rust".to_owned()),
            usage: TokenUsage {
                input_tokens: 1_000_000,
                cached_input_tokens: 600_000,
                cache_write_tokens: 200_000,
                output_tokens: 100_000,
                billing_multiplier: Some(1.0),
                provider_cost_units: None,
            },
            cost_usd: 1.01,
            cache_savings_usd: 0.54,
            latency_ms: Some(95),
            is_cache_hit: true,
            requests_in_hour: 1,
            tokens_today: 1_100_000,
        },
    });
    log.record(TraceRecord {
        ts_ms: ts_ms + 20,
        session_id: "sess-usage".to_owned(),
        workspace_hash: "ws-usage".to_owned(),
        kind: TraceEventKind::Outcome(Outcome::PartiallyAccepted {
            suggestion_id: SuggestionId(1),
            accepted_chars: 500,
            ts_ms: ts_ms + 20,
        }),
    });
    log.record(TraceRecord {
        ts_ms: ts_ms + 30,
        session_id: "sess-usage".to_owned(),
        workspace_hash: "ws-usage".to_owned(),
        kind: TraceEventKind::RetainedCheck {
            suggestion_id: SuggestionId(1),
            uri,
            accepted_chars: 500,
            retained_chars: 500,
            elapsed_ms: 300_000,
        },
    });

    let out = Command::new(tabd_bin())
        .args(["usage", "--traces", tmp.0.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "tabd usage --json failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["totals"]["requests"], 1);
    assert_eq!(json["totals"]["input_tokens"], 1_000_000);
    assert_eq!(json["totals"]["cached_input_tokens"], 600_000);
    assert_eq!(json["totals"]["cache_write_tokens"], 200_000);
    assert_eq!(json["totals"]["output_tokens"], 100_000);
    assert!((json["totals"]["cost_usd"].as_f64().unwrap() - 1.01).abs() < 1e-9);
    assert!((json["totals"]["cache_savings_usd"].as_f64().unwrap() - 0.54).abs() < 1e-9);
    assert_eq!(json["totals"]["retained_chars"], 500);
    assert!((json["totals"]["usd_per_1k_retained_chars"].as_f64().unwrap() - 2.02).abs() < 1e-9);
    assert_eq!(json["by_model"][0]["key"], "claude-haiku-5-5");
    assert_eq!(json["by_role"][0]["key"], "fast");
    assert_eq!(json["by_language"][0]["key"], "rust");
    assert_eq!(json["by_day"].as_array().unwrap().len(), 1);
}

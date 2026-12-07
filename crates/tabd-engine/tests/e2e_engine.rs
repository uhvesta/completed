//! End-to-end integration tests for `TabdEngine` using `MockBackend` + `VirtualClock`.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tabd_backends::{BackendAdapter, MockBackend, MockProfile, MockScriptedResponse};
use tabd_core::{
    BackendCapabilities, BackendConfig, BackendPreset, Clock, Config, DocumentUri, EditSource,
    LineCol, ModelTier, Outcome, PositionEncoding, PricingConfig, PromptFormat, ReasoningEffort,
    RoutingConfig, ScopedOverride, SuggestionOrigin, TokenUsage, TraceEventKind, TraceRecord,
    TraceSink, TriggerPreset, VirtualClock,
};
use tabd_engine::{
    Bm25Index, BulkAcceptError, EngineError, EngineEvent, PlanActionKind, TabdEngine, TriggerReason,
};

static TMP_E2E_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let seq = TMP_E2E_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "tabd_e2e_{name}_{}_{}",
            std::process::id(),
            seq
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Default)]
struct MemoryTraceSink {
    records: Mutex<Vec<TraceRecord>>,
}

impl TraceSink for MemoryTraceSink {
    fn record(&self, rec: TraceRecord) {
        self.records.lock().unwrap().push(rec);
    }
}

fn mock_config(trigger_preset: TriggerPreset, with_deep: bool) -> Config {
    let mut cfg = Config::from_presets(BackendPreset::LocalSmall, trigger_preset);
    cfg.fast = Some(BackendConfig {
        adapter: "mock".to_owned(),
        base_url: None,
        api_key_env: None,
        api_key_keychain: None,
        api_key_command: None,
        auth_scheme: None,
        model: "fast".to_owned(),
        format: PromptFormat::MarkerChat,
        fim_template: None,
        capabilities: Some(BackendCapabilities::mock()),
        context_tokens: Some(16384),
        max_output_tokens: Some(160),
        requests_per_hour: Some(600),
        tokens_per_day: Some(1_000_000),
        tools: None,
        max_turns: None,
        reasoning_effort: None,
        pricing: None,
    });
    if with_deep {
        cfg.deep = Some(BackendConfig {
            adapter: "mock".to_owned(),
            base_url: None,
            api_key_env: None,
            api_key_keychain: None,
            api_key_command: None,
            auth_scheme: None,
            model: "deep".to_owned(),
            format: PromptFormat::MarkerChat,
            fim_template: None,
            capabilities: Some(BackendCapabilities::mock()),
            context_tokens: Some(32768),
            max_output_tokens: Some(1024),
            requests_per_hour: Some(200),
            tokens_per_day: Some(1_000_000),
            tools: None,
            max_turns: None,
            reasoning_effort: None,
            pricing: None,
        });
    }
    cfg
}

#[tokio::test]
async fn e2e_typing_pause_type_through_accept_speculative_and_cross_file_plan() {
    let tmp = TempDir::new("full_flow");
    let helper_path = tmp.0.join("helper.rs");
    fs::write(
        &helper_path,
        "pub fn call_old() {\n    old_compute(1);\n}\n",
    )
    .unwrap();

    let vclock = Arc::new(VirtualClock::new(10_000));
    let fast_mock = Arc::new(
        MockBackend::with_virtual_clock(MockProfile::Fast, 1, vclock.clone())
            .with_capabilities(BackendCapabilities::mock()),
    );
    let deep_mock = Arc::new(
        MockBackend::with_virtual_clock(MockProfile::Fast, 2, vclock.clone())
            .with_capabilities(BackendCapabilities::mock()),
    );
    let trace_sink = Arc::new(MemoryTraceSink::default());

    let mut cfg = mock_config(TriggerPreset::Balanced, true);
    cfg.filter.cost_ratio = 0.25;

    let mut ws_index = Bm25Index::new();
    let helper_uri = tabd_engine::path_to_uri(&helper_path);
    let ignore = tabd_core::IgnorePolicy::new(Some(&tmp.0), &[], tabd_core::DEFAULT_MAX_FILE_BYTES)
        .unwrap();
    ws_index.update_file(
        &helper_uri,
        &fs::read_to_string(&helper_path).unwrap(),
        &ignore,
    );

    let fast_arc: Arc<dyn BackendAdapter> = fast_mock.clone();
    let deep_arc: Arc<dyn BackendAdapter> = deep_mock.clone();
    let mut engine = TabdEngine::new(
        cfg,
        vclock.clone(),
        Some(fast_arc),
        Some(deep_arc),
        trace_sink.clone(),
        Some(&tmp.0),
    )
    .unwrap()
    .with_workspace_index(ws_index);
    engine.set_position_encoding(PositionEncoding::Utf8);

    // 1. Open main.rs and type an edit
    let main_uri = DocumentUri::from(format!("file://{}/main.rs", tmp.0.display()));
    engine
        .did_open(
            main_uri.clone(),
            Some(tmp.0.join("main.rs")),
            "rust",
            1,
            "fn old_compute(x: i32) -> i32 {\n    let res = \n    res\n}\n",
        )
        .await
        .unwrap();

    // User types `x + ` on line 1
    engine
        .did_change(
            main_uri.clone(),
            2,
            Some((LineCol::new(1, 14), LineCol::new(1, 14))),
            "x + ",
            None,
        )
        .await
        .unwrap();

    // Mid-burst: poll_pause_timer returns empty before adaptive pause elapses
    vclock.advance_ms(50);
    assert!(engine.poll_pause_timer().await.unwrap().is_empty());

    // Script fast-tier completion for `x + 1;` and speculative follow-up for line 2
    fast_mock.push_queued_response(MockScriptedResponse::text(
        "<span id=\"1\">\nfn old_compute(x: i32) -> i32 {\n    let res = x + 1;\n    res\n}\n</span>",
    ));
    fast_mock.push_queued_response(MockScriptedResponse::text(
        "<span id=\"1\">\nfn old_compute(x: i32) -> i32 {\n    let res = x + 1;\n    res * 2\n}\n</span>",
    ));

    // Advance past adaptive pause (default 300ms) -> fast suggestion produced!
    vclock.advance_ms(400);
    let pause_events = engine.poll_pause_timer().await.unwrap();
    let shown_s = pause_events
        .iter()
        .find_map(|e| match e {
            EngineEvent::Suggestion(s) => Some(s.clone()),
            _ => None,
        })
        .expect("pause produced suggestion");
    assert_eq!(shown_s.tier, ModelTier::Fast);
    assert_eq!(shown_s.patches[0].new_text, "1;");

    // 2. Type-through `1` -> served synchronously with ZERO backend call!
    let reqs_before_tt = fast_mock.request_count();
    let tt_events = engine
        .did_change(
            main_uri.clone(),
            3,
            Some((LineCol::new(1, 18), LineCol::new(1, 18))),
            "1",
            None,
        )
        .await
        .unwrap();
    assert_eq!(fast_mock.request_count(), reqs_before_tt);
    let tt_s = tt_events
        .iter()
        .find_map(|e| match e {
            EngineEvent::Suggestion(s) => Some(s.clone()),
            _ => None,
        })
        .expect("type-through advanced suggestion");
    assert_eq!(tt_s.origin, SuggestionOrigin::TypeThrough);
    assert_eq!(tt_s.patches[0].new_text, ";");

    // 3. Report Shown -> launches depth-1 speculative follow-up
    engine
        .report_outcome(Outcome::Shown {
            suggestion_id: tt_s.id,
            ts_ms: vclock.now_ms(),
        })
        .await
        .unwrap();
    assert!(engine.cache().speculative_next().is_some());

    // 4. Accept suggestion -> promotes speculative follow-up immediately!
    let accept_events = engine
        .report_outcome(Outcome::Accepted {
            suggestion_id: tt_s.id,
            ts_ms: vclock.now_ms(),
        })
        .await
        .unwrap();
    let promoted = accept_events
        .iter()
        .find_map(|e| match e {
            EngineEvent::Suggestion(s) => Some(s.clone()),
            _ => None,
        })
        .expect("speculative suggestion promoted");
    assert_eq!(promoted.origin, SuggestionOrigin::Speculative);
    assert_eq!(promoted.patches[0].new_text, " * 2");

    // 5. Rename `old_compute` -> `new_compute` on line 0 and wait > 1s to close edit event -> triggers cross-file propagation Plan!
    vclock.advance_ms(2_000);
    let _ = engine.poll_pause_timer().await.unwrap();
    engine
        .did_change(
            main_uri.clone(),
            4,
            Some((LineCol::new(0, 3), LineCol::new(0, 14))),
            "new_compute",
            None,
        )
        .await
        .unwrap();

    deep_mock.push_queued_response(MockScriptedResponse::text(
        "<span id=\"1\">\n    new_compute(1);\n</span>",
    ));
    vclock.advance_ms(1_100);
    let plan_events = engine.poll_pause_timer().await.unwrap();
    let plan = plan_events
        .iter()
        .find_map(|e| match e {
            EngineEvent::Plan(p) => Some(p.clone()),
            _ => None,
        })
        .expect("propagation plan generated on closed rename event");
    assert_eq!(plan.steps.len(), 1);
    assert_eq!(plan.steps[0].uri, helper_uri);
    assert!(plan.steps[0].unopened_file_hash.is_some());

    // JumpToStep returns cross-file Suggestion after verifying disk SHA-256
    let jump_events = engine
        .handle_plan_action(plan.id, PlanActionKind::JumpToStep)
        .await
        .unwrap();
    assert!(jump_events
        .iter()
        .any(|e| matches!(e, EngineEvent::Suggestion(_))));

    // Bulk AcceptPlan requires PreviewPlan first
    assert!(matches!(
        engine
            .handle_plan_action(plan.id, PlanActionKind::AcceptPlan)
            .await,
        Err(EngineError::BulkAccept(BulkAcceptError::PreviewNotPresented))
    ));
    engine
        .handle_plan_action(plan.id, PlanActionKind::PreviewPlan)
        .await
        .unwrap();
    assert!(engine.last_bulk_preview().is_some());
    let bulk_events = engine
        .handle_plan_action(plan.id, PlanActionKind::AcceptPlan)
        .await
        .unwrap();
    assert_eq!(bulk_events.len(), 1);
}

#[tokio::test]
async fn e2e_security_gating_multicursor_menu_manual_and_deep_display_invariant() {
    let vclock = Arc::new(VirtualClock::new(1_000));
    let fast_mock = Arc::new(MockBackend::with_virtual_clock(
        MockProfile::Fast,
        7,
        vclock.clone(),
    ));
    let deep_mock = Arc::new(MockBackend::with_virtual_clock(
        MockProfile::Fast,
        8,
        vclock.clone(),
    ));
    let trace_sink = Arc::new(MemoryTraceSink::default());

    let cfg = mock_config(TriggerPreset::Eager, true);
    let mut engine = TabdEngine::new(
        cfg,
        vclock.clone(),
        Some(fast_mock.clone()),
        Some(deep_mock.clone()),
        trace_sink.clone(),
        None,
    )
    .unwrap();
    engine.set_position_encoding(PositionEncoding::Utf8);

    let uri = DocumentUri::from("file:///gating.rs");
    engine
        .did_open(uri.clone(), None, "rust", 1, "fn f() {\n    let a = 1;\n}\n")
        .await
        .unwrap();

    // 1. Eager preset produces a Fast suggestion immediately on edit
    fast_mock.push_queued_response(MockScriptedResponse::text(
        "<span id=\"1\">\nfn f() {\n    let a = 123;\n}\n</span>",
    ));
    let evs = engine
        .did_change(
            uri.clone(),
            2,
            Some((LineCol::new(1, 13), LineCol::new(1, 13))),
            "2",
            None,
        )
        .await
        .unwrap();
    assert!(evs
        .iter()
        .any(|e| matches!(e, EngineEvent::Suggestion(s) if s.tier == ModelTier::Fast)));

    // 2. Display invariant: Deep manual suggestion MUST NOT overwrite an already-visible Fast suggestion!
    deep_mock.push_queued_response(MockScriptedResponse::text(
        "<span id=\"1\">\nfn f() {\n    let a = 9999;\n}\n</span>",
    ));
    let deep_evs = engine.request_suggest(uri.clone(), true).await.unwrap();
    assert!(!deep_evs
        .iter()
        .any(|e| matches!(e, EngineEvent::Suggestion(s) if s.tier == ModelTier::Deep)));
    assert_eq!(engine.cache().active().unwrap().tier, ModelTier::Fast);

    // 3. Multi-cursor > 1 clears suggestion and suppresses requests
    let mc_evs = engine
        .update_context(uri.clone(), None, None, None, 2, false, true, None)
        .await
        .unwrap();
    assert!(mc_evs
        .iter()
        .any(|e| matches!(e, EngineEvent::ClearSuggestion { .. })));
    assert!(engine.cache().active().is_none());

    // Return to single cursor, advance past DemandWiden window (>2s), test Manual NO_EDIT explicit notification
    vclock.advance_ms(3_000);
    engine
        .update_context(uri.clone(), Some(LineCol::new(1, 14)), None, None, 1, false, true, None)
        .await
        .unwrap();
    deep_mock.push_queued_response(MockScriptedResponse::text("NO_EDIT"));
    let manual_no = engine.request_suggest(uri.clone(), true).await.unwrap();
    assert!(manual_no.iter().any(|e| matches!(
        e,
        EngineEvent::NoEdit {
            reason: TriggerReason::Manual,
            ..
        }
    )));

    // 4. UndoRedo after AcceptedSuggestion emits TraceEventKind::Outcome(UndoneAfterAccept)
    fast_mock.push_queued_response(MockScriptedResponse::text(
        "<span id=\"1\">\nfn f() {\n    let a = 145;\n}\n</span>",
    ));
    let evs2 = engine
        .did_change(
            uri.clone(),
            3,
            Some((LineCol::new(1, 13), LineCol::new(1, 14))),
            "4",
            None,
        )
        .await
        .unwrap();
    let s2 = evs2
        .iter()
        .find_map(|e| match e {
            EngineEvent::Suggestion(s) => Some(s.clone()),
            _ => None,
        })
        .unwrap();
    engine
        .report_outcome(Outcome::Accepted {
            suggestion_id: s2.id,
            ts_ms: vclock.now_ms(),
        })
        .await
        .unwrap();
    // Apply accepted edit then undo it
    engine
        .did_change(
            uri.clone(),
            4,
            Some((LineCol::new(1, 12), LineCol::new(1, 14))),
            "145",
            Some(EditSource::AcceptedSuggestion(s2.id)),
        )
        .await
        .unwrap();
    engine.classify_edit(uri.clone(), Some(5), "undo").unwrap();
    engine
        .did_change(
            uri.clone(),
            5,
            Some((LineCol::new(1, 12), LineCol::new(1, 15))),
            "14",
            None,
        )
        .await
        .unwrap();
    let traces = trace_sink.records.lock().unwrap();
    assert!(traces.iter().any(|r| matches!(
        r.kind,
        TraceEventKind::Outcome(Outcome::UndoneAfterAccept { .. })
    )));
}

#[tokio::test]
async fn e2e_quota_cap_transitions_to_cache_only_and_consent_blocks_hosted() {
    let vclock = Arc::new(VirtualClock::new(10_000));
    let fast_mock = Arc::new(MockBackend::with_virtual_clock(
        MockProfile::Fast,
        11,
        vclock.clone(),
    ));
    let trace_sink = Arc::new(MemoryTraceSink::default());

    let mut cfg = mock_config(TriggerPreset::Eager, false);
    cfg.security.require_egress_consent = true;
    cfg.fast.as_mut().unwrap().requests_per_hour = Some(1);

    let mut engine = TabdEngine::new(
        cfg,
        vclock.clone(),
        Some(fast_mock.clone()),
        None,
        trace_sink,
        None,
    )
    .unwrap();
    engine.set_position_encoding(PositionEncoding::Utf8);

    let uri = DocumentUri::from("file:///q.rs");
    engine
        .did_open(uri.clone(), None, "rust", 1, "fn q() {\n    let x = 1;\n}\n")
        .await
        .unwrap();

    fast_mock.push_queued_response(MockScriptedResponse::text(
        "<span id=\"1\">\nfn q() {\n    let x = 20;\n}\n</span>",
    ));
    let ev1 = engine
        .did_change(
            uri.clone(),
            2,
            Some((LineCol::new(1, 12), LineCol::new(1, 13))),
            "2",
            None,
        )
        .await
        .unwrap();
    assert!(ev1.iter().any(|e| matches!(e, EngineEvent::Suggestion(_))));
    assert_eq!(fast_mock.request_count(), 1);

    // 2nd request hits requests_per_hour = 1 -> transitions to CacheOnly + StatusUpdate, no backend call!
    let ev2 = engine
        .did_change(
            uri.clone(),
            3,
            Some((LineCol::new(1, 12), LineCol::new(1, 13))),
            "3",
            None,
        )
        .await
        .unwrap();
    assert!(ev2
        .iter()
        .any(|e| matches!(e, EngineEvent::StatusUpdate(st) if st.fast_backend.as_ref().unwrap().cache_only)));
    assert_eq!(fast_mock.request_count(), 1);
}

struct HostedMockAdapter(Arc<MockBackend>);

#[async_trait::async_trait]
impl BackendAdapter for HostedMockAdapter {
    fn id(&self) -> &str {
        "hosted-mock"
    }
    fn is_local(&self) -> bool {
        false
    }
    fn endpoint_summary(&self) -> &str {
        "https://api.hosted-test.example/v1"
    }
    fn capabilities(&self) -> &BackendCapabilities {
        self.0.capabilities()
    }
    async fn stream_complete(
        &self,
        req: tabd_backends::BackendRequest,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<tabd_backends::StreamBox, tabd_backends::BackendError> {
        self.0.stream_complete(req, cancel).await
    }
    async fn warm_cache(
        &self,
        req: tabd_backends::WarmRequest,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<Option<tabd_core::TokenUsage>, tabd_backends::BackendError> {
        self.0.warm_cache(req, cancel).await
    }
    async fn health_check(&self) -> Result<(), tabd_backends::BackendError> {
        self.0.health_check().await
    }
}

#[tokio::test]
async fn e2e_hosted_backend_requires_consent_then_succeeds_after_approve() {
    let vclock = Arc::new(VirtualClock::new(10_000));
    let inner = Arc::new(MockBackend::with_virtual_clock(
        MockProfile::Fast,
        21,
        vclock.clone(),
    ));
    let hosted: Arc<dyn BackendAdapter> = Arc::new(HostedMockAdapter(inner.clone()));
    let trace_sink = Arc::new(MemoryTraceSink::default());

    let mut cfg = mock_config(TriggerPreset::Eager, false);
    cfg.local_only = false;
    cfg.security.require_egress_consent = true;

    let mut engine = TabdEngine::new(
        cfg,
        vclock,
        Some(hosted),
        None,
        trace_sink,
        None,
    )
    .unwrap();
    engine.set_position_encoding(PositionEncoding::Utf8);
    assert!(!engine.status_snapshot().consent_approved);

    let uri = DocumentUri::from("file:///hosted.rs");
    engine
        .did_open(uri.clone(), None, "rust", 1, "fn h() {\n    let v = 1;\n}\n")
        .await
        .unwrap();

    inner.push_queued_response(MockScriptedResponse::text(
        "<span id=\"1\">\nfn h() {\n    let v = 25;\n}\n</span>",
    ));
    // Unapproved hosted backend -> emits ConsentRequired, makes ZERO backend requests
    let blocked = engine
        .did_change(
            uri.clone(),
            2,
            Some((LineCol::new(1, 12), LineCol::new(1, 13))),
            "2",
            None,
        )
        .await
        .unwrap();
    assert!(blocked.iter().any(|e| matches!(
        e,
        EngineEvent::ConsentRequired { backend_id, .. } if backend_id == "hosted-mock"
    )));
    assert_eq!(inner.request_count(), 0);

    // Approve consent -> subsequent request succeeds!
    engine
        .approve_consent("hosted-mock", "https://api.hosted-test.example/v1")
        .unwrap();
    assert!(engine.status_snapshot().consent_approved);
    let allowed = engine.request_suggest(uri, true).await.unwrap();
    assert!(allowed.iter().any(|e| matches!(e, EngineEvent::Suggestion(_))));
    assert_eq!(inner.request_count(), 1);
}

#[tokio::test]
async fn e2e_hosted_backend_works_without_consent_by_default() {
    let vclock = Arc::new(VirtualClock::new(10_000));
    let inner = Arc::new(MockBackend::with_virtual_clock(
        MockProfile::Fast,
        22,
        vclock.clone(),
    ));
    let hosted: Arc<dyn BackendAdapter> = Arc::new(HostedMockAdapter(inner.clone()));
    let trace_sink = Arc::new(MemoryTraceSink::default());

    let mut cfg = mock_config(TriggerPreset::Eager, false);
    cfg.local_only = false;
    assert!(!cfg.security.require_egress_consent);

    let mut engine = TabdEngine::new(
        cfg,
        vclock,
        Some(hosted),
        None,
        trace_sink,
        None,
    )
    .unwrap();
    engine.set_position_encoding(PositionEncoding::Utf8);
    assert!(engine.status_snapshot().consent_approved);

    let uri = DocumentUri::from("file:///hosted_default.rs");
    engine
        .did_open(uri.clone(), None, "rust", 1, "fn h() {\n    let v = 1;\n}\n")
        .await
        .unwrap();

    inner.push_queued_response(MockScriptedResponse::text(
        "<span id=\"1\">\nfn h() {\n    let v = 25;\n}\n</span>",
    ));
    let events = engine
        .did_change(
            uri,
            2,
            Some((LineCol::new(1, 12), LineCol::new(1, 13))),
            "2",
            None,
        )
        .await
        .unwrap();
    assert!(!events
        .iter()
        .any(|e| matches!(e, EngineEvent::ConsentRequired { .. })));
    assert!(events.iter().any(|e| matches!(e, EngineEvent::Suggestion(_))));
    assert_eq!(inner.request_count(), 1);
}

fn named_mock_cfg(model: &str, effort: Option<ReasoningEffort>, ctx_tokens: usize) -> BackendConfig {
    BackendConfig {
        adapter: "mock".to_owned(),
        base_url: None,
        api_key_env: None,
        api_key_keychain: None,
        api_key_command: None,
        auth_scheme: None,
        model: model.to_owned(),
        format: PromptFormat::MarkerChat,
        fim_template: None,
        capabilities: Some(BackendCapabilities::mock()),
        context_tokens: Some(ctx_tokens),
        max_output_tokens: Some(512),
        requests_per_hour: Some(600),
        tokens_per_day: Some(1_000_000),
        tools: None,
        max_turns: None,
        reasoning_effort: effort,
        pricing: None,
    }
}

#[tokio::test]
async fn e2e_named_models_routing_per_role_and_language_override() {
    let tmp = TempDir::new("multi_model_routing");
    let helper_path = tmp.0.join("helper.rs");
    fs::write(
        &helper_path,
        "pub fn caller() {\n    target_fn(1);\n}\n",
    )
    .unwrap();

    let vclock = Arc::new(VirtualClock::new(10_000));
    let fast_mock = Arc::new(MockBackend::with_virtual_clock(
        MockProfile::Fast,
        1,
        vclock.clone(),
    ));
    let spec_mock = Arc::new(MockBackend::with_virtual_clock(
        MockProfile::Fast,
        5,
        vclock.clone(),
    ));
    let plan_mock = Arc::new(MockBackend::with_virtual_clock(
        MockProfile::Fast,
        2,
        vclock.clone(),
    ));
    let on_demand_mock = Arc::new(MockBackend::with_virtual_clock(
        MockProfile::Fast,
        3,
        vclock.clone(),
    ));
    let md_mock = Arc::new(MockBackend::with_virtual_clock(
        MockProfile::Fast,
        4,
        vclock.clone(),
    ));

    let mut cfg = Config::from_presets(BackendPreset::LocalSmall, TriggerPreset::Eager);
    cfg.fast = None;
    cfg.deep = None;
    cfg.models
        .insert("haiku_low".to_owned(), named_mock_cfg("haiku_low", Some(ReasoningEffort::Low), 100_000));
    cfg.models
        .insert("haiku_spec".to_owned(), named_mock_cfg("haiku_spec", Some(ReasoningEffort::Low), 100_000));
    cfg.models
        .insert("haiku_plan".to_owned(), named_mock_cfg("haiku_plan", Some(ReasoningEffort::High), 100_000));
    cfg.models
        .insert("haiku_demand".to_owned(), named_mock_cfg("haiku_demand", Some(ReasoningEffort::Medium), 100_000));
    cfg.models
        .insert("md_local".to_owned(), named_mock_cfg("md_local", None, 8192));
    cfg.routing = RoutingConfig {
        fast: Some("haiku_low".to_owned()),
        deep: Some("haiku_plan".to_owned()),
        plan: Some("haiku_plan".to_owned()),
        on_demand: Some("haiku_demand".to_owned()),
        speculative: Some("haiku_spec".to_owned()),
        fim: None,
    };
    cfg.overrides.push(ScopedOverride {
        language: Some("markdown".to_owned()),
        fast_model: Some("md_local".to_owned()),
        plan_enabled: Some(false),
        ..Default::default()
    });

    let mut named_models: HashMap<String, Arc<dyn BackendAdapter>> = HashMap::new();
    named_models.insert("haiku_low".to_owned(), fast_mock.clone());
    named_models.insert("haiku_spec".to_owned(), spec_mock.clone());
    named_models.insert("haiku_plan".to_owned(), plan_mock.clone());
    named_models.insert("haiku_demand".to_owned(), on_demand_mock.clone());
    named_models.insert("md_local".to_owned(), md_mock.clone());

    let mut ws_index = Bm25Index::new();
    let helper_uri = tabd_engine::path_to_uri(&helper_path);
    let ignore = tabd_core::IgnorePolicy::new(Some(&tmp.0), &[], tabd_core::DEFAULT_MAX_FILE_BYTES)
        .unwrap();
    ws_index.update_file(
        &helper_uri,
        &fs::read_to_string(&helper_path).unwrap(),
        &ignore,
    );

    let trace_sink = Arc::new(MemoryTraceSink::default());
    let mut engine = TabdEngine::new(cfg, vclock.clone(), None, None, trace_sink, Some(&tmp.0))
        .unwrap()
        .with_workspace_index(ws_index)
        .with_named_models(named_models);
    engine.set_position_encoding(PositionEncoding::Utf8);

    // 1. Rust file: fast edit routes to `haiku_low` with ReasoningEffort::Low
    let rs_uri = DocumentUri::from("file:///main.rs");
    engine
        .did_open(
            rs_uri.clone(),
            Some(tmp.0.join("main.rs")),
            "rust",
            1,
            "fn main() {\n    target_fn(1);\n}\n",
        )
        .await
        .unwrap();

    fast_mock.push_queued_response(MockScriptedResponse::text(
        "<span id=\"1\">\nfn main() {\n    target_fn_v2(10);\n}\n</span>",
    ));
    let evs = engine
        .did_change(
            rs_uri.clone(),
            2,
            Some((LineCol::new(1, 13), LineCol::new(1, 13))),
            "_v2",
            None,
        )
        .await
        .unwrap();
    assert!(evs.iter().any(|e| matches!(e, EngineEvent::Suggestion(_))));
    assert_eq!(fast_mock.request_count(), 1);
    assert_eq!(
        fast_mock.recorded_reasoning_efforts(),
        vec![Some(ReasoningEffort::Low)]
    );

    // 1b. Shown outcome triggers speculative depth-1 via `haiku_spec`
    let sid = evs
        .iter()
        .find_map(|e| match e {
            EngineEvent::Suggestion(s) => Some(s.id),
            _ => None,
        })
        .unwrap();
    spec_mock.push_queued_response(MockScriptedResponse::text(
        "<span id=\"1\">\nfn main() {\n    target_fn_v2(10);\n    println!(\"done\");\n}\n</span>",
    ));
    engine
        .report_outcome(Outcome::Shown {
            suggestion_id: sid,
            ts_ms: vclock.now_ms(),
        })
        .await
        .unwrap();
    assert_eq!(spec_mock.request_count(), 1);
    assert_eq!(
        spec_mock.recorded_reasoning_efforts(),
        vec![Some(ReasoningEffort::Low)]
    );

    // Reject suggestion so cache clears before manual on_demand call
    engine
        .report_outcome(Outcome::Rejected {
            suggestion_id: sid,
            ts_ms: vclock.now_ms(),
        })
        .await
        .unwrap();

    // 2. Manual on_demand routes to `haiku_demand` with ReasoningEffort::Medium
    on_demand_mock.push_queued_response(MockScriptedResponse::text(
        "<span id=\"1\">\nfn main() {\n    target_fn_v2(42);\n}\n</span>",
    ));
    let od_evs = engine.request_suggest(rs_uri.clone(), true).await.unwrap();
    assert!(od_evs.iter().any(|e| matches!(e, EngineEvent::Suggestion(_))));
    assert_eq!(on_demand_mock.request_count(), 1);
    assert_eq!(
        on_demand_mock.recorded_reasoning_efforts(),
        vec![Some(ReasoningEffort::Medium)]
    );

    // 3. Idle >1s closes the edit event and builds propagation plan via `haiku_plan` (`ReasoningEffort::High`)
    vclock.advance_ms(1_200);
    plan_mock.push_queued_response(MockScriptedResponse::text(
        "<span id=\"1\">\npub fn caller() {\n    target_fn_v2(1);\n}\n</span>",
    ));
    let _ = engine.poll_pause_timer().await.unwrap();
    assert_eq!(plan_mock.request_count(), 1);
    assert_eq!(
        plan_mock.recorded_reasoning_efforts(),
        vec![Some(ReasoningEffort::High)]
    );

    // 4. Markdown file overrides fast_model -> `md_local` (with None reasoning_effort)
    let md_uri = DocumentUri::from("file:///NOTES.md");
    engine
        .did_open(
            md_uri.clone(),
            Some(tmp.0.join("NOTES.md")),
            "markdown",
            1,
            "# Title\nhello\n",
        )
        .await
        .unwrap();
    md_mock.push_queued_response(MockScriptedResponse::text(
        "<span id=\"1\">\n# Title\nhello! world\n</span>",
    ));
    let md_evs = engine
        .did_change(
            md_uri,
            2,
            Some((LineCol::new(1, 5), LineCol::new(1, 5))),
            "!",
            None,
        )
        .await
        .unwrap();
    assert!(md_evs.iter().any(|e| matches!(e, EngineEvent::Suggestion(_))));
    assert_eq!(md_mock.request_count(), 1);
    assert_eq!(md_mock.recorded_reasoning_efforts(), vec![None]);
    // Confirm fast_mock / spec_mock / plan_mock / on_demand_mock were not called for markdown!
    assert_eq!(fast_mock.request_count(), 1);
    assert_eq!(spec_mock.request_count(), 1);
    assert_eq!(plan_mock.request_count(), 1);
    assert_eq!(on_demand_mock.request_count(), 1);
}

#[tokio::test]
async fn e2e_audit_ignore_coalescer_undo_plan_and_speculative_deep_file() {
    let tmp = TempDir::new("audit_e2e");
    let helper_path = tmp.0.join("helper.rs");
    fs::write(&helper_path, "pub fn use_it() {\n    old_sym();\n}\n").unwrap();

    let vclock = Arc::new(VirtualClock::new(10_000));
    let fast_mock = Arc::new(
        MockBackend::with_virtual_clock(MockProfile::Fast, 1, vclock.clone())
            .with_capabilities(BackendCapabilities::mock()),
    );
    let deep_mock = Arc::new(
        MockBackend::with_virtual_clock(MockProfile::Fast, 2, vclock.clone())
            .with_capabilities(BackendCapabilities::mock()),
    );
    let trace_sink = Arc::new(MemoryTraceSink::default());

    let mut cfg = mock_config(TriggerPreset::Balanced, true);
    cfg.filter.enabled = false;

    let ignore = tabd_core::IgnorePolicy::new(Some(&tmp.0), &[], tabd_core::DEFAULT_MAX_FILE_BYTES)
        .unwrap();
    let mut ws_index = Bm25Index::new();
    let helper_uri = tabd_engine::path_to_uri(&helper_path);
    ws_index.update_file(
        &helper_uri,
        &fs::read_to_string(&helper_path).unwrap(),
        &ignore,
    );

    let mut engine = TabdEngine::new(
        cfg,
        vclock.clone(),
        Some(fast_mock.clone()),
        Some(deep_mock.clone()),
        trace_sink.clone(),
        Some(&tmp.0),
    )
    .unwrap()
    .with_workspace_index(ws_index);
    engine.set_position_encoding(PositionEncoding::Utf8);

    // 1. Editing an open `.env` ignored file must NEVER enter EditCoalescer or trigger Plan.
    let env_uri = DocumentUri::from(format!("file://{}/.env", tmp.0.display()));
    engine
        .did_open(
            env_uri.clone(),
            Some(tmp.0.join(".env")),
            "dotenv",
            1,
            "CUSTOM_SECRET_VALUE=alpha\n",
        )
        .await
        .unwrap();
    engine
        .did_change(
            env_uri,
            2,
            Some((LineCol::new(0, 20), LineCol::new(0, 25))),
            "beta_hidden",
            None,
        )
        .await
        .unwrap();

    // Switching to main.rs closes any pending coalescer event -> must NOT have recorded `.env`!
    let mut lines = String::new();
    for i in 0..30 {
        lines.push_str(&format!("fn filler_{i}() {{}}\n"));
    }
    lines.push_str("fn old_sym() {\n    let v = \n}\n");
    let main_uri = DocumentUri::from(format!("file://{}/main.rs", tmp.0.display()));
    engine
        .did_open(main_uri.clone(), Some(tmp.0.join("main.rs")), "rust", 1, &lines)
        .await
        .unwrap();
    assert!(engine.coalescer().closed_events().is_empty());
    assert!(engine.coalescer().pending().is_none());

    // 2. Speculative follow-up in a >30 line file anchors around cursor line 31, not line 0!
    fast_mock.push_queued_response(MockScriptedResponse::text(
        "<span id=\"1\">\nfn old_sym() {\n    let v = 10;\n}\n</span>",
    ));
    fast_mock.push_queued_response(MockScriptedResponse::text(
        "<span id=\"1\">\nfn old_sym() {\n    let v = 10;\n    let w = v + 1;\n}\n</span>",
    ));
    engine
        .did_change(
            main_uri.clone(),
            2,
            Some((LineCol::new(31, 12), LineCol::new(31, 12))),
            "1",
            None,
        )
        .await
        .unwrap();
    vclock.advance_ms(500);
    let evs = engine.poll_pause_timer().await.unwrap();
    let s1 = evs
        .iter()
        .find_map(|e| match e {
            EngineEvent::Suggestion(s) => Some(s.clone()),
            _ => None,
        })
        .unwrap();
    engine
        .report_outcome(Outcome::Shown {
            suggestion_id: s1.id,
            ts_ms: vclock.now_ms(),
        })
        .await
        .unwrap();
    assert!(engine.cache().speculative_next().is_some());
    // Accept s1 -> promotes speculative, then type-through on promoted must NOT trigger depth-2!
    let reqs_before = fast_mock.request_count();
    let acc_evs = engine
        .report_outcome(Outcome::Accepted {
            suggestion_id: s1.id,
            ts_ms: vclock.now_ms(),
        })
        .await
        .unwrap();
    let promoted = acc_evs
        .iter()
        .find_map(|e| match e {
            EngineEvent::Suggestion(s) => Some(s.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(promoted.origin, SuggestionOrigin::Speculative);
    engine
        .report_outcome(Outcome::Shown {
            suggestion_id: promoted.id,
            ts_ms: vclock.now_ms(),
        })
        .await
        .unwrap();
    assert_eq!(fast_mock.request_count(), reqs_before);

    // 3. Build a plan, then verify Undo on origin clears plan with ZERO deep requests,
    //    and AcceptPlan re-verifies unopened SHA-256 at accept time!
    vclock.advance_ms(2_000);
    let _ = engine.poll_pause_timer().await.unwrap();
    engine
        .did_change(
            main_uri.clone(),
            3,
            Some((LineCol::new(30, 3), LineCol::new(30, 10))),
            "new_sym",
            None,
        )
        .await
        .unwrap();
    deep_mock.push_queued_response(MockScriptedResponse::text(
        "<span id=\"1\">\n    new_sym();\n</span>",
    ));
    vclock.advance_ms(1_100);
    let plan_evs = engine.poll_pause_timer().await.unwrap();
    let plan = plan_evs
        .iter()
        .find_map(|e| match e {
            EngineEvent::Plan(p) => Some(p.clone()),
            _ => None,
        })
        .unwrap();
    let deep_reqs_after_plan = deep_mock.request_count();

    // Undo on origin line 30 must clear plan and fire ZERO model requests!
    engine.classify_edit(main_uri.clone(), Some(4), "undo").unwrap();
    engine
        .did_change(
            main_uri.clone(),
            4,
            Some((LineCol::new(30, 3), LineCol::new(30, 10))),
            "old_sym",
            None,
        )
        .await
        .unwrap();
    assert!(engine.plan_queue().active_plan().is_none());
    assert_eq!(deep_mock.request_count(), deep_reqs_after_plan);
    let _ = plan;

    // Re-build plan cleanly, PreviewPlan, then mutate helper.rs on disk before AcceptPlan ->
    // AcceptPlan must re-verify SHA-256 and drop the modified unopened file!
    engine
        .did_change(
            main_uri.clone(),
            5,
            Some((LineCol::new(30, 3), LineCol::new(30, 10))),
            "new_sym",
            None,
        )
        .await
        .unwrap();
    deep_mock.push_queued_response(MockScriptedResponse::text(
        "<span id=\"1\">\n    new_sym();\n</span>",
    ));
    vclock.advance_ms(1_100);
    let plan2_evs = engine.poll_pause_timer().await.unwrap();
    let plan2 = plan2_evs
        .iter()
        .find_map(|e| match e {
            EngineEvent::Plan(p) => Some(p.clone()),
            _ => None,
        })
        .unwrap();
    engine
        .handle_plan_action(plan2.id, PlanActionKind::PreviewPlan)
        .await
        .unwrap();
    // External disk edit between PreviewPlan and AcceptPlan!
    fs::write(&helper_path, "// changed after preview\n").unwrap();
    let accepted_bulk = engine
        .handle_plan_action(plan2.id, PlanActionKind::AcceptPlan)
        .await
        .unwrap();
    assert!(
        !accepted_bulk
            .iter()
            .any(|e| matches!(e, EngineEvent::Suggestion(_))),
        "tampered unopened step must not be emitted on AcceptPlan"
    );
}

#[tokio::test]
async fn e2e_billing_cost_trace_and_status_snapshot() {
    let tmp = TempDir::new("billing_cost");
    let vclock = Arc::new(VirtualClock::new(20_000 * 86_400_000 + 1_000));
    let mock = Arc::new(MockBackend::with_virtual_clock(
        MockProfile::Fast,
        7,
        vclock.clone(),
    ));

    let mut cfg = Config::from_presets(BackendPreset::LocalSmall, TriggerPreset::Eager);
    let mut priced = named_mock_cfg("claude-haiku-5-5", Some(ReasoningEffort::Low), 100_000);
    priced.pricing = Some(PricingConfig::default_for_model("claude-haiku-5-5", false));
    cfg.fast = Some(priced);

    let trace_sink = Arc::new(MemoryTraceSink::default());
    let mut engine = TabdEngine::new(
        cfg,
        vclock.clone(),
        Some(mock.clone()),
        None,
        trace_sink.clone(),
        Some(&tmp.0),
    )
    .unwrap();

    let rs_uri = DocumentUri::from("file:///src/lib.rs");
    engine
        .did_open(
            rs_uri.clone(),
            Some(tmp.0.join("src/lib.rs")),
            "rust",
            1,
            "fn demo() {\n    let x = 1;\n}\n",
        )
        .await
        .unwrap();

    mock.push_queued_response(
        MockScriptedResponse::text("<span id=\"1\">\nfn demo() {\n    let x = 42;\n}\n</span>")
            .with_usage(TokenUsage {
                input_tokens: 1_000_000,
                cached_input_tokens: 600_000,
                cache_write_tokens: 200_000,
                output_tokens: 100_000,
                billing_multiplier: None,
                provider_cost_units: None,
            }),
    );

    let _ = engine.warm_active().await.unwrap();
    let evs = engine.request_suggest(rs_uri.clone(), true).await.unwrap();
    assert!(evs.iter().any(|e| matches!(e, EngineEvent::Suggestion(_))));

    let status = engine.status_snapshot();
    assert!(status.session_cost_usd >= 1.01 - 1e-9);
    assert!(status.session_cache_savings_usd >= 0.54 - 1e-9);
    assert!(status.total_input_tokens >= 1_000_000);
    assert_eq!(status.total_cached_input_tokens, 600_000);
    assert_eq!(status.total_output_tokens, 100_000);

    let records = trace_sink.records.lock().unwrap();
    let quota_events: Vec<_> = records
        .iter()
        .filter_map(|r| match &r.kind {
            TraceEventKind::QuotaUsage {
                model,
                role,
                language,
                cost_usd,
                cache_savings_usd,
                latency_ms,
                is_cache_hit,
                ..
            } => Some((
                model.clone(),
                role.clone(),
                language.clone(),
                *cost_usd,
                *cache_savings_usd,
                *latency_ms,
                *is_cache_hit,
            )),
            _ => None,
        })
        .collect();
    assert_eq!(quota_events.len(), 2);
    assert_eq!(quota_events[0].0, "claude-haiku-5-5");
    assert_eq!(quota_events[0].1, "warm");
    assert_eq!(quota_events[0].2.as_deref(), Some("rust"));

    assert_eq!(quota_events[1].0, "claude-haiku-5-5");
    assert_eq!(quota_events[1].1, "on_demand");
    assert_eq!(quota_events[1].2.as_deref(), Some("rust"));
    assert!((quota_events[1].3 - 1.01).abs() < 1e-9);
    assert!((quota_events[1].4 - 0.54).abs() < 1e-9);
    assert!(quota_events[1].5.is_some());
    assert!(quota_events[1].6);
}

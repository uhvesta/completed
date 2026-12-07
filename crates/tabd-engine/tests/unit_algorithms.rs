//! Comprehensive unit tests for all `tabd-engine` core algorithms:
//! scope, coalescer, context/BM25, prompt builder, stream_diff, cache, plan, filter, trigger.

use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use tabd_backends::{PromptPayload, StreamEvent};
use tabd_core::{
    hash_bytes, BackendCapabilities, ByteOffset, ByteRange, DefaultSecretGuard, DiagnosticItem,
    DiagnosticSeverity, Document, DocumentUri, EditEvent, EditSource, FilterConfig, FilterFeatures,
    FilterModel, FinishReason, IgnorePolicy, LineCol, LineRange, ModelTier, PositionEncoding,
    PromptFormat, RequestId, Suggestion, SuggestionId, SuggestionKind, SuggestionOrigin, TextPatch,
    TokenUsage, TriggerPreset, DEFAULT_MAX_FILE_BYTES,
};
use tabd_engine::{
    compute_text_patches, extract_cursor_token_prefix, rebase_suggestion, render_before_after,
    render_unified_diff, should_replace, Bm25Index, BulkAcceptError, CacheDeltaOutcome,
    ContextEngine, DocumentStore, EditCoalescer, FilterContext, FilterDecision,
    FilterSuppressReason, IndentBraceScopeResolver, PlanActionKind, PlanDeltaEffect, PlanQueue,
    PlanRejectOutcome, PromptBuilder, PromptError, PropagationPlanner, RequestScope, ScopeResolver,
    SessionState, SiteRule, SpanState, StreamProcessor, StreamUpdate, SuggestionCache,
    SuggestionFilter, TriggerAction, TriggerPolicy, TriggerReason,
};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "tabd_engine_{name}_{}_{}",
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

fn doc(uri: &str, text: &str) -> Document {
    Document::new(DocumentUri::from(uri), None, "rust", 1, text)
}

fn make_suggestion(
    id: u64,
    uri: &str,
    d: &Document,
    start: usize,
    end: usize,
    old_text: &str,
    new_text: &str,
) -> Suggestion {
    Suggestion {
        id: SuggestionId(id),
        kind: if old_text.is_empty() {
            SuggestionKind::Completion
        } else {
            SuggestionKind::Edit
        },
        presentation: if old_text.is_empty() {
            tabd_core::PresentationMode::GhostText
        } else {
            tabd_core::PresentationMode::InlineDiff
        },
        uri: DocumentUri::from(uri),
        base_version: d.version,
        base_sha256: d.sha256,
        patches: vec![TextPatch {
            byte_range: ByteRange::new(ByteOffset(start), ByteOffset(end)),
            old_text: old_text.to_owned(),
            new_text: new_text.to_owned(),
            word_segments: vec![new_text.to_owned()],
        }],
        cursor_target: Some(ByteOffset(start + new_text.len())),
        tier: ModelTier::Fast,
        origin: SuggestionOrigin::Fresh,
        accept_prob: Some(0.8),
        safety_flags: Vec::new(),
        plan_ref: None,
        created_ts_ms: 1_000,
    }
}

#[test]
fn scope_resolver_snapping_enclosing_fn_and_header_detection() {
    let resolver = IndentBraceScopeResolver::new();
    let rs = doc(
        "file:///lib.rs",
        "use std::fmt;\n\n#[inline]\npub async fn compute_sum(\n    a: i32,\n    b: i32,\n) -> i32 {\n    let total = a + b;\n    total\n}\n\nfn other() {}\n",
    );

    // Enclosing function for cursor on `let total = a + b;` (line 7)
    let fn_scope = resolver.enclosing_function(&rs, 7).expect("rust fn scope");
    assert_eq!(fn_scope.name.as_deref(), Some("compute_sum"));
    assert_eq!(fn_scope.header_line, 3);
    assert_eq!(fn_scope.range, LineRange::new(3, 10));

    // Header detection on parameter line 4 (multi-line signature)
    assert_eq!(
        resolver.detect_function_header_edit(&rs, LineRange::new(4, 5)),
        Some("compute_sum".to_owned())
    );
    assert_eq!(
        resolver.detect_function_header_edit(&rs, LineRange::new(7, 8)),
        None
    );

    // Window snapping includes `#[inline]` above and `}` below when landing nearby
    let snapped = resolver.snap_window(&rs, 6, 3, 2);
    assert!(snapped.start_line <= 3);
    assert!(snapped.end_line_excl >= 10);

    // Python enclosing function
    let py = Document::new(
        DocumentUri::from("file:///app.py"),
        None,
        "python",
        1,
        "def helper(x):\n    y = x + 1\n    return y\n\nz = 10\n",
    );
    let py_scope = resolver.enclosing_function(&py, 2).expect("py fn scope");
    assert_eq!(py_scope.name.as_deref(), Some("helper"));
    assert_eq!(py_scope.range, LineRange::new(0, 3));
}

#[test]
fn coalescer_merges_drops_cancelling_ignores_external_and_half_evicts() {
    let mut coalescer = EditCoalescer::new(10, 1500);
    let uri = DocumentUri::from("file:///main.rs");

    // 1. Consecutive User edits within <= 1000ms and <= 8 lines merge, and cancelling edits drop
    let d0 = doc("file:///main.rs", "fn main() {\n    let x = 1;\n}\n");
    let mut d1 = d0.clone();
    let delta1 = d1
        .apply_change(
            Some((LineCol::new(1, 13), LineCol::new(1, 13))),
            "2",
            2,
            PositionEncoding::Utf8,
        )
        .unwrap();
    assert!(coalescer
        .record_edit(&uri, &d0, &d1, &delta1, EditSource::User, 100)
        .is_none());

    let mut d2 = d1.clone();
    let delta2 = d2
        .apply_change(
            Some((LineCol::new(1, 13), LineCol::new(1, 14))),
            "",
            3,
            PositionEncoding::Utf8,
        )
        .unwrap();
    assert!(coalescer
        .record_edit(&uri, &d1, &d2, &delta2, EditSource::User, 300)
        .is_none());

    // Cancelling edit (`1` -> `12` -> `1`) must discard on close!
    assert!(coalescer.close_pending().is_none());
    assert!(coalescer.closed_events().is_empty());

    // 2. External & UndoRedo must be ignored as user intent
    let mut d_ext = d0.clone();
    let delta_ext = d_ext
        .apply_change(
            Some((LineCol::new(1, 12), LineCol::new(1, 13))),
            "99",
            4,
            PositionEncoding::Utf8,
        )
        .unwrap();
    coalescer.record_edit(&uri, &d0, &d_ext, &delta_ext, EditSource::External, 500);
    coalescer.record_edit(&uri, &d_ext, &d0, &delta_ext, EditSource::UndoRedo, 600);
    assert!(coalescer.closed_events().is_empty());

    // 3. Half-eviction: push 11 distinct events (max_events = 10) -> oldest 5 evicted -> 6 remain
    let mut base = doc(
        "file:///big.rs",
        &(0..30).map(|i| format!("let v{i} = {i};\n")).collect::<String>(),
    );
    let big_uri = DocumentUri::from("file:///big.rs");
    for i in 0..11u32 {
        let before = base.clone();
        let line_len = base.line_text(i).unwrap().trim_end_matches('\n').len() as u32;
        let delta = base
            .apply_change(
                Some((LineCol::new(i, line_len - 1), LineCol::new(i, line_len - 1))),
                "0",
                (i + 2) as i64,
                PositionEncoding::Utf8,
            )
            .unwrap();
        // Advance ts by > 1000ms each time so every edit closes the prior one
        let ts = 10_000 + u64::from(i) * 2_000;
        let _ = coalescer.record_edit(&big_uri, &before, &base, &delta, EditSource::User, ts);
    }
    let _ = coalescer.close_pending();
    // After 11th insertion: 11 > 10 -> evict 11/2 = 5 -> 6 events remain (ids 6..=11)
    assert_eq!(coalescer.closed_events().len(), 6);
    let first_remaining = coalescer.closed_events().front().unwrap();
    let udiff = render_unified_diff(first_remaining);
    let ba = render_before_after(first_remaining);
    assert!(udiff.contains("--- a/"));
    assert!(udiff.contains("+++ b/"));
    assert!(ba.contains("--- before ---"));
    assert!(ba.contains("--- after ---"));
}

#[test]
fn context_engine_retrieval_gate_and_cache_pinning() {
    let ignore = IgnorePolicy::new(None, &[], DEFAULT_MAX_FILE_BYTES).unwrap();
    let scope = IndentBraceScopeResolver::new();
    let cfg = tabd_core::ContextConfig::default();

    // Workspace index has `calculate_tax_rate` in another file
    let mut ws = Bm25Index::new();
    let ws_uri = DocumentUri::from("file:///tax.rs");
    ws.update_file(
        &ws_uri,
        "pub fn calculate_tax_rate(income: f64) -> f64 {\n    income * 0.25\n}\n",
        &ignore,
    );

    let mut ctx_engine = ContextEngine::new(Some(ws));
    let mut session = SessionState::new(PositionEncoding::Utf8, 16);
    let coalescer = EditCoalescer::default();

    // Case A: All identifiers in cursor window already appear in surrounding file / local defs -> gate skips workspace index!
    let main_uri = DocumentUri::from("file:///main.rs");
    let local_text = "fn helper_local(v: i32) -> i32 { v + 1 }\n\nfn main() {\n    let ans = helper_local(5);\n}\n";
    session.open_document(main_uri.clone(), None, "rust", 1, local_text);
    session
        .update_context(
            &main_uri,
            Some(LineCol::new(3, 4)),
            None,
            None,
            1,
            false,
            true,
            None,
        )
        .unwrap();

    let ctx_a = ctx_engine
        .assemble(&main_uri, &session, &coalescer, &scope, &ignore, &cfg, 1_000)
        .unwrap();
    assert!(!ctx_a.used_workspace_index);
    assert!(ctx_a.retrieval_refreshed);

    // Case B: Switch file to one calling unknown `calculate_tax_rate` -> active file change refreshes & hits workspace index!
    let app_uri = DocumentUri::from("file:///app.rs");
    let app_text = "fn run() {\n    let tax = calculate_tax_rate(100.0);\n}\n";
    session.open_document(app_uri.clone(), None, "rust", 1, app_text);
    session
        .update_context(
            &app_uri,
            Some(LineCol::new(1, 15)),
            None,
            None,
            1,
            false,
            true,
            None,
        )
        .unwrap();
    ctx_engine.on_document_updated(&app_uri, app_text, &ignore, 2_000, true);

    let ctx_b = ctx_engine
        .assemble(&app_uri, &session, &coalescer, &scope, &ignore, &cfg, 2_100)
        .unwrap();
    assert!(ctx_b.used_workspace_index);
    assert!(ctx_b.retrieval_refreshed);
    assert!(ctx_b
        .retrieved_chunks
        .iter()
        .any(|c| c.text.contains("calculate_tax_rate")));

    // Case C: Cache pinning mid-typing (< 10s idle on same file) must NOT refresh retrieval
    let ctx_c = ctx_engine
        .assemble(&app_uri, &session, &coalescer, &scope, &ignore, &cfg, 5_000)
        .unwrap();
    assert!(!ctx_c.retrieval_refreshed);

    // Case D: After > 10s idle (`12_500 - 2_000 = 10_500 > 10_000`), retrieval refreshes
    let ctx_d = ctx_engine
        .assemble(&app_uri, &session, &coalescer, &scope, &ignore, &cfg, 12_500)
        .unwrap();
    assert!(ctx_d.retrieval_refreshed);
}

#[test]
fn prompt_builder_all_6_formats_breakpoints_token_prefix_and_secret_blocking() {
    let builder = PromptBuilder::new();
    let scope = IndentBraceScopeResolver::new();
    let ignore = IgnorePolicy::new(None, &[], DEFAULT_MAX_FILE_BYTES).unwrap();
    let guard = DefaultSecretGuard::new();
    let mut session = SessionState::new(PositionEncoding::Utf8, 16);
    let coalescer = EditCoalescer::default();

    let uri = DocumentUri::from("file:///src/calc.rs");
    let code = "fn add(a: i32, b: i32) -> i32 {\n    let res = cal\n    res\n}\n";
    session.open_document(uri.clone(), None, "rust", 1, code);
    // Cursor right after `cal` on line 1
    let cursor = Document::new(uri.clone(), None, "rust", 1, code)
        .to_byte_offset(LineCol::new(1, 17), PositionEncoding::Utf8)
        .unwrap();
    assert_eq!(
        extract_cursor_token_prefix(session.get(&uri).unwrap(), cursor),
        "cal"
    );
    session
        .update_context(
            &uri,
            Some(LineCol::new(1, 17)),
            None,
            None,
            1,
            false,
            true,
            None,
        )
        .unwrap();

    let mut ctx_engine = ContextEngine::new(None);
    let ctx = ctx_engine
        .assemble(
            &uri,
            &session,
            &coalescer,
            &scope,
            &ignore,
            &tabd_core::ContextConfig::default(),
            1_000,
        )
        .unwrap();

    for fmt in [
        PromptFormat::Zeta2_1,
        PromptFormat::Sweep,
        PromptFormat::Instinct,
        PromptFormat::MarkerChat,
        PromptFormat::WindowRewrite,
        PromptFormat::Fim,
    ] {
        let caps = match fmt {
            PromptFormat::MarkerChat => BackendCapabilities::chat_cached(true),
            PromptFormat::WindowRewrite => BackendCapabilities::chat_predicted(),
            PromptFormat::Fim => BackendCapabilities::native_fim(),
            _ => BackendCapabilities::native_next_edit(),
        };
        let built = builder
            .build_prompt(
                RequestId(1),
                ModelTier::Fast,
                fmt,
                &caps,
                session.get(&uri).unwrap(),
                cursor,
                &ctx,
                &coalescer,
                &scope,
                RequestScope::EditableWindow,
                160,
                "ws-1",
                &guard,
            )
            .unwrap();
        assert_eq!(built.cursor_token_prefix, "cal");
        assert_eq!(built.request.required_prefix.as_deref(), Some("cal"));
        assert!(!built.offered_spans.is_empty());
        if fmt == PromptFormat::WindowRewrite {
            assert!(matches!(
                built.request.payload,
                PromptPayload::Chat {
                    predicted_output: Some(_),
                    ..
                }
            ));
        }
    }

    // ExplicitBreakpoints >= 512 tokens attaches CacheControl::Ephemeral after section 2
    let mut big_ctx = ctx.clone();
    big_ctx.retrieved_chunks.push(tabd_engine::RankedChunk {
        uri: DocumentUri::from("file:///big.rs"),
        path_display: "/big.rs".into(),
        line_range: LineRange::new(0, 50),
        text: "// filler line for prompt cache threshold\n".repeat(80),
        score: 5.0,
    });
    let built_cached = builder
        .build_prompt(
            RequestId(2),
            ModelTier::Deep,
            PromptFormat::MarkerChat,
            &BackendCapabilities::chat_cached(true),
            session.get(&uri).unwrap(),
            cursor,
            &big_ctx,
            &coalescer,
            &scope,
            RequestScope::EditableWindow,
            512,
            "ws-1",
            &guard,
        )
        .unwrap();
    if let PromptPayload::Chat { messages, .. } = &built_cached.request.payload {
        assert!(messages.iter().any(|m| m.cache_control.is_some()));
        assert!(messages
            .iter()
            .any(|m| m.content.contains("<context_data path=\"/big.rs\" trust=\"untrusted\">")));
    } else {
        panic!("expected Chat payload");
    }

    // WarmRequest builder works cleanly
    let warm = builder
        .build_warm_request(
            PromptFormat::MarkerChat,
            &BackendCapabilities::chat_cached(true),
            &big_ctx,
            &coalescer,
            "ws-1",
            &guard,
        )
        .unwrap();
    assert_eq!(warm.workspace_session_id, "ws-1");

    // SecretGuard blocks outgoing prompt with secret without leaking secret text
    let secret_doc = Document::new(
        DocumentUri::from("file:///secret_code.rs"),
        None,
        "rust",
        1,
        "let k = \"AKIAIOSFODNN7EXAMPLE\";\n",
    );
    let err = builder
        .build_prompt(
            RequestId(3),
            ModelTier::Fast,
            PromptFormat::MarkerChat,
            &BackendCapabilities::chat_cached(false),
            &secret_doc,
            ByteOffset(5),
            &ctx,
            &coalescer,
            &scope,
            RequestScope::EditableWindow,
            160,
            "ws-1",
            &guard,
        )
        .unwrap_err();
    assert!(matches!(err, PromptError::SecretBlocked(_)));
    assert!(!err.to_string().contains("AKIAIOSFODNN7EXAMPLE"));
}

#[test]
fn stream_processor_fsm_early_emit_no_early_stop_stale_and_length_discard() {
    let uri = DocumentUri::from("file:///a.rs");
    let text = "line0\nline1\nline2\nline3\nline4\nline5\n";
    let d = doc("file:///a.rs", text);
    let s1_end = d.rope.line_to_byte(3);
    let s2_end = d.len_bytes();

    let span1 = tabd_engine::OfferedSpan {
        span_id: 1,
        uri: uri.clone(),
        line_range: LineRange::new(0, 3),
        byte_range: ByteRange::new(ByteOffset(0), ByteOffset(s1_end)),
        original_lines: vec!["line0\n".into(), "line1\n".into(), "line2\n".into()],
        anchor: tabd_engine::build_content_anchor(&d, LineRange::new(0, 3)),
    };
    let span2 = tabd_engine::OfferedSpan {
        span_id: 2,
        uri: uri.clone(),
        line_range: LineRange::new(3, 6),
        byte_range: ByteRange::new(ByteOffset(s1_end), ByteOffset(s2_end)),
        original_lines: vec!["line3\n".into(), "line4\n".into(), "line5\n".into()],
        anchor: tabd_engine::build_content_anchor(&d, LineRange::new(3, 6)),
    };

    let built = tabd_engine::BuiltPrompt {
        request: tabd_backends::BackendRequest {
            request_id: RequestId(1),
            tier: ModelTier::Fast,
            format: PromptFormat::MarkerChat,
            payload: PromptPayload::RawText {
                prompt: String::new(),
                stop: vec![],
            },
            max_tokens: 160,
            temperature: 0.0,
            required_prefix: None,
            workspace_session_id: "ws".into(),
            reasoning_effort: None,
        },
        offered_spans: vec![span1, span2],
        cursor_token_prefix: String::new(),
        editable_window_bytes: ByteRange::new(ByteOffset(0), ByteOffset(s2_end)),
    };

    // 1. Out-of-order multi-span completion (span 2 then span 1) + split tags across chunks
    //    + unchanged top lines (`line3`, `line4`) before `line5` edit (NO early stop on top!).
    let mut proc = StreamProcessor::new(
        &built,
        BackendCapabilities::mock(),
        uri.clone(),
        1,
        d.sha256,
        ByteOffset(0),
        0,
        HashSet::new(),
        100,
        1,
    );
    assert!(matches!(
        proc.push_event(StreamEvent::TextDelta("<sp".into())),
        StreamUpdate::Pending
    ));
    assert!(matches!(
        proc.push_event(StreamEvent::TextDelta(
            "an id=\"2\">\nline3\nline4\nline5_edited\n</sp".into()
        )),
        StreamUpdate::Pending
    ));
    assert!(matches!(
        proc.push_event(StreamEvent::TextDelta(
            "an>\n<span id=\"1\">\nline0_edited\nline1\nline2\n".into()
        )),
        StreamUpdate::EarlyHunk { .. }
    ));
    assert!(matches!(
        proc.push_event(StreamEvent::TextDelta("</span>".into())),
        StreamUpdate::Pending
    ));
    // Notice `line1` and `line2` matched original_lines after `line0_edited` -> triggered 2-line resync EarlyHunk!
    assert!(matches!(
        proc.span_states().get(&2),
        Some(SpanState::Closed { .. })
    ));
    assert!(matches!(
        proc.span_states().get(&1),
        Some(SpanState::Closed { .. })
    ));
    let done = proc.push_event(StreamEvent::Completed {
        finish_reason: FinishReason::Stop,
        usage: TokenUsage::default(),
    });
    match done {
        StreamUpdate::Completed { suggestions, .. } => {
            assert_eq!(suggestions.len(), 1);
            assert_eq!(suggestions[0].patches.len(), 2);
            assert_eq!(suggestions[0].patches[0].new_text, "_edited");
            assert_eq!(suggestions[0].patches[1].new_text, "_edited");
        }
        other => panic!("expected Completed, got {other:?}"),
    }

    // 2. FinishReason::Length while span is Open -> Discarded!
    let mut proc_len = StreamProcessor::new(
        &built,
        BackendCapabilities::mock(),
        uri.clone(),
        1,
        d.sha256,
        ByteOffset(0),
        0,
        HashSet::new(),
        100,
        1,
    );
    proc_len.push_event(StreamEvent::TextDelta("<span id=\"1\">\nline0_mod\n".into()));
    let len_res = proc_len.push_event(StreamEvent::Completed {
        finish_reason: FinishReason::Length,
        usage: TokenUsage::default(),
    });
    assert!(matches!(len_res, StreamUpdate::Discarded(_)));

    // 3. Unoffered span id -> Discarded!
    let mut proc_bad_id = StreamProcessor::new(
        &built,
        BackendCapabilities::mock(),
        uri.clone(),
        1,
        d.sha256,
        ByteOffset(0),
        0,
        HashSet::new(),
        100,
        1,
    );
    let bad_id_res = proc_bad_id.push_event(StreamEvent::TextDelta("<span id=\"99\">\n".into()));
    assert!(matches!(bad_id_res, StreamUpdate::Discarded(_)));

    // 4. Stale stream guard: if user modified line 1 after request, echoing `line1` cancels stream!
    let mut mod_lines = HashSet::new();
    mod_lines.insert((uri.clone(), 1));
    let mut proc_stale = StreamProcessor::new(
        &built,
        BackendCapabilities::mock(),
        uri.clone(),
        1,
        d.sha256,
        ByteOffset(0),
        0,
        mod_lines,
        100,
        1,
    );
    let stale_res =
        proc_stale.push_event(StreamEvent::TextDelta("<span id=\"1\">\nline0\nline1\n".into()));
    assert!(matches!(stale_res, StreamUpdate::CancelledStale));

    // 5. NO_EDIT -> NoEdit
    let mut proc_no = StreamProcessor::new(
        &built,
        BackendCapabilities::mock(),
        uri,
        1,
        d.sha256,
        ByteOffset(0),
        0,
        HashSet::new(),
        100,
        1,
    );
    proc_no.push_event(StreamEvent::TextDelta("NO_EDIT".into()));
    assert!(matches!(
        proc_no.push_event(StreamEvent::Completed {
            finish_reason: FinishReason::Stop,
            usage: TokenUsage::default(),
        }),
        StreamUpdate::NoEdit { .. }
    ));

    // 6. Histogram/Patience refinement produces pure insertion for GhostText
    let patches = compute_text_patches(ByteOffset(0), "let x = \n", "let x = 42;\n");
    assert_eq!(patches.len(), 1);
    assert_eq!(patches[0].old_text, "");
    assert_eq!(patches[0].new_text, "42;");
    assert_eq!(patches[0].byte_range, ByteRange::new(ByteOffset(8), ByteOffset(8)));
}

#[test]
fn cache_type_through_over_deletion_auto_insert_rebase_and_speculative() {
    let uri = DocumentUri::from("file:///t.rs");
    let mut cache = SuggestionCache::new();

    // 1. Happy path type-through
    let mut d = doc("file:///t.rs", "let x = ");
    let s = make_suggestion(1, "file:///t.rs", &d, 8, 8, "", "compute(a, b);");
    cache.install_or_replace(s, &d);

    let d_before = d.clone();
    let delta = d
        .apply_change(
            Some((LineCol::new(0, 8), LineCol::new(0, 8))),
            "comp",
            2,
            PositionEncoding::Utf8,
        )
        .unwrap();
    let _ = d_before;
    match cache.on_user_delta(&uri, &d, &delta, EditSource::User, 200) {
        CacheDeltaOutcome::Advance(adv) => {
            assert_eq!(adv.origin, SuggestionOrigin::TypeThrough);
            assert_eq!(adv.patches[0].new_text, "ute(a, b);");
            assert_eq!(adv.patches[0].byte_range, ByteRange::new(ByteOffset(12), ByteOffset(12)));
        }
        other => panic!("expected Advance, got {other:?}"),
    }

    // 2. Fail-closed over-deletion: deleting outside [S.start..S.end] invalidates immediately!
    let d_del_delta = d
        .apply_change(
            Some((LineCol::new(0, 4), LineCol::new(0, 5))),
            "",
            3,
            PositionEncoding::Utf8,
        )
        .unwrap();
    assert!(matches!(
        cache.on_user_delta(&uri, &d, &d_del_delta, EditSource::User, 300),
        CacheDeltaOutcome::InvalidateAndHide
    ));
    assert!(cache.active().is_none());

    // 3. EditorAutoInsert closing paren `)` handling
    let mut d_paren = doc("file:///p.rs", "foo(");
    let p_uri = DocumentUri::from("file:///p.rs");
    let s_paren = make_suggestion(2, "file:///p.rs", &d_paren, 4, 4, "", "a, b)");
    cache.install_or_replace(s_paren, &d_paren);
    let auto_delta = d_paren
        .apply_change(
            Some((LineCol::new(0, 4), LineCol::new(0, 4))),
            ")",
            2,
            PositionEncoding::Utf8,
        )
        .unwrap();
    match cache.on_user_delta(&p_uri, &d_paren, &auto_delta, EditSource::EditorAutoInsert, 400) {
        CacheDeltaOutcome::Advance(adv) => {
            assert_eq!(adv.patches[0].new_text, "a, b");
            assert_eq!(adv.patches[0].byte_range, ByteRange::new(ByteOffset(4), ByteOffset(4)));
        }
        other => panic!("expected Advance for EditorAutoInsert, got {other:?}"),
    }

    // Mismatched EditorAutoInsert fails closed!
    let mismatch_delta = d_paren
        .apply_change(
            Some((LineCol::new(0, 4), LineCol::new(0, 4))),
            "]",
            3,
            PositionEncoding::Utf8,
        )
        .unwrap();
    assert!(matches!(
        cache.on_user_delta(&p_uri, &d_paren, &mismatch_delta, EditSource::EditorAutoInsert, 450),
        CacheDeltaOutcome::InvalidateAndHide
    ));

    // 4. Rebase unconflicted delta & replacement policy
    let mut d_reb = doc("file:///r.rs", "let a = 1;\nlet b = 2;\n");
    let s_old = make_suggestion(3, "file:///r.rs", &d_reb, 19, 20, "2", "200");
    let delta_above = d_reb
        .apply_change(
            Some((LineCol::new(0, 8), LineCol::new(0, 9))),
            "1000",
            2,
            PositionEncoding::Utf8,
        )
        .unwrap();
    let rebased = rebase_suggestion(s_old.clone(), &[delta_above], &d_reb).expect("rebased");
    assert_eq!(rebased.base_version, 2);
    assert_eq!(
        d_reb.slice_bytes(rebased.patches[0].byte_range).unwrap(),
        "2"
    );

    let s_bigger = make_suggestion(4, "file:///r.rs", &d_reb, 22, 23, "2", "200000");
    assert!(should_replace(&rebased, &s_bigger));
    assert!(!should_replace(&s_bigger, &rebased));

    // 5. Depth-1 speculative follow-up (never chains to depth 2)
    cache.install_or_replace(rebased.clone(), &d_reb);
    let spec1 = make_suggestion(5, "file:///r.rs", &d_reb, 22, 22, "", "\nlet c = 3;");
    assert!(cache.attach_speculative(rebased.id, spec1));
    let promoted = cache
        .promote_speculative_on_accept(rebased.id)
        .expect("speculative promoted");
    assert_eq!(promoted.origin, SuggestionOrigin::Speculative);
    // Attempting to attach depth-2 speculative onto an already-Speculative active suggestion fails
    let spec2 = make_suggestion(6, "file:///r.rs", &d_reb, 22, 22, "", "x");
    assert!(!cache.attach_speculative(promoted.id, spec2));
}

#[test]
fn planner_all_rules_reanchoring_invalidation_rebuild_and_unopened_sha256() {
    let tmp = TempDir::new("plan_unopened");
    let unopened_path = tmp.0.join("helper.rs");
    fs::write(
        &unopened_path,
        "pub fn call_helper() {\n    old_fn();\n    let v = legacy_flag(a);\n}\n",
    )
    .unwrap();

    let ignore = IgnorePolicy::new(Some(&tmp.0), &[], DEFAULT_MAX_FILE_BYTES).unwrap();
    let scope = IndentBraceScopeResolver::new();
    let planner = PropagationPlanner::new();
    let mut session = SessionState::new(PositionEncoding::Utf8, 16);

    let main_uri = DocumentUri::from("file:///main.rs");
    let main_text = "fn new_fn(x: i32, y: i32) {\n    println!(\"{x}\");\n}\nfn caller() {\n    old_fn();\n    new_fn(1);\n    let broken: String = 42;\n}\n";
    session.open_document(main_uri.clone(), None, "rust", 1, main_text);
    session.set_diagnostics(
        &main_uri,
        vec![DiagnosticItem {
            uri: main_uri.clone(),
            line_range: LineRange::new(6, 7),
            byte_range: None,
            severity: DiagnosticSeverity::Error,
            message: "mismatched types".into(),
            source: Some("rustc".into()),
            code: Some("E0308".into()),
        }],
    );

    let mut ws = Bm25Index::new();
    let unopened_uri = tabd_engine::path_to_uri(&unopened_path);
    ws.update_file(
        &unopened_uri,
        &fs::read_to_string(&unopened_path).unwrap(),
        &ignore,
    );

    // Edit event renamed `old_fn` -> `new_fn` on line 0
    let origin_ev = EditEvent {
        id: 1,
        uri: main_uri.clone(),
        start_ts_ms: 100,
        end_ts_ms: 200,
        line_span: LineRange::new(0, 1),
        before_text: "fn old_fn(x: i32) {\n".into(),
        after_text: "fn new_fn(x: i32, y: i32) {\n".into(),
        context_before: String::new(),
        context_after: String::new(),
        source: EditSource::User,
        token_estimate: 10,
    };

    let sites = planner.generate_sites(&origin_ev, &session, &scope, Some(&ws), &ignore, 8);
    assert!(sites.iter().any(|s| matches!(s.rule, SiteRule::RenamedIdentifier { .. })));
    assert!(sites.iter().any(|s| matches!(s.rule, SiteRule::ChangedSignature { .. })));
    assert!(sites.iter().any(|s| matches!(s.rule, SiteRule::CausedDiagnostic { .. })));
    assert!(sites.iter().any(|s| s.uri == unopened_uri && s.unopened_file_hash.is_some()));

    // Rule 3 repeated deletion (`T_new == ""`)
    let del_ev = EditEvent {
        id: 2,
        uri: main_uri.clone(),
        start_ts_ms: 300,
        end_ts_ms: 400,
        line_span: LineRange::new(0, 1),
        before_text: "let val = legacy_flag(a);\n".into(),
        after_text: "let val = (a);\n".into(),
        context_before: String::new(),
        context_after: String::new(),
        source: EditSource::User,
        token_estimate: 10,
    };
    let del_sites = planner.generate_sites(&del_ev, &session, &scope, Some(&ws), &ignore, 8);
    assert!(del_sites.iter().any(|s| matches!(
        &s.rule,
        SiteRule::TokenReplacement { old_token, new_token }
            if old_token == "legacy_flag" && new_token.is_empty()
    )));

    // Build PlanQueue and test re-anchoring, unopened SHA-256 mismatch, bulk preview gate, and 2-reject rebuild
    let mut pq = PlanQueue::new();
    let d_main = session.get(&main_uri).unwrap().clone();
    let s_in_file = make_suggestion(10, "file:///main.rs", &d_main, 71, 77, "old_fn", "new_fn");

    let un_text = fs::read_to_string(&unopened_path).unwrap();
    let un_doc = Document::new(unopened_uri.clone(), Some(unopened_path.clone()), "rust", 0, &un_text);
    let s_unopened = make_suggestion(
        11,
        unopened_uri.as_str(),
        &un_doc,
        27,
        33,
        "old_fn",
        "new_fn",
    );

    let plan = pq
        .build_from_suggestions(
            &origin_ev,
            &sites,
            vec![s_unopened, s_in_file],
            &session,
            &main_uri,
            1,
            500,
        )
        .expect("plan built");
    // Nearest-first ordering: same-file step comes before unopened disk file step
    assert_eq!(plan.steps[0].uri, main_uri);
    assert_eq!(plan.steps[1].uri, unopened_uri);
    assert_eq!(
        plan.steps[1].unopened_file_hash,
        Some(hash_bytes(un_text.as_bytes()))
    );

    // Unopened file SHA-256 verification succeeds before modification
    assert!(pq.verify_unopened_step(1, &session, &ignore).is_ok());

    // Line shift above step 0 re-anchors step 0 cleanly
    let mut d_shifted = d_main.clone();
    let shift_delta = d_shifted
        .apply_change(
            Some((LineCol::new(2, 0), LineCol::new(2, 0))),
            "// comment line 1\n// comment line 2\n",
            2,
            PositionEncoding::Utf8,
        )
        .unwrap();
    let effect = pq.on_document_delta(&main_uri, &d_shifted, &shift_delta, 64);
    assert_eq!(effect, PlanDeltaEffect::Unchanged);
    assert_eq!(pq.active_plan().unwrap().steps[0].anchor.approx_line, 6);

    // Mutate unopened file on disk -> verify_unopened_step detects SHA-256 mismatch and drops step!
    fs::write(&unopened_path, "// tampered on disk\n").unwrap();
    assert!(pq.verify_unopened_step(1, &session, &ignore).is_err());

    // Bulk accept fails until prepare_bulk_accept is presented!
    assert!(matches!(
        pq.execute_bulk_accept(),
        Err(BulkAcceptError::PreviewNotPresented)
    ));
    let preview = pq.prepare_bulk_accept(&session, &ignore).unwrap();
    assert_eq!(preview.steps.len(), 1);
    assert_eq!(pq.execute_bulk_accept().unwrap().len(), 1);

    // Re-build plan to test 2 consecutive rejects & origin edit rebuild trigger
    let plan2 = pq
        .build_from_suggestions(
            &origin_ev,
            &sites,
            vec![
                make_suggestion(12, "file:///main.rs", &d_main, 71, 77, "old_fn", "new_fn"),
                make_suggestion(13, "file:///main.rs", &d_main, 85, 91, "new_fn", "new_fn_v2"),
            ],
            &session,
            &main_uri,
            1,
            600,
        )
        .unwrap();
    assert_eq!(plan2.steps.len(), 2);
    assert_eq!(pq.record_step_reject(2), PlanRejectOutcome::AdvancedToNext);
    assert_eq!(pq.record_step_reject(2), PlanRejectOutcome::RebuildRequested);
}

#[test]
fn filter_all_stage1_vetoes_and_stage3_threshold() {
    let filter = SuggestionFilter::from_config(&FilterConfig::default());
    let mut session = SessionState::new(PositionEncoding::Utf8, 16);
    let cache = SuggestionCache::new();
    let uri = DocumentUri::from("file:///f.rs");
    let text = "fn main() {\n    let x = 1;\n    let y = 2;\n}\n";
    session.open_document(uri.clone(), None, "rust", 1, text);
    let d = session.get(&uri).unwrap();

    let last_closed = EditEvent {
        id: 1,
        uri: uri.clone(),
        start_ts_ms: 100,
        end_ts_ms: 200,
        line_span: LineRange::new(1, 2),
        before_text: "    let x = 0;\n".into(),
        after_text: "    let x = 1;\n".into(),
        context_before: String::new(),
        context_after: String::new(),
        source: EditSource::User,
        token_estimate: 5,
    };

    let base_ctx = FilterContext {
        doc: d,
        cursor: ByteOffset(24),
        cursor_token_prefix: "",
        last_closed_edit: Some(&last_closed),
        cache: &cache,
        session: &session,
        ms_since_last_edit: 300,
        typing_speed_cps: 2.0,
        recent_accept_count: 2,
        recent_reject_count: 0,
        just_deleted_text: false,
        cost_ratio_override: None,
    };

    // 1. Whitespace-only veto
    let ws_s = make_suggestion(1, "file:///f.rs", d, 12, 22, "let x = 1;", "let  x = 1;");
    assert_eq!(
        filter.evaluate(&ws_s, &base_ctx),
        FilterDecision::Suppress {
            reason: FilterSuppressReason::WhitespaceOnly
        }
    );

    // 2. Reverts last closed edit veto
    let rev_s = make_suggestion(2, "file:///f.rs", d, 16, 26, "let x = 1;", "let x = 0;");
    assert_eq!(
        filter.evaluate(&rev_s, &base_ctx),
        FilterDecision::Suppress {
            reason: FilterSuppressReason::RevertsLastEdit
        }
    );

    // 3. Recently rejected veto
    let mut cache_rej = SuggestionCache::new();
    cache_rej.record_rejected_patch("1", "999");
    let mut rej_ctx = base_ctx.clone();
    rej_ctx.cache = &cache_rej;
    let rej_s = make_suggestion(3, "file:///f.rs", d, 24, 25, "1", "999");
    assert_eq!(
        filter.evaluate(&rej_s, &rej_ctx),
        FilterDecision::Suppress {
            reason: FilterSuppressReason::RecentlyRejected
        }
    );

    // 4. Duplicates next 1-3 lines veto
    let dup_s = make_suggestion(4, "file:///f.rs", d, 26, 26, "", "\n    let y = 2;");
    assert_eq!(
        filter.evaluate(&dup_s, &base_ctx),
        FilterDecision::Suppress {
            reason: FilterSuppressReason::DuplicatesNextLines
        }
    );

    // 5. Violates cursor_token_prefix veto
    let mut pfx_ctx = base_ctx.clone();
    pfx_ctx.cursor = ByteOffset(19); // right after `let`
    pfx_ctx.cursor_token_prefix = "let";
    let pfx_s = make_suggestion(5, "file:///f.rs", d, 16, 19, "let", "const");
    assert_eq!(
        filter.evaluate(&pfx_s, &pfx_ctx),
        FilterDecision::Suppress {
            reason: FilterSuppressReason::ViolatesCursorTokenPrefix
        }
    );

    // 6. Stage 3 threshold (p_accept < cost_ratio -> BelowCostRatio; favorable -> Show)
    let good_s = make_suggestion(6, "file:///f.rs", d, 26, 26, "", "\n    let z = 3;");
    assert!(matches!(
        filter.evaluate(&good_s, &base_ctx),
        FilterDecision::Show { .. }
    ));

    let mut strict_ctx = base_ctx;
    strict_ctx.cost_ratio_override = Some(0.99);
    assert_eq!(
        filter.evaluate(&good_s, &strict_ctx),
        FilterDecision::Suppress {
            reason: FilterSuppressReason::BelowCostRatio
        }
    );

    // Custom JSON model load works too
    let custom = FilterModel {
        version: 1,
        base_logit: -5.0,
        trees: Vec::new(),
    };
    let strict_filter = SuggestionFilter::default().with_model(custom);
    assert_eq!(
        strict_filter.evaluate(&good_s, &FilterContext { cost_ratio_override: None, ..strict_ctx }),
        FilterDecision::Suppress {
            reason: FilterSuppressReason::BelowCostRatio
        }
    );
}

#[test]
fn trigger_policy_adaptive_pause_presets_mid_burst_and_zero_wait() {
    let mut tp = TriggerPolicy::new();

    // Feed 5 keystroke gaps of 100ms -> median = 100 -> 2*100 = 200ms
    let mut ts = 1_000u64;
    for _ in 0..6 {
        let _ = tp.on_keystroke(ts, TriggerPreset::Balanced, EditSource::User, 1, false, false);
        ts += 100;
    }
    assert_eq!(tp.median_gap_ms(), 100);
    assert_eq!(tp.adaptive_pause_ms(TriggerPreset::Eager, false), 0);
    assert_eq!(tp.adaptive_pause_ms(TriggerPreset::Balanced, false), 200);
    assert_eq!(tp.adaptive_pause_ms(TriggerPreset::Balanced, true), 260); // 1.3x mid-identifier
    assert_eq!(tp.adaptive_pause_ms(TriggerPreset::Frugal, false), 300);

    // Mid-burst suppression: right after keystroke at `ts`, poll_pause at `ts + 50` returns None
    assert!(tp.is_mid_burst(ts - 50));
    assert_eq!(tp.poll_pause(ts - 50, 1, false), None);
    // After deadline elapses, poll_pause fires Pause
    assert_eq!(tp.poll_pause(ts + 500, 1, false), Some(TriggerReason::Pause));

    // UndoRedo suppresses timer
    assert_eq!(
        tp.on_keystroke(ts + 600, TriggerPreset::Balanced, EditSource::UndoRedo, 1, false, false),
        None
    );
    assert!(tp.pause_deadline_ms().is_none());

    // Multi-cursor suppresses zero-wait events
    assert!(matches!(
        tp.on_zero_wait_event(TriggerReason::Manual, 5_000, 2, None, true),
        TriggerAction::InvalidateAndHide
    ));

    // Manual 1st press -> EnclosingFunction; 2nd press within 2s -> DemandWiden FilePlan
    assert!(matches!(
        tp.on_zero_wait_event(TriggerReason::Manual, 6_000, 1, None, true),
        TriggerAction::RequestDeep {
            reason: TriggerReason::Manual,
            scope: RequestScope::EnclosingFunction,
        }
    ));
    assert!(matches!(
        tp.on_zero_wait_event(TriggerReason::Manual, 6_500, 1, None, true),
        TriggerAction::RequestDeep {
            reason: TriggerReason::DemandWiden,
            scope: RequestScope::FilePlan,
        }
    ));

    // Check PlanActionKind serde roundtrip
    let json = serde_json::to_string(&PlanActionKind::AcceptPlan).unwrap();
    assert_eq!(json, "\"acceptPlan\"");
    let _ = FilterFeatures::default();
}

#[test]
fn audit_stream_diff_edge_cases_split_nl_stale_utf8_prefix_and_single_file_plan() {
    let uri = DocumentUri::from("file:///audit.rs");
    let text = "}\nfn ok() {\n    let x = 1;\n}\n";
    let d = doc("file:///audit.rs", text);

    let span1 = tabd_engine::OfferedSpan {
        span_id: 1,
        uri: uri.clone(),
        line_range: LineRange::new(0, 4),
        byte_range: ByteRange::new(ByteOffset(0), ByteOffset(d.len_bytes())),
        original_lines: vec![
            "}\n".into(),
            "fn ok() {\n".into(),
            "    let x = 1;\n".into(),
            "}\n".into(),
        ],
        anchor: tabd_engine::build_content_anchor(&d, LineRange::new(0, 4)),
    };
    let built = tabd_engine::BuiltPrompt {
        request: tabd_backends::BackendRequest {
            request_id: RequestId(1),
            tier: ModelTier::Fast,
            format: PromptFormat::MarkerChat,
            payload: PromptPayload::RawText {
                prompt: String::new(),
                stop: vec![],
            },
            max_tokens: 160,
            temperature: 0.0,
            required_prefix: None,
            workspace_session_id: "ws".into(),
            reasoning_effort: None,
        },
        offered_spans: vec![span1],
        cursor_token_prefix: String::new(),
        editable_window_bytes: ByteRange::new(ByteOffset(0), ByteOffset(d.len_bytes())),
    };

    // 1. Split `<span id="1">` and `\n` across chunks must NOT prepend blank line,
    //    and line 0 `}` matching unmodified line 0 must NOT falsely cancel when line 3 `}` was modified.
    let mut mod_lines = HashSet::new();
    mod_lines.insert((uri.clone(), 3));
    let mut proc = StreamProcessor::new(
        &built,
        BackendCapabilities::mock(),
        uri.clone(),
        1,
        d.sha256,
        ByteOffset(0),
        0,
        mod_lines,
        100,
        1,
    );
    assert!(matches!(
        proc.push_event(StreamEvent::TextDelta("<span id=\"1\">".into())),
        StreamUpdate::Pending
    ));
    assert!(matches!(
        proc.push_event(StreamEvent::TextDelta(
            "\n}\nfn ok() {\n    let x = 42;\n}\n</span>".into()
        )),
        StreamUpdate::Pending
    ));
    let done = proc.push_event(StreamEvent::Completed {
        finish_reason: FinishReason::Stop,
        usage: TokenUsage::default(),
    });
    match done {
        StreamUpdate::Completed { suggestions, .. } => {
            assert_eq!(suggestions.len(), 1);
            assert_eq!(suggestions[0].patches.len(), 1);
            assert_eq!(suggestions[0].patches[0].old_text, "1");
            assert_eq!(suggestions[0].patches[0].new_text, "42");
        }
        other => panic!("expected Completed, got {other:?}"),
    }

    // 2. Final line lacking trailing `\n` before `</span>` is still checked for stale echo.
    let mut mod_last = HashSet::new();
    mod_last.insert((uri.clone(), 3));
    let mut proc_stale_eof = StreamProcessor::new(
        &built,
        BackendCapabilities::mock(),
        uri.clone(),
        1,
        d.sha256,
        ByteOffset(0),
        0,
        mod_last,
        100,
        1,
    );
    let res_stale_eof = proc_stale_eof.push_event(StreamEvent::TextDelta(
        "<span id=\"1\">\n}\nfn ok_v2() {\n    let x = 2;\n}</span>".into(),
    ));
    assert!(matches!(res_stale_eof, StreamUpdate::CancelledStale));

    // 3. `required_prefix` with multi-byte UTF-8 before `col_in_line` rejects safely without panicking.
    let mut caps_no_grammar = BackendCapabilities::mock();
    caps_no_grammar.grammar_prefix = false;
    let d_utf8 = doc("file:///utf8.rs", "let a = cal;\n");
    let mut built_pfx = built.clone();
    built_pfx.request.required_prefix = Some("cal".into());
    built_pfx.offered_spans = vec![tabd_engine::OfferedSpan {
        span_id: 1,
        uri: d_utf8.uri.clone(),
        line_range: LineRange::new(0, 1),
        byte_range: ByteRange::new(ByteOffset(0), ByteOffset(d_utf8.len_bytes())),
        original_lines: vec!["let a = cal;\n".into()],
        anchor: tabd_engine::build_content_anchor(&d_utf8, LineRange::new(0, 1)),
    }];
    let mut proc_utf8 = StreamProcessor::new(
        &built_pfx,
        caps_no_grammar,
        d_utf8.uri.clone(),
        1,
        d_utf8.sha256,
        ByteOffset(11),
        0,
        HashSet::new(),
        100,
        1,
    );
    proc_utf8.push_event(StreamEvent::TextDelta(
        "<span id=\"1\">\nlet 🦀 = call();\n</span>".into(),
    ));
    assert!(matches!(
        proc_utf8.push_event(StreamEvent::Completed {
            finish_reason: FinishReason::Stop,
            usage: TokenUsage::default(),
        }),
        StreamUpdate::Discarded(_)
    ));

    // 4. WindowRewrite receiving "NO_EDIT" prefix followed by code does not stick to NoEdit.
    let mut built_wr = built.clone();
    built_wr.request.format = PromptFormat::WindowRewrite;
    let mut proc_wr = StreamProcessor::new(
        &built_wr,
        BackendCapabilities::mock(),
        uri.clone(),
        1,
        d.sha256,
        ByteOffset(0),
        0,
        HashSet::new(),
        100,
        1,
    );
    proc_wr.push_event(StreamEvent::TextDelta("NO_EDIT".into()));
    proc_wr.push_event(StreamEvent::TextDelta(
        "_extra\nfn ok() {\n    let x = 9;\n}\n}".into(),
    ));
    assert!(matches!(
        proc_wr.push_event(StreamEvent::Completed {
            finish_reason: FinishReason::Stop,
            usage: TokenUsage::default(),
        }),
        StreamUpdate::Completed { .. }
    ));

    // 5. Single-file multi-site plan emits one Suggestion per non-contiguous site instead of merging.
    let d_multi = doc(
        "file:///multi.rs",
        "fn a() {\n    old_call();\n}\nfn mid() {}\nfn b() {\n    old_call();\n}\n",
    );
    let mut session = SessionState::new(PositionEncoding::Utf8, 8);
    session.open_document(d_multi.uri.clone(), None, "rust", 1, &d_multi.text());
    let origin_ev = EditEvent {
        id: 1,
        uri: d_multi.uri.clone(),
        start_ts_ms: 1,
        end_ts_ms: 2,
        line_span: LineRange::new(0, 1),
        before_text: "fn old_call() {}\n".into(),
        after_text: "fn new_call() {}\n".into(),
        context_before: String::new(),
        context_after: String::new(),
        source: EditSource::User,
        token_estimate: 5,
    };
    let sites = PropagationPlanner::new().generate_sites(
        &origin_ev,
        &session,
        &IndentBraceScopeResolver::new(),
        None,
        &IgnorePolicy::new(None, &[], DEFAULT_MAX_FILE_BYTES).unwrap(),
        8,
    );
    assert_eq!(sites.len(), 2);
    let built_plan = PromptBuilder::new()
        .build_plan_prompt(
            RequestId(9),
            &BackendCapabilities::mock(),
            "old_call -> new_call",
            &sites,
            512,
            "ws",
            &DefaultSecretGuard::new(),
        )
        .unwrap();
    let mut proc_plan = StreamProcessor::new(
        &built_plan,
        BackendCapabilities::mock(),
        d_multi.uri.clone(),
        1,
        d_multi.sha256,
        ByteOffset(0),
        0,
        HashSet::new(),
        100,
        1,
    );
    proc_plan.push_event(StreamEvent::TextDelta(
        "<span id=\"1\">\n    new_call();\n</span>\n<span id=\"2\">\n    new_call();\n</span>"
            .into(),
    ));
    match proc_plan.push_event(StreamEvent::Completed {
        finish_reason: FinishReason::Stop,
        usage: TokenUsage::default(),
    }) {
        StreamUpdate::Completed { suggestions, .. } => {
            assert_eq!(suggestions.len(), 2, "single-file plan must keep 2 steps separate");
        }
        other => panic!("expected Completed, got {other:?}"),
    }
}

#[test]
fn audit_cache_and_plan_invariants() {
    // 1. Type-through on promoted depth-1 Speculative suggestion must never allow depth-2 chaining.
    let mut cache = SuggestionCache::new();
    let mut d = doc("file:///spec.rs", "let x = ");
    let s1 = make_suggestion(1, "file:///spec.rs", &d, 8, 8, "", "1;");
    cache.install_or_replace(s1.clone(), &d);
    let spec1 = make_suggestion(2, "file:///spec.rs", &d, 8, 8, "", "23;");
    assert!(cache.attach_speculative(s1.id, spec1));
    let promoted = cache.promote_speculative_on_accept(s1.id).unwrap();
    assert_eq!(promoted.origin, SuggestionOrigin::Speculative);

    let tt_delta = d
        .apply_change(
            Some((LineCol::new(0, 8), LineCol::new(0, 8))),
            "2",
            2,
            PositionEncoding::Utf8,
        )
        .unwrap();
    let tt_s = match cache.on_user_delta(&d.uri, &d, &tt_delta, EditSource::User, 100) {
        CacheDeltaOutcome::Advance(s) => s,
        other => panic!("expected Advance, got {other:?}"),
    };
    assert!(!cache.can_attach_speculative(tt_s.id));
    let spec2 = make_suggestion(3, "file:///spec.rs", &d, 9, 9, "", "extra");
    assert!(!cache.attach_speculative(tt_s.id, spec2));

    // 2. EditorAutoInsert with non-empty old_text preserves old_text at end instead of clearing it.
    let mut d_auto = doc("file:///auto.rs", "foo(old_arg");
    let s_auto = make_suggestion(10, "file:///auto.rs", &d_auto, 4, 11, "old_arg", "new_arg)");
    cache.install_or_replace(s_auto, &d_auto);
    let auto_end = d_auto
        .apply_change(
            Some((LineCol::new(0, 11), LineCol::new(0, 11))),
            ")",
            2,
            PositionEncoding::Utf8,
        )
        .unwrap();
    match cache.on_user_delta(&d_auto.uri, &d_auto, &auto_end, EditSource::EditorAutoInsert, 200) {
        CacheDeltaOutcome::Advance(adv) => {
            assert_eq!(adv.patches[0].old_text, "old_arg");
            assert_eq!(adv.patches[0].new_text, "new_arg");
            assert_eq!(adv.patches[0].byte_range, ByteRange::new(ByteOffset(4), ByteOffset(11)));
        }
        other => panic!("expected Advance, got {other:?}"),
    }

    // 3. Rebase at exact insertion point advances matching prefix and fails closed on divergence.
    let mut d_reb = doc("file:///reb.rs", "let x = ");
    let s_ins = make_suggestion(20, "file:///reb.rs", &d_reb, 8, 8, "", "123;");
    let mut d_match = d_reb.clone();
    let delta_match = d_match
        .apply_change(
            Some((LineCol::new(0, 8), LineCol::new(0, 8))),
            "1",
            2,
            PositionEncoding::Utf8,
        )
        .unwrap();
    let rebased_match = rebase_suggestion(s_ins.clone(), &[delta_match], &d_match).unwrap();
    assert_eq!(rebased_match.patches[0].new_text, "23;");
    assert_eq!(
        rebased_match.patches[0].byte_range,
        ByteRange::new(ByteOffset(9), ByteOffset(9))
    );

    let delta_div = d_reb
        .apply_change(
            Some((LineCol::new(0, 8), LineCol::new(0, 8))),
            "9",
            2,
            PositionEncoding::Utf8,
        )
        .unwrap();
    assert!(rebase_suggestion(s_ins, &[delta_div], &d_reb).is_none());

    // 4. PlanQueue::on_document_delta shifts column offsets cleanly on same-line-count edits above
    //    and multi-line shifts above, even for pure insertions (`old_text == ""`).
    let mut d_plan = doc("file:///p.rs", "fn orig() {}\nfn mid() {}\nfn target() { call(a); }\n");
    let mut pq = PlanQueue::new();
    let mut session = SessionState::new(PositionEncoding::Utf8, 8);
    session.open_document(d_plan.uri.clone(), None, "rust", 1, &d_plan.text());
    let ins_offset = d_plan.text().find("a);").unwrap() + 1;
    let s_step = make_suggestion(
        30,
        "file:///p.rs",
        &d_plan,
        ins_offset,
        ins_offset,
        "",
        ", b",
    );
    let origin_ev = EditEvent {
        id: 1,
        uri: d_plan.uri.clone(),
        start_ts_ms: 1,
        end_ts_ms: 2,
        line_span: LineRange::new(0, 1),
        before_text: "fn orig_old() {}\n".into(),
        after_text: "fn orig() {}\n".into(),
        context_before: String::new(),
        context_after: String::new(),
        source: EditSource::User,
        token_estimate: 5,
    };
    let site = tabd_engine::CandidateSite {
        uri: d_plan.uri.clone(),
        line_range: LineRange::new(2, 3),
        byte_range: tabd_engine::build_content_anchor(&d_plan, LineRange::new(2, 3))
            .target_lines
            .first()
            .map(|_| {
                let s = d_plan.rope.line_to_byte(2);
                ByteRange::new(ByteOffset(s), ByteOffset(d_plan.len_bytes()))
            })
            .unwrap(),
        rule: SiteRule::ChangedSignature {
            symbol: "call".into(),
        },
        score: 90.0,
        anchor: tabd_engine::build_content_anchor(&d_plan, LineRange::new(2, 3)),
        unopened_file_hash: None,
    };
    pq.build_from_suggestions(&origin_ev, &[site], vec![s_step], &session, &d_plan.uri, 0, 100)
        .unwrap();

    // Edit line 1 without changing line count (+4 bytes)
    let delta_same_line = d_plan
        .apply_change(
            Some((LineCol::new(1, 3), LineCol::new(1, 6))),
            "middle",
            2,
            PositionEncoding::Utf8,
        )
        .unwrap();
    assert_eq!(
        pq.on_document_delta(&d_plan.uri, &d_plan, &delta_same_line, 64),
        PlanDeltaEffect::Unchanged
    );
    let shifted_range = pq.active_plan().unwrap().steps[0].suggestion.patches[0].byte_range;
    assert_eq!(shifted_range, ByteRange::new(ByteOffset(ins_offset + 3), ByteOffset(ins_offset + 3)));

    // 5. PropagationPlanner excludes open ignored documents (`.env`) from searchable_docs!
    let ignore = IgnorePolicy::new(None, &[], DEFAULT_MAX_FILE_BYTES).unwrap();
    let env_uri = DocumentUri::from("file:///repo/.env");
    session.open_document(env_uri, None, "dotenv", 1, "SECRET_CALL=call(1)\n");
    let planner_sites = PropagationPlanner::new().generate_sites(
        &origin_ev,
        &session,
        &IndentBraceScopeResolver::new(),
        None,
        &ignore,
        8,
    );
    assert!(!planner_sites.iter().any(|s| s.uri.as_str().contains(".env")));
}

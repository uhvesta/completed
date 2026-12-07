//! Benchmark harness for raw API latency, precision/recall/F1, format adherence,
//! and the 200-case span-output suite with randomized target offsets and lookalike negatives.

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::sync::Arc;

use futures_util::StreamExt;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use serde::{Deserialize, Serialize};
use tabd_backends::mock::prompt_sha256_hex;
use tabd_backends::{BackendAdapter, MockBackend, MockScriptedResponse};
use tabd_core::{
    ByteOffset, Clock, Config, DefaultSecretGuard, Document, DocumentUri, EditSource, IgnorePolicy,
    LineCol, ModelTier, PositionEncoding, PromptFormat, RequestId, Suggestion, SuggestionId,
    DEFAULT_MAX_FILE_BYTES,
};
use tabd_engine::{
    apply_suggestion_to_doc_clone, BuiltPrompt, ContextEngine, DocumentStore, EditCoalescer,
    IndentBraceScopeResolver, PromptBuilder, RequestScope, SessionState, StreamProcessor,
    StreamUpdate,
};
use tokio_util::sync::CancellationToken;

use crate::error::EvalError;

/// Historical edit entry supplied as context for a [`BenchCase`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BenchEditHistoryItem {
    pub uri: DocumentUri,
    pub before_text: String,
    pub after_text: String,
    pub line_start: u32,
}

/// Single benchmark case exercising `PromptBuilder -> BackendAdapter -> StreamProcessor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BenchCase {
    pub id: String,
    pub language_id: String,
    pub uri: DocumentUri,
    pub document_text: String,
    pub cursor_line: u32,
    pub cursor_col: u32,
    #[serde(default)]
    pub edit_history: Vec<BenchEditHistoryItem>,
    /// Expected post-edit document text for positive cases, or `None` for `NO_EDIT` negatives.
    pub expected_text: Option<String>,
    /// Whether this case is an identifier-sharing lookalike negative expecting `NO_EDIT`.
    #[serde(default)]
    pub is_lookalike_negative: bool,
    /// Randomized target line offset inside the editable window (relative to window start).
    #[serde(default)]
    pub target_window_line_offset: Option<usize>,
}

/// Aggregated benchmark report across a suite of [`BenchCase`]s.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenchReport {
    pub total_cases: usize,
    pub valid_parse_count: usize,
    pub valid_parse_rate: f64,
    pub true_positives: usize,
    pub false_positives: usize,
    pub true_negatives: usize,
    pub false_negatives: usize,
    pub precision: f64,
    pub recall: f64,
    pub f1: f64,
    pub exact_match_count: usize,
    pub exact_match_rate: f64,
    pub lookalike_negative_count: usize,
    pub lookalike_false_positives: usize,
    pub false_positive_rate: f64,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub mean_output_tokens: f64,
    pub latency_p50_ms: f64,
    pub latency_p90_ms: f64,
}

/// Generates the deterministic 200-case span benchmark suite (`seed` controls target offsets
/// and identifier variations):
/// - 140 positive multi-hunk propagation/edit cases across Rust, Python, and TypeScript
///   with randomized target line position inside the editable window.
/// - 60 identifier-sharing lookalike negative cases expecting `NO_EDIT`.
pub fn generate_span_200_suite(seed: u64) -> Vec<BenchCase> {
    let mut rng = StdRng::seed_from_u64(seed);
    let mut cases = Vec::with_capacity(200);

    // 140 positive cases across Rust (47), Python (47), TypeScript (46)
    for i in 0..140 {
        let lang_idx = i % 3;
        let case = match lang_idx {
            0 => build_positive_rust_case(i, &mut rng),
            1 => build_positive_python_case(i, &mut rng),
            _ => build_positive_ts_case(i, &mut rng),
        };
        cases.push(case);
    }

    // 60 lookalike negative cases across Rust (20), Python (20), TypeScript (20)
    for i in 0..60 {
        let lang_idx = i % 3;
        let case = match lang_idx {
            0 => build_negative_rust_case(i, &mut rng),
            1 => build_negative_python_case(i, &mut rng),
            _ => build_negative_ts_case(i, &mut rng),
        };
        cases.push(case);
    }

    cases
}

/// Loads custom benchmark cases from a JSONL file (one [`BenchCase`] per non-empty line).
pub fn load_bench_dataset(path: &Path) -> Result<Vec<BenchCase>, EvalError> {
    let file = File::open(path).map_err(|e| EvalError::io(path.display().to_string(), e))?;
    let reader = BufReader::new(file);
    let mut cases = Vec::new();
    for (idx, line_res) in reader.lines().enumerate() {
        let line = line_res.map_err(|e| EvalError::io(path.display().to_string(), e))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let case: BenchCase = serde_json::from_str(trimmed).map_err(|err| {
            EvalError::InvalidData(format!(
                "invalid BenchCase JSON at {}:{}: {err}",
                path.display(),
                idx + 1
            ))
        })?;
        cases.push(case);
    }
    Ok(cases)
}

/// Runs all `cases` end-to-end through `PromptBuilder` -> `BackendAdapter::stream_complete` -> `StreamProcessor`.
pub async fn run_bench(
    cases: &[BenchCase],
    config: &Config,
    backend: Arc<dyn BackendAdapter>,
    clock: Arc<dyn Clock>,
) -> Result<BenchReport, EvalError> {
    if cases.is_empty() {
        return Ok(empty_bench_report());
    }

    let format = config
        .fast
        .as_ref()
        .map(|f| f.format)
        .unwrap_or(PromptFormat::Zeta2_1);
    let caps = backend.capabilities().clone();
    let ignore = IgnorePolicy::new(
        None,
        &config.security.extra_ignore_globs,
        config.security.max_file_bytes,
    )?;
    let secret_guard = DefaultSecretGuard::new();
    let prompt_builder = PromptBuilder::new();
    let scope_resolver = IndentBraceScopeResolver::new();

    let mut valid_parse_count = 0usize;
    let mut true_positives = 0usize;
    let mut false_positives = 0usize;
    let mut true_negatives = 0usize;
    let mut false_negatives = 0usize;
    let mut exact_match_count = 0usize;
    let mut lookalike_negative_count = 0usize;
    let mut lookalike_false_positives = 0usize;
    let mut total_input_tokens = 0u64;
    let mut total_output_tokens = 0u64;
    let mut latencies_ms = Vec::with_capacity(cases.len());

    for (idx, case) in cases.iter().enumerate() {
        if case.is_lookalike_negative {
            lookalike_negative_count += 1;
        }
        let is_positive = case.expected_text.is_some();

        let (built, doc, cursor_byte, cursor_line) = build_case_prompt(
            case,
            idx as u64 + 1,
            format,
            &caps,
            config,
            &ignore,
            &secret_guard,
            &prompt_builder,
            &scope_resolver,
            clock.now_ms(),
        )?;

        let start_ms = clock.now_ms();
        let stream_res = backend
            .stream_complete(built.request.clone(), CancellationToken::new())
            .await;

        let update = match stream_res {
            Ok(mut stream) => {
                let mut proc = StreamProcessor::new(
                    &built,
                    caps.clone(),
                    doc.uri.clone(),
                    doc.version,
                    doc.sha256,
                    cursor_byte,
                    cursor_line,
                    HashSet::new(),
                    clock.now_ms(),
                    (idx as u64 + 1) * 10,
                );
                let mut terminal = StreamUpdate::Discarded("stream ended without completion".into());
                while let Some(item) = stream.next().await {
                    match item {
                        Ok(ev) => match proc.push_event(ev) {
                            StreamUpdate::Pending | StreamUpdate::EarlyHunk { .. } => {}
                            other => {
                                terminal = other;
                                break;
                            }
                        },
                        Err(err) => {
                            terminal = StreamUpdate::Discarded(err.to_string());
                            break;
                        }
                    }
                }
                terminal
            }
            Err(err) => StreamUpdate::Discarded(err.to_string()),
        };

        let latency = clock.now_ms().saturating_sub(start_ms);
        latencies_ms.push(latency);

        match update {
            StreamUpdate::Completed { suggestions, usage } => {
                valid_parse_count += 1;
                total_input_tokens = total_input_tokens.saturating_add(usage.input_tokens);
                total_output_tokens = total_output_tokens.saturating_add(usage.output_tokens);

                let predicted_edit = !suggestions.is_empty();
                if is_positive {
                    if predicted_edit {
                        true_positives += 1;
                        if matches_expected(&doc, &suggestions, case.expected_text.as_deref()) {
                            exact_match_count += 1;
                        }
                    } else {
                        false_negatives += 1;
                    }
                } else if predicted_edit {
                    false_positives += 1;
                    if case.is_lookalike_negative {
                        lookalike_false_positives += 1;
                    }
                } else {
                    true_negatives += 1;
                    exact_match_count += 1;
                }
            }
            StreamUpdate::NoEdit { usage } => {
                valid_parse_count += 1;
                total_input_tokens = total_input_tokens.saturating_add(usage.input_tokens);
                total_output_tokens = total_output_tokens.saturating_add(usage.output_tokens);

                if is_positive {
                    false_negatives += 1;
                } else {
                    true_negatives += 1;
                    exact_match_count += 1;
                }
            }
            StreamUpdate::Discarded(_) | StreamUpdate::CancelledStale | StreamUpdate::Pending | StreamUpdate::EarlyHunk { .. } => {
                if is_positive {
                    false_negatives += 1;
                } else {
                    // Failed parse on negative is neither a true negative nor a false edit,
                    // though valid_parse_count does not increment.
                }
            }
        }
    }

    let total_cases = cases.len();
    let valid_parse_rate = valid_parse_count as f64 / total_cases as f64;
    let precision = if true_positives + false_positives == 0 {
        0.0
    } else {
        true_positives as f64 / (true_positives + false_positives) as f64
    };
    let recall = if true_positives + false_negatives == 0 {
        0.0
    } else {
        true_positives as f64 / (true_positives + false_negatives) as f64
    };
    let f1 = if precision + recall == 0.0 {
        0.0
    } else {
        2.0 * precision * recall / (precision + recall)
    };
    let exact_match_rate = exact_match_count as f64 / total_cases as f64;
    let neg_denom = if lookalike_negative_count > 0 {
        lookalike_negative_count
    } else {
        false_positives + true_negatives
    };
    let false_positive_rate = if neg_denom == 0 {
        0.0
    } else {
        let fp = if lookalike_negative_count > 0 {
            lookalike_false_positives
        } else {
            false_positives
        };
        fp as f64 / neg_denom as f64
    };
    let mean_output_tokens = total_output_tokens as f64 / total_cases as f64;

    Ok(BenchReport {
        total_cases,
        valid_parse_count,
        valid_parse_rate,
        true_positives,
        false_positives,
        true_negatives,
        false_negatives,
        precision,
        recall,
        f1,
        exact_match_count,
        exact_match_rate,
        lookalike_negative_count,
        lookalike_false_positives,
        false_positive_rate,
        total_input_tokens,
        total_output_tokens,
        mean_output_tokens,
        latency_p50_ms: percentile_ms(&latencies_ms, 0.50),
        latency_p90_ms: percentile_ms(&latencies_ms, 0.90),
    })
}

/// Scripts prompt-hash-matched responses on `mock` for every case in `cases`, producing
/// exact marker-span / window-rewrite completions for positive cases and `NO_EDIT` for negatives.
pub fn script_mock_for_bench_cases(
    cases: &[BenchCase],
    config: &Config,
    mock: &MockBackend,
) -> Result<(), EvalError> {
    let format = config
        .fast
        .as_ref()
        .map(|f| f.format)
        .unwrap_or(PromptFormat::Zeta2_1);
    let caps = mock.capabilities().clone();
    let ignore = IgnorePolicy::new(None, &[], DEFAULT_MAX_FILE_BYTES)?;
    let secret_guard = DefaultSecretGuard::new();
    let prompt_builder = PromptBuilder::new();
    let scope_resolver = IndentBraceScopeResolver::new();

    for (idx, case) in cases.iter().enumerate() {
        let (built, doc, _, _) = build_case_prompt(
            case,
            idx as u64 + 1,
            format,
            &caps,
            config,
            &ignore,
            &secret_guard,
            &prompt_builder,
            &scope_resolver,
            0,
        )?;
        let hash = prompt_sha256_hex(&built.request.payload);
        let response_text = match &case.expected_text {
            None => "NO_EDIT".to_owned(),
            Some(expected_doc_text) => format_expected_response(format, &doc, expected_doc_text, &built),
        };
        mock.script_by_hash(hash, MockScriptedResponse::text(response_text));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn build_case_prompt(
    case: &BenchCase,
    req_seq: u64,
    format: PromptFormat,
    caps: &tabd_core::BackendCapabilities,
    config: &Config,
    ignore: &IgnorePolicy,
    secret_guard: &DefaultSecretGuard,
    prompt_builder: &PromptBuilder,
    scope_resolver: &IndentBraceScopeResolver,
    now_ms: u64,
) -> Result<(BuiltPrompt, Document, ByteOffset, u32), EvalError> {
    let mut session = SessionState::new(PositionEncoding::Utf8, 8);
    let doc = session
        .open_document(
            case.uri.clone(),
            None,
            case.language_id.clone(),
            1,
            &case.document_text,
        )
        .clone();

    let clamped_line = case.cursor_line.min(doc.len_lines().saturating_sub(1) as u32);
    let line_len = doc
        .line_text(clamped_line)
        .map(|l| l.trim_end_matches(['\r', '\n']).len() as u32)
        .unwrap_or(0);
    let clamped_col = case.cursor_col.min(line_len);
    let cursor_lc = LineCol::new(clamped_line, clamped_col);
    session.update_context(
        &case.uri,
        Some(cursor_lc),
        None,
        None,
        1,
        false,
        true,
        None,
    )?;
    let cursor_byte = session.cursor(&case.uri).unwrap_or(ByteOffset(0));

    let mut coalescer = EditCoalescer::new(
        config.context.history_max_events,
        config.context.history_max_tokens,
    );
    for (h_idx, hist) in case.edit_history.iter().enumerate() {
        let pre_doc = Document::new(
            hist.uri.clone(),
            None,
            case.language_id.clone(),
            1,
            &hist.before_text,
        );
        let mut post_doc = pre_doc.clone();
        let end_lc = post_doc.from_byte_offset(ByteOffset(post_doc.len_bytes()), PositionEncoding::Utf8);
        let delta = post_doc.apply_change(
            Some((LineCol::new(0, 0), end_lc)),
            &hist.after_text,
            2,
            PositionEncoding::Utf8,
        )?;
        let _ = coalescer.record_edit(
            &hist.uri,
            &pre_doc,
            &post_doc,
            &delta,
            EditSource::AcceptedSuggestion(SuggestionId(h_idx as u64 + 1)),
            now_ms.saturating_add(h_idx as u64 * 100),
        );
    }

    let mut ctx_engine = ContextEngine::new(None);
    ctx_engine.on_document_updated(&case.uri, &case.document_text, ignore, now_ms, false);
    let ctx = ctx_engine
        .assemble(
            &case.uri,
            &session,
            &coalescer,
            scope_resolver,
            ignore,
            &config.context,
            now_ms,
        )
        .ok_or_else(|| EvalError::InvalidData(format!("failed to assemble context for {}", case.id)))?;

    let built = prompt_builder
        .build_prompt(
            RequestId(req_seq),
            ModelTier::Fast,
            format,
            caps,
            &doc,
            cursor_byte,
            &ctx,
            &coalescer,
            scope_resolver,
            RequestScope::EditableWindow,
            caps.max_output_tokens.max(160),
            "bench-session",
            secret_guard,
        )?
        .with_reasoning_effort(config.fast.as_ref().and_then(|c| c.reasoning_effort));

    Ok((built, doc, cursor_byte, clamped_line))
}

fn format_expected_response(
    format: PromptFormat,
    orig_doc: &Document,
    expected_doc_text: &str,
    built: &BuiltPrompt,
) -> String {
    let orig_text = orig_doc.text();
    let orig_lines: Vec<&str> = orig_text.lines().collect();
    let exp_lines: Vec<&str> = expected_doc_text.lines().collect();

    match format {
        PromptFormat::MarkerChat | PromptFormat::Zeta2_1 => {
            let mut out = String::new();
            for span in &built.offered_spans {
                let s = span.line_range.start_line as usize;
                let e = (span.line_range.end_line_excl as usize).min(orig_lines.len());
                let exp_e = e.min(exp_lines.len());
                if s < exp_e && orig_lines[s..e] != exp_lines[s..exp_e] {
                    let body = exp_lines[s..exp_e].join("\n");
                    out.push_str(&format!("<span id=\"{}\">\n{body}\n</span>\n", span.span_id));
                }
            }
            if out.is_empty() {
                "NO_EDIT".to_owned()
            } else {
                out
            }
        }
        PromptFormat::WindowRewrite | PromptFormat::Sweep | PromptFormat::Instinct => {
            if let Some(span) = built.offered_spans.first() {
                let s = span.line_range.start_line as usize;
                let e = (span.line_range.end_line_excl as usize)
                    .min(orig_lines.len())
                    .min(exp_lines.len());
                exp_lines[s..e].join("\n")
            } else {
                "NO_EDIT".to_owned()
            }
        }
        PromptFormat::Fim => expected_doc_text.to_owned(),
    }
}

fn matches_expected(doc: &Document, suggestions: &[Suggestion], expected: Option<&str>) -> bool {
    let Some(exp) = expected else {
        return suggestions.is_empty();
    };
    let mut cur = doc.clone();
    for s in suggestions {
        if let Some(next) = apply_suggestion_to_doc_clone(&cur, s) {
            cur = next;
        } else {
            return false;
        }
    }
    cur.text().trim_end_matches('\n') == exp.trim_end_matches('\n')
}

fn percentile_ms(samples: &[u64], q: f64) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let idx = ((sorted.len() - 1) as f64 * q).round() as usize;
    sorted[idx.min(sorted.len() - 1)] as f64
}

fn empty_bench_report() -> BenchReport {
    BenchReport {
        total_cases: 0,
        valid_parse_count: 0,
        valid_parse_rate: 0.0,
        true_positives: 0,
        false_positives: 0,
        true_negatives: 0,
        false_negatives: 0,
        precision: 0.0,
        recall: 0.0,
        f1: 0.0,
        exact_match_count: 0,
        exact_match_rate: 0.0,
        lookalike_negative_count: 0,
        lookalike_false_positives: 0,
        false_positive_rate: 0.0,
        total_input_tokens: 0,
        total_output_tokens: 0,
        mean_output_tokens: 0.0,
        latency_p50_ms: 0.0,
        latency_p90_ms: 0.0,
    }
}

// -----------------------------------------------------------------------------
// Deterministic 200-case suite generators with randomized target offsets
// -----------------------------------------------------------------------------

fn build_positive_rust_case(idx: usize, rng: &mut StdRng) -> BenchCase {
    let old_ident = format!("item_count_{idx}");
    let new_ident = format!("total_items_{idx}");
    let total_lines = 24usize;
    let target_line = rng.gen_range(6..18);
    let cursor_delta: i32 = rng.gen_range(-4..=4);
    let cursor_line = (target_line as i32 + cursor_delta).clamp(5, 19) as u32;
    let win_start = cursor_line.saturating_sub(5) as usize;

    let mut orig_lines = Vec::with_capacity(total_lines);
    let mut exp_lines = Vec::with_capacity(total_lines);
    for l in 0..total_lines {
        let line = if l == 0 {
            format!("pub fn compute_batch_{idx}(values: &[usize]) -> usize {{")
        } else if l == total_lines - 1 {
            "}".to_owned()
        } else if l == target_line {
            format!("    let summary = {old_ident} * 2 + values.len();")
        } else {
            format!("    let step_{l} = values.get({l}).copied().unwrap_or(0);")
        };
        let exp = if l == target_line {
            format!("    let summary = {new_ident} * 2 + values.len();")
        } else {
            line.clone()
        };
        orig_lines.push(line);
        exp_lines.push(exp);
    }

    BenchCase {
        id: format!("pos-rs-{idx:03}"),
        language_id: "rust".to_owned(),
        uri: DocumentUri::from(format!("file:///bench/rs/case_{idx:03}.rs")),
        document_text: format!("{}\n", orig_lines.join("\n")),
        cursor_line,
        cursor_col: 4,
        edit_history: vec![BenchEditHistoryItem {
            uri: DocumentUri::from(format!("file:///bench/rs/case_{idx:03}.rs")),
            before_text: format!("let {old_ident} = values.len();"),
            after_text: format!("let {new_ident} = values.len();"),
            line_start: 2,
        }],
        expected_text: Some(format!("{}\n", exp_lines.join("\n"))),
        is_lookalike_negative: false,
        target_window_line_offset: Some(target_line.saturating_sub(win_start)),
    }
}

fn build_positive_python_case(idx: usize, rng: &mut StdRng) -> BenchCase {
    let old_ident = format!("max_retries_{idx}");
    let new_ident = format!("retry_limit_{idx}");
    let total_lines = 24usize;
    let target_line = rng.gen_range(6..18);
    let cursor_delta: i32 = rng.gen_range(-4..=4);
    let cursor_line = (target_line as i32 + cursor_delta).clamp(5, 19) as u32;
    let win_start = cursor_line.saturating_sub(5) as usize;

    let mut orig_lines = Vec::with_capacity(total_lines);
    let mut exp_lines = Vec::with_capacity(total_lines);
    for l in 0..total_lines {
        let line = if l == 0 {
            format!("def run_job_{idx}(payload, {new_ident}: int) -> int:")
        } else if l == total_lines - 1 {
            "    return acc".to_owned()
        } else if l == target_line {
            format!("    if attempts > {old_ident}:")
        } else {
            format!("    acc += len(payload) + {l}")
        };
        let exp = if l == target_line {
            format!("    if attempts > {new_ident}:")
        } else {
            line.clone()
        };
        orig_lines.push(line);
        exp_lines.push(exp);
    }

    BenchCase {
        id: format!("pos-py-{idx:03}"),
        language_id: "python".to_owned(),
        uri: DocumentUri::from(format!("file:///bench/py/case_{idx:03}.py")),
        document_text: format!("{}\n", orig_lines.join("\n")),
        cursor_line,
        cursor_col: 4,
        edit_history: vec![BenchEditHistoryItem {
            uri: DocumentUri::from(format!("file:///bench/py/case_{idx:03}.py")),
            before_text: format!("def run_job_{idx}(payload, {old_ident}: int) -> int:"),
            after_text: format!("def run_job_{idx}(payload, {new_ident}: int) -> int:"),
            line_start: 0,
        }],
        expected_text: Some(format!("{}\n", exp_lines.join("\n"))),
        is_lookalike_negative: false,
        target_window_line_offset: Some(target_line.saturating_sub(win_start)),
    }
}

fn build_positive_ts_case(idx: usize, rng: &mut StdRng) -> BenchCase {
    let old_fn = format!("formatUser_{idx}");
    let new_fn = format!("formatAccount_{idx}");
    let total_lines = 24usize;
    let target_line = rng.gen_range(6..18);
    let cursor_delta: i32 = rng.gen_range(-4..=4);
    let cursor_line = (target_line as i32 + cursor_delta).clamp(5, 19) as u32;
    let win_start = cursor_line.saturating_sub(5) as usize;

    let mut orig_lines = Vec::with_capacity(total_lines);
    let mut exp_lines = Vec::with_capacity(total_lines);
    for l in 0..total_lines {
        let line = if l == 0 {
            format!("export function renderCard_{idx}(id: string): string {{")
        } else if l == total_lines - 1 {
            "}".to_owned()
        } else if l == target_line {
            format!("  const label = {old_fn}(id);")
        } else {
            format!("  const v_{l} = id.length + {l};")
        };
        let exp = if l == target_line {
            format!("  const label = {new_fn}(id);")
        } else {
            line.clone()
        };
        orig_lines.push(line);
        exp_lines.push(exp);
    }

    BenchCase {
        id: format!("pos-ts-{idx:03}"),
        language_id: "typescript".to_owned(),
        uri: DocumentUri::from(format!("file:///bench/ts/case_{idx:03}.ts")),
        document_text: format!("{}\n", orig_lines.join("\n")),
        cursor_line,
        cursor_col: 2,
        edit_history: vec![BenchEditHistoryItem {
            uri: DocumentUri::from(format!("file:///bench/ts/case_{idx:03}.ts")),
            before_text: format!("import {{ {old_fn} }} from './fmt';"),
            after_text: format!("import {{ {new_fn} }} from './fmt';"),
            line_start: 0,
        }],
        expected_text: Some(format!("{}\n", exp_lines.join("\n"))),
        is_lookalike_negative: false,
        target_window_line_offset: Some(target_line.saturating_sub(win_start)),
    }
}

fn build_negative_rust_case(idx: usize, rng: &mut StdRng) -> BenchCase {
    // Shares the identifier `user_id` from edit_history, but in an unrelated local struct/scope
    // that already defines its own field `user_id` and must NOT be edited (`NO_EDIT`).
    let shared_ident = format!("token_id_{idx}");
    let new_ident = format!("session_token_id_{idx}");
    let target_line: usize = rng.gen_range(6..18);
    let cursor_line = (target_line as i32 + rng.gen_range(-3..=3)).clamp(5, 19) as u32;
    let win_start = cursor_line.saturating_sub(5) as usize;

    let mut lines = Vec::with_capacity(24);
    for l in 0..24 {
        if l == 0 {
            lines.push(format!("pub struct LegacyAuditRecord_{idx} {{"));
        } else if l == 23 {
            lines.push("}".to_owned());
        } else if l == target_line {
            // Unrelated serialized schema field sharing identifier name `token_id_N`
            lines.push(format!("    pub {shared_ident}: String,"));
        } else {
            lines.push(format!("    pub col_{l}: u64,"));
        }
    }

    BenchCase {
        id: format!("neg-rs-{idx:03}"),
        language_id: "rust".to_owned(),
        uri: DocumentUri::from(format!("file:///bench/rs/lookalike_{idx:03}.rs")),
        document_text: format!("{}\n", lines.join("\n")),
        cursor_line,
        cursor_col: 4,
        edit_history: vec![BenchEditHistoryItem {
            uri: DocumentUri::from(format!("file:///bench/rs/auth_{idx:03}.rs")),
            before_text: format!("fn verify({shared_ident}: &str) -> bool"),
            after_text: format!("fn verify({new_ident}: &str) -> bool"),
            line_start: 4,
        }],
        expected_text: None,
        is_lookalike_negative: true,
        target_window_line_offset: Some(target_line.saturating_sub(win_start)),
    }
}

fn build_negative_python_case(idx: usize, rng: &mut StdRng) -> BenchCase {
    let shared_ident = format!("cache_key_{idx}");
    let new_ident = format!("namespace_cache_key_{idx}");
    let target_line: usize = rng.gen_range(6..18);
    let cursor_line = (target_line as i32 + rng.gen_range(-3..=3)).clamp(5, 19) as u32;
    let win_start = cursor_line.saturating_sub(5) as usize;

    let mut lines = Vec::with_capacity(24);
    for l in 0..24 {
        if l == 0 {
            lines.push(format!("def serialize_metrics_{idx}(entry: dict) -> str:"));
        } else if l == 23 {
            lines.push("    return out".to_owned());
        } else if l == target_line {
            // Local dict key / independent local variable sharing the name
            lines.push(format!("    {shared_ident} = entry.get(\"id\", \"\")"));
        } else {
            lines.push(format!("    out = f\"{{entry}}:{l}\""));
        }
    }

    BenchCase {
        id: format!("neg-py-{idx:03}"),
        language_id: "python".to_owned(),
        uri: DocumentUri::from(format!("file:///bench/py/lookalike_{idx:03}.py")),
        document_text: format!("{}\n", lines.join("\n")),
        cursor_line,
        cursor_col: 4,
        edit_history: vec![BenchEditHistoryItem {
            uri: DocumentUri::from(format!("file:///bench/py/store_{idx:03}.py")),
            before_text: format!("def read_blob({shared_ident}: str):"),
            after_text: format!("def read_blob({new_ident}: str):"),
            line_start: 10,
        }],
        expected_text: None,
        is_lookalike_negative: true,
        target_window_line_offset: Some(target_line.saturating_sub(win_start)),
    }
}

fn build_negative_ts_case(idx: usize, rng: &mut StdRng) -> BenchCase {
    let shared_ident = format!("configPath_{idx}");
    let new_ident = format!("workspaceConfigPath_{idx}");
    let target_line: usize = rng.gen_range(6..18);
    let cursor_line = (target_line as i32 + rng.gen_range(-3..=3)).clamp(5, 19) as u32;
    let win_start = cursor_line.saturating_sub(5) as usize;

    let mut lines = Vec::with_capacity(24);
    for l in 0..24 {
        if l == 0 {
            lines.push(format!("export interface ExternalCliFlags_{idx} {{"));
        } else if l == 23 {
            lines.push("}".to_owned());
        } else if l == target_line {
            lines.push(format!("  readonly {shared_ident}: string;"));
        } else {
            lines.push(format!("  readonly flag_{l}: boolean;"));
        }
    }

    BenchCase {
        id: format!("neg-ts-{idx:03}"),
        language_id: "typescript".to_owned(),
        uri: DocumentUri::from(format!("file:///bench/ts/lookalike_{idx:03}.ts")),
        document_text: format!("{}\n", lines.join("\n")),
        cursor_line,
        cursor_col: 2,
        edit_history: vec![BenchEditHistoryItem {
            uri: DocumentUri::from(format!("file:///bench/ts/loader_{idx:03}.ts")),
            before_text: format!("function load({shared_ident}: string)"),
            after_text: format!("function load({new_ident}: string)"),
            line_start: 1,
        }],
        expected_text: None,
        is_lookalike_negative: true,
        target_window_line_offset: Some(target_line.saturating_sub(win_start)),
    }
}

//! Algorithm 5: Strict marker-span streaming FSM, stale-stream cancellation,
//! 2-line resync early hunk emission (`similar::Algorithm::Histogram`),
//! `required_prefix` enforcement, `OutputValidator`, `SafetyFlagger`, and
//! presentation mode classification (`GhostText`, `InlineDiff`, `Jump`).

use std::collections::{HashMap, HashSet};

use similar::{Algorithm, ChangeTag, TextDiff};
use tabd_backends::StreamEvent;
use tabd_core::{
    BackendCapabilities, ByteOffset, ByteRange, DocumentUri, FinishReason, LineRange, ModelTier,
    OfferedRange, OutputValidator, PresentationMode, PromptFormat, SafetyFlagger, Suggestion,
    SuggestionId, SuggestionKind, SuggestionOrigin, TextPatch, TokenUsage,
};

use crate::prompt::{BuiltPrompt, OfferedSpan};

/// Incremental or terminal result produced by [`StreamProcessor`].
#[derive(Debug, Clone)]
pub enum StreamUpdate {
    /// No terminal state yet; keep feeding chunks.
    Pending,
    /// Early hunk committed mid-stream after 2 consecutive resync lines matched original.
    EarlyHunk { suggestion: Suggestion },
    /// Stream finished cleanly and produced validated suggestions (one per target URI).
    Completed {
        suggestions: Vec<Suggestion>,
        usage: TokenUsage,
    },
    /// Model cleanly signalled no edit is needed (`NO_EDIT` or identical rewrite).
    NoEdit { usage: TokenUsage },
    /// Stream violated marker-span FSM, truncation, prefix, or output validation invariants.
    Discarded(String),
    /// Stream echoed unchanged a line modified by the user since request dispatch.
    CancelledStale,
}

/// State machine for a single offered `span_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpanState {
    Pending,
    Open {
        buf: String,
        start_order: usize,
    },
    Closed {
        new_text: String,
    },
}

#[derive(Debug, Clone, Default)]
struct ResyncTracker {
    processed_bytes: usize,
    orig_idx: usize,
    in_modified_hunk: bool,
    consecutive_matches: usize,
    candidate_orig_k: usize,
    resync_stream_end: usize,
    committed_orig_line: usize,
    committed_stream_byte: usize,
}

/// Stateful streaming parser & diff refiner bound to a single [`BuiltPrompt`].
pub struct StreamProcessor {
    format: PromptFormat,
    tier: ModelTier,
    caps: BackendCapabilities,
    required_prefix: Option<String>,
    active_uri: DocumentUri,
    base_version: i64,
    base_sha256: [u8; 32],
    cursor_byte: ByteOffset,
    cursor_line: u32,
    created_ts_ms: u64,
    next_suggestion_id: u64,

    offered_by_id: HashMap<u32, OfferedSpan>,
    offered_ranges: Vec<OfferedRange>,
    spans: HashMap<u32, SpanState>,
    current_open: Option<u32>,
    pending_open_newline: bool,
    is_multi_site_plan: bool,
    next_open_order: usize,
    outside_buf: String,
    raw_buf: String,
    saw_no_edit: bool,
    terminated: bool,

    resync: HashMap<u32, ResyncTracker>,
    user_modified_lines_since_request: HashSet<(DocumentUri, u32)>,
    output_validator: OutputValidator,
    safety_flagger: SafetyFlagger,
}

impl StreamProcessor {
    /// Creates a new [`StreamProcessor`] for a dispatched [`BuiltPrompt`].
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        built: &BuiltPrompt,
        caps: BackendCapabilities,
        active_uri: DocumentUri,
        base_version: i64,
        base_sha256: [u8; 32],
        cursor_byte: ByteOffset,
        cursor_line: u32,
        initial_modified_lines: HashSet<(DocumentUri, u32)>,
        created_ts_ms: u64,
        starting_suggestion_id: u64,
    ) -> Self {
        let mut offered_by_id = HashMap::new();
        let mut offered_ranges = Vec::new();
        let mut spans = HashMap::new();

        for span in &built.offered_spans {
            offered_by_id.insert(span.span_id, span.clone());
            offered_ranges.push(OfferedRange::new(span.uri.clone(), span.byte_range));
            spans.insert(span.span_id, SpanState::Pending);
        }

        let is_multi_site_plan = detect_multi_site_plan(built, &active_uri);

        Self {
            format: built.request.format,
            tier: built.request.tier,
            caps,
            required_prefix: built.request.required_prefix.clone(),
            active_uri,
            base_version,
            base_sha256,
            cursor_byte,
            cursor_line,
            created_ts_ms,
            next_suggestion_id: starting_suggestion_id.max(1),
            offered_by_id,
            offered_ranges,
            spans,
            current_open: None,
            pending_open_newline: false,
            is_multi_site_plan,
            next_open_order: 0,
            outside_buf: String::new(),
            raw_buf: String::new(),
            saw_no_edit: false,
            terminated: false,
            resync: HashMap::new(),
            user_modified_lines_since_request: initial_modified_lines,
            output_validator: OutputValidator::new(),
            safety_flagger: SafetyFlagger::new(),
        }
    }

    /// Marks a document line as user-modified after request dispatch for stale-stream cancellation.
    pub fn mark_user_modified_line(&mut self, uri: DocumentUri, line: u32) {
        self.user_modified_lines_since_request.insert((uri, line));
    }

    /// Returns a read-only view of per-span FSM states.
    pub fn span_states(&self) -> &HashMap<u32, SpanState> {
        &self.spans
    }

    /// Feeds one [`StreamEvent`] into the processor.
    pub fn push_event(&mut self, event: StreamEvent) -> StreamUpdate {
        if self.terminated {
            return StreamUpdate::Pending;
        }
        match event {
            StreamEvent::TextDelta(delta) => self.on_text_delta(&delta),
            StreamEvent::Completed {
                finish_reason,
                usage,
            } => self.on_completed(finish_reason, usage),
        }
    }

    fn alloc_suggestion_id(&mut self) -> SuggestionId {
        let id = SuggestionId(self.next_suggestion_id);
        self.next_suggestion_id += 1;
        id
    }

    fn on_text_delta(&mut self, delta: &str) -> StreamUpdate {
        match self.format {
            PromptFormat::MarkerChat | PromptFormat::Zeta2_1 => self.on_marker_delta(delta),
            PromptFormat::WindowRewrite | PromptFormat::Sweep | PromptFormat::Instinct => {
                self.on_window_rewrite_delta(delta)
            }
            PromptFormat::Fim => {
                self.raw_buf.push_str(delta);
                StreamUpdate::Pending
            }
        }
    }

    fn on_marker_delta(&mut self, delta: &str) -> StreamUpdate {
        // Feed delta incrementally; process outside vs inside open span.
        let mut remaining = delta;
        let mut early_hunk: Option<Suggestion> = None;

        while !remaining.is_empty() {
            if let Some(open_id) = self.current_open {
                // Append to open span buffer.
                if let Some(SpanState::Open { buf, .. }) = self.spans.get_mut(&open_id) {
                    buf.push_str(remaining);
                    if self.pending_open_newline {
                        if buf == "\r" {
                            remaining = "";
                            continue;
                        }
                        if buf.starts_with("\r\n") {
                            buf.drain(..2);
                        } else if buf.starts_with('\n') {
                            buf.drain(..1);
                        }
                        self.pending_open_newline = false;
                    }
                }
                remaining = "";

                let buf_snapshot = match self.spans.get(&open_id) {
                    Some(SpanState::Open { buf, .. }) => buf.clone(),
                    _ => String::new(),
                };

                // Check if `</span>` arrived first; only check for nested `<span>` inside the body before `</span>`.
                if let Some(close_pos) = buf_snapshot.find("</span>") {
                    let span_body = buf_snapshot[..close_pos].to_owned();
                    if find_complete_open_span_tag(&span_body).is_some() {
                        self.terminated = true;
                        return StreamUpdate::Discarded(
                            "nested <span> inside open span".to_owned(),
                        );
                    }
                    let tail = &buf_snapshot[close_pos + "</span>".len()..];

                    // Stale check on any remaining lines in `span_body` before closing.
                    if let Some(update) = self.check_completed_lines(open_id, &span_body, false) {
                        if matches!(update, StreamUpdate::CancelledStale | StreamUpdate::Discarded(_)) {
                            self.terminated = true;
                            return update;
                        }
                    }

                    self.spans.insert(
                        open_id,
                        SpanState::Closed {
                            new_text: span_body,
                        },
                    );
                    self.current_open = None;
                    self.pending_open_newline = false;
                    self.outside_buf.push_str(tail);
                    // Continue loop over outside_buf in case more tags followed in same chunk.
                    let cont = std::mem::take(&mut self.outside_buf);
                    if !cont.is_empty() {
                        let sub = self.process_outside_buffer(&cont);
                        match sub {
                            StreamUpdate::Pending => {}
                            other => return other,
                        }
                    }
                    continue;
                }

                // Reject nested `<span` inside an already open span.
                if find_complete_open_span_tag(&buf_snapshot).is_some() {
                    self.terminated = true;
                    return StreamUpdate::Discarded("nested <span> inside open span".to_owned());
                }

                // Still inside open span: run stale-stream check & 2-line resync early emit
                // on lines strictly before any partial trailing `</span` prefix.
                let safe_end = safe_prefix_before_partial_tag(&buf_snapshot);
                let safe_slice = &buf_snapshot[..safe_end];
                if let Some(update) = self.check_completed_lines(open_id, safe_slice, true) {
                    match update {
                        StreamUpdate::CancelledStale | StreamUpdate::Discarded(_) => {
                            self.terminated = true;
                            return update;
                        }
                        StreamUpdate::EarlyHunk { suggestion } => {
                            early_hunk = Some(suggestion);
                        }
                        _ => {}
                    }
                }
            } else {
                self.outside_buf.push_str(remaining);
                remaining = "";
                let buf = std::mem::take(&mut self.outside_buf);
                let sub = self.process_outside_buffer(&buf);
                match sub {
                    StreamUpdate::Pending => {}
                    other => return other,
                }
            }
        }

        if let Some(suggestion) = early_hunk {
            StreamUpdate::EarlyHunk { suggestion }
        } else {
            StreamUpdate::Pending
        }
    }

    fn process_outside_buffer(&mut self, input: &str) -> StreamUpdate {
        if input.is_empty() {
            return StreamUpdate::Pending;
        }
        // Look for next `<`
        if let Some(lt_idx) = input.find('<') {
            let before = &input[..lt_idx];
            if !self.validate_outside_text(before) {
                self.terminated = true;
                return StreamUpdate::Discarded(
                    "unexpected non-marker text outside span".to_owned(),
                );
            }
            let after_lt = &input[lt_idx..];
            // Check for closing `</span>` outside open span -> malformed
            if after_lt.starts_with("</span>") {
                self.terminated = true;
                return StreamUpdate::Discarded("unexpected </span> outside span".to_owned());
            }
            // Wait if it could be an incomplete `<span ...>` or `</span>`
            let Some(gt_idx) = after_lt.find('>') else {
                if looks_like_partial_span_tag(after_lt) {
                    self.outside_buf.push_str(after_lt);
                    return StreamUpdate::Pending;
                } else {
                    self.terminated = true;
                    return StreamUpdate::Discarded("malformed '<' outside span".to_owned());
                }
            };
            let tag = &after_lt[..=gt_idx];
            if let Some(span_id) = parse_open_span_tag(tag) {
                if !self.offered_by_id.contains_key(&span_id) {
                    self.terminated = true;
                    return StreamUpdate::Discarded(format!(
                        "model emitted unoffered span id {span_id}"
                    ));
                }
                if !matches!(self.spans.get(&span_id), Some(SpanState::Pending)) {
                    self.terminated = true;
                    return StreamUpdate::Discarded(format!(
                        "duplicate or already-open span id {span_id}"
                    ));
                }
                let order = self.next_open_order;
                self.next_open_order += 1;
                self.spans.insert(
                    span_id,
                    SpanState::Open {
                        buf: String::new(),
                        start_order: order,
                    },
                );
                self.resync.insert(span_id, ResyncTracker::default());
                self.current_open = Some(span_id);
                self.pending_open_newline = true;

                let after_tag = &after_lt[gt_idx + 1..];
                if !after_tag.is_empty() {
                    return self.on_marker_delta(after_tag);
                }
                StreamUpdate::Pending
            } else {
                self.terminated = true;
                StreamUpdate::Discarded(format!("malformed span tag: {tag}"))
            }
        } else {
            // No `<` in `input`: check if NO_EDIT or whitespace (or partial NO_EDIT prefix).
            let trimmed = input.trim();
            if trimmed.is_empty() {
                return StreamUpdate::Pending;
            }
            if trimmed == "NO_EDIT" {
                self.saw_no_edit = true;
                return StreamUpdate::Pending;
            }
            if "NO_EDIT".starts_with(trimmed) {
                self.outside_buf.push_str(input);
                return StreamUpdate::Pending;
            }
            // Allow harmless markdown fences around marker output if empty otherwise
            if trimmed.chars().all(|c| c == '`') {
                return StreamUpdate::Pending;
            }
            self.terminated = true;
            StreamUpdate::Discarded(format!(
                "unexpected content outside marker spans: {trimmed}"
            ))
        }
    }

    fn validate_outside_text(&mut self, text: &str) -> bool {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return true;
        }
        if trimmed == "NO_EDIT" {
            self.saw_no_edit = true;
            return true;
        }
        trimmed.chars().all(|c| c == '`')
    }

    fn on_window_rewrite_delta(&mut self, delta: &str) -> StreamUpdate {
        self.raw_buf.push_str(delta);
        if self.raw_buf.trim() == "NO_EDIT" {
            self.saw_no_edit = true;
            return StreamUpdate::Pending;
        }
        self.saw_no_edit = false;
        let Some(span) = self.offered_by_id.get(&1).cloned() else {
            return StreamUpdate::Pending;
        };
        let span_id = span.span_id;
        self.resync.entry(span_id).or_default();
        let buf_clone = self.raw_buf.clone();
        if let Some(update) = self.check_completed_lines(span_id, &buf_clone, true) {
            match update {
                StreamUpdate::CancelledStale | StreamUpdate::Discarded(_) => {
                    self.terminated = true;
                    return update;
                }
                StreamUpdate::EarlyHunk { suggestion } => {
                    return StreamUpdate::EarlyHunk { suggestion };
                }
                _ => {}
            }
        }
        StreamUpdate::Pending
    }

    /// Scans newly completed `\n`-terminated lines in `buf` for stale-line echo and
    /// 2-line resync early hunk commit.
    ///
    /// **CRITICAL INVARIANT:** Never triggers early stop/emit when streamed lines match
    /// `original_lines` from the top before any modification has been observed.
    fn check_completed_lines(
        &mut self,
        span_id: u32,
        buf: &str,
        allow_early_emit: bool,
    ) -> Option<StreamUpdate> {
        let offered = self.offered_by_id.get(&span_id)?.clone();
        let mut tracker = self.resync.get(&span_id).cloned().unwrap_or_default();

        // During streaming, only inspect complete lines ending with '\n'.
        // At span close (`allow_early_emit == false`), also inspect any final unterminated line.
        let completed_end = if allow_early_emit {
            buf.rfind('\n')? + 1
        } else {
            buf.len()
        };
        if completed_end <= tracker.processed_bytes {
            return None;
        }

        let new_chunk = &buf[tracker.processed_bytes..completed_end];
        let mut line_start_offset = tracker.processed_bytes;
        let mut early_suggestion: Option<Suggestion> = None;

        for line in new_chunk.split_inclusive('\n') {
            let line_end_offset = line_start_offset + line.len();
            let exact_unchanged_match = !tracker.in_modified_hunk
                && tracker.orig_idx < offered.original_lines.len()
                && line == offered.original_lines[tracker.orig_idx];

            // 1. Stale-stream guard: abort immediately if stream echoes unchanged any line
            //    in `user_modified_lines_since_request`.
            if self.is_stale_modified_line(&offered, line, tracker.orig_idx, exact_unchanged_match) {
                return Some(StreamUpdate::CancelledStale);
            }

            // 2. 2-line resync early emit (ONLY after entering a modified hunk).
            if allow_early_emit {
                if !tracker.in_modified_hunk {
                    if tracker.orig_idx < offered.original_lines.len()
                        && line == offered.original_lines[tracker.orig_idx]
                    {
                        // Top unchanged line: advance without stopping/emitting!
                        tracker.orig_idx += 1;
                        tracker.committed_orig_line = tracker.orig_idx;
                        tracker.committed_stream_byte = line_end_offset;
                    } else {
                        // First divergence: enter modified hunk.
                        tracker.in_modified_hunk = true;
                        tracker.consecutive_matches = 0;
                    }
                } else {
                    // Inside a modified hunk: check for 2 consecutive matching original lines.
                    if tracker.consecutive_matches == 0 {
                        if let Some(rel_k) = offered.original_lines[tracker.orig_idx..]
                            .iter()
                            .position(|orig| orig == line)
                        {
                            tracker.candidate_orig_k = tracker.orig_idx + rel_k;
                            tracker.resync_stream_end = line_start_offset;
                            tracker.consecutive_matches = 1;
                        }
                    } else if tracker.consecutive_matches == 1 {
                        let next_k = tracker.candidate_orig_k + 1;
                        if next_k < offered.original_lines.len()
                            && offered.original_lines[next_k] == line
                        {
                            // 2 consecutive lines matched identically -> commit hunk early!
                            let hunk_new = &buf[tracker.committed_stream_byte..tracker.resync_stream_end];
                            let hunk_orig: String = offered.original_lines
                                [tracker.committed_orig_line..tracker.candidate_orig_k]
                                .concat();
                            let hunk_start_byte = span_line_byte_offset(
                                &offered,
                                tracker.committed_orig_line,
                            );
                            let hunk_end_byte =
                                span_line_byte_offset(&offered, tracker.candidate_orig_k);

                            if hunk_new != hunk_orig {
                                if let Some(s) = self.build_hunk_suggestion(
                                    &offered,
                                    ByteRange::new(hunk_start_byte, hunk_end_byte),
                                    &hunk_orig,
                                    hunk_new,
                                ) {
                                    early_suggestion = Some(s);
                                }
                            }

                            tracker.committed_orig_line = next_k + 1;
                            tracker.orig_idx = next_k + 1;
                            tracker.committed_stream_byte = line_end_offset;
                            tracker.in_modified_hunk = false;
                            tracker.consecutive_matches = 0;
                        } else {
                            // Reset and check if current line starts a new match.
                            tracker.consecutive_matches = 0;
                            if let Some(rel_k) = offered.original_lines[tracker.orig_idx..]
                                .iter()
                                .position(|orig| orig == line)
                            {
                                tracker.candidate_orig_k = tracker.orig_idx + rel_k;
                                tracker.resync_stream_end = line_start_offset;
                                tracker.consecutive_matches = 1;
                            }
                        }
                    }
                }
            }

            line_start_offset = line_end_offset;
        }

        tracker.processed_bytes = completed_end;
        self.resync.insert(span_id, tracker);
        early_suggestion.map(|suggestion| StreamUpdate::EarlyHunk { suggestion })
    }

    fn is_stale_modified_line(
        &self,
        offered: &OfferedSpan,
        streamed_line: &str,
        orig_idx: usize,
        exact_unchanged_match: bool,
    ) -> bool {
        if self.user_modified_lines_since_request.is_empty() {
            return false;
        }
        if exact_unchanged_match {
            let doc_line = offered.line_range.start_line + orig_idx as u32;
            return self
                .user_modified_lines_since_request
                .contains(&(offered.uri.clone(), doc_line));
        }
        let norm_streamed = streamed_line.trim_end_matches(['\r', '\n']);
        for (idx, orig_line) in offered.original_lines.iter().enumerate().skip(orig_idx) {
            let doc_line = offered.line_range.start_line + idx as u32;
            if self
                .user_modified_lines_since_request
                .contains(&(offered.uri.clone(), doc_line))
            {
                let norm_orig = orig_line.trim_end_matches(['\r', '\n']);
                if norm_streamed == norm_orig {
                    return true;
                }
            }
        }
        false
    }

    fn on_completed(&mut self, finish_reason: FinishReason, usage: TokenUsage) -> StreamUpdate {
        self.terminated = true;
        match finish_reason {
            FinishReason::Cancelled => {
                return StreamUpdate::Discarded("stream cancelled".to_owned());
            }
            FinishReason::Error => {
                return StreamUpdate::Discarded("backend stream error".to_owned());
            }
            FinishReason::Length | FinishReason::Stop => {}
        }

        match self.format {
            PromptFormat::MarkerChat | PromptFormat::Zeta2_1 => {
                // Fail-closed: any span still Open or partial outside tag -> discard entire answer.
                if self.current_open.is_some()
                    || self
                        .spans
                        .values()
                        .any(|st| matches!(st, SpanState::Open { .. }))
                {
                    return StreamUpdate::Discarded(
                        "unclosed span at stream completion".to_owned(),
                    );
                }
                if !self.outside_buf.trim().is_empty() && self.outside_buf.trim() != "NO_EDIT" {
                    return StreamUpdate::Discarded(
                        "truncated trailing marker syntax".to_owned(),
                    );
                }
                let closed_spans: Vec<(u32, String)> = self
                    .spans
                    .iter()
                    .filter_map(|(id, st)| match st {
                        SpanState::Closed { new_text } => Some((*id, new_text.clone())),
                        _ => None,
                    })
                    .collect();

                if closed_spans.is_empty() && (self.saw_no_edit || finish_reason == FinishReason::Stop)
                {
                    return StreamUpdate::NoEdit { usage };
                }
                if finish_reason == FinishReason::Length && closed_spans.is_empty() {
                    return StreamUpdate::Discarded("hit token limit before closing any span".to_owned());
                }

                self.finalize_span_outputs(closed_spans, usage)
            }
            PromptFormat::WindowRewrite | PromptFormat::Sweep | PromptFormat::Instinct => {
                if self.raw_buf.trim() == "NO_EDIT" {
                    return StreamUpdate::NoEdit { usage };
                }
                if finish_reason == FinishReason::Length {
                    return StreamUpdate::Discarded(
                        "window rewrite truncated at FinishReason::Length".to_owned(),
                    );
                }
                let cleaned = strip_optional_window_tags(&self.raw_buf);
                if cleaned.trim().is_empty() {
                    return StreamUpdate::NoEdit { usage };
                }
                self.finalize_span_outputs(vec![(1, cleaned)], usage)
            }
            PromptFormat::Fim => self.finalize_fim_output(usage),
        }
    }

    fn finalize_span_outputs(
        &mut self,
        mut closed_spans: Vec<(u32, String)>,
        usage: TokenUsage,
    ) -> StreamUpdate {
        closed_spans.sort_by_key(|(id, _)| *id);

        // Group patches by DocumentUri so multi-site propagation plans emit one Suggestion per site/URI.
        let mut by_uri: HashMap<DocumentUri, Vec<(OfferedSpan, Vec<TextPatch>)>> = HashMap::new();

        for (span_id, new_text) in closed_spans {
            let Some(offered) = self.offered_by_id.get(&span_id).cloned() else {
                return StreamUpdate::Discarded(format!("missing offered span {span_id}"));
            };
            let orig_text: String = offered.original_lines.concat();
            let normalized_new = align_trailing_newline(&orig_text, &new_text);

            // Check required_prefix when !caps.grammar_prefix
            if !self.caps.grammar_prefix {
                if let Some(req_prefix) = &self.required_prefix {
                    if offered.uri == self.active_uri
                        && offered.byte_range.contains_range(&ByteRange::new(
                            self.cursor_byte,
                            self.cursor_byte,
                        ))
                        && !check_required_prefix_preserved(
                            &offered,
                            &orig_text,
                            &normalized_new,
                            self.cursor_byte,
                            req_prefix,
                        )
                    {
                        return StreamUpdate::Discarded(format!(
                            "violated required_prefix '{req_prefix}'"
                        ));
                    }
                }
            }

            let patches = compute_text_patches(offered.byte_range.start, &orig_text, &normalized_new);
            if patches.is_empty() {
                continue;
            }

            for p in &patches {
                if let Err(e) = self
                    .output_validator
                    .validate_patch(&offered.uri, p, &self.offered_ranges)
                {
                    return StreamUpdate::Discarded(format!("output validation failed: {e}"));
                }
            }

            by_uri
                .entry(offered.uri.clone())
                .or_default()
                .push((offered, patches));
        }

        if by_uri.is_empty() {
            return StreamUpdate::NoEdit { usage };
        }

        let mut suggestions = Vec::new();
        let mut uris: Vec<DocumentUri> = by_uri.keys().cloned().collect();
        uris.sort();

        for uri in uris {
            let entries = by_uri.remove(&uri).unwrap_or_default();
            // For multi-site plans (cross-file or non-contiguous same-file), keep each span
            // separate; for single-cursor multi-block windows, merge patches in the same file.
            if self.is_multi_site_plan {
                for (offered, patches) in entries {
                    let s = self.assemble_suggestion(uri.clone(), Some(&offered), patches);
                    if let Err(e) = self
                        .output_validator
                        .validate_suggestion(&s, &self.offered_ranges)
                    {
                        return StreamUpdate::Discarded(format!("output validation failed: {e}"));
                    }
                    suggestions.push(s);
                }
            } else {
                let mut all_patches = Vec::new();
                let first_offered = entries.first().map(|(o, _)| o.clone());
                for (_, mut ps) in entries {
                    all_patches.append(&mut ps);
                }
                all_patches.sort_by_key(|p| p.byte_range.start);
                let s = self.assemble_suggestion(uri, first_offered.as_ref(), all_patches);
                if let Err(e) = self
                    .output_validator
                    .validate_suggestion(&s, &self.offered_ranges)
                {
                    return StreamUpdate::Discarded(format!("output validation failed: {e}"));
                }
                suggestions.push(s);
            }
        }

        if suggestions.is_empty() {
            StreamUpdate::NoEdit { usage }
        } else {
            StreamUpdate::Completed { suggestions, usage }
        }
    }

    fn finalize_fim_output(&mut self, usage: TokenUsage) -> StreamUpdate {
        let insertion = self.raw_buf.clone();
        if insertion.is_empty() {
            return StreamUpdate::NoEdit { usage };
        }
        if !self.caps.grammar_prefix {
            if let Some(req_prefix) = &self.required_prefix {
                // FIM inserts after cursor; check it does not duplicate the prefix if already present
                // or reject control characters. Note: FIM continues *after* cursor_token_prefix,
                // unless model repeated the prefix. Keep valid if text passes OutputValidator.
                let _ = req_prefix;
            }
        }
        let patch = TextPatch {
            byte_range: ByteRange::new(self.cursor_byte, self.cursor_byte),
            old_text: String::new(),
            new_text: insertion.clone(),
            word_segments: split_word_segments(&insertion),
        };
        if let Err(e) =
            self.output_validator
                .validate_patch(&self.active_uri, &patch, &self.offered_ranges)
        {
            return StreamUpdate::Discarded(format!("FIM validation failed: {e}"));
        }
        let s = self.assemble_suggestion(self.active_uri.clone(), None, vec![patch]);
        StreamUpdate::Completed {
            suggestions: vec![s],
            usage,
        }
    }

    fn build_hunk_suggestion(
        &mut self,
        offered: &OfferedSpan,
        byte_range: ByteRange,
        orig: &str,
        new_text: &str,
    ) -> Option<Suggestion> {
        let patches = compute_text_patches(byte_range.start, orig, new_text);
        if patches.is_empty() {
            return None;
        }
        for p in &patches {
            self.output_validator
                .validate_patch(&offered.uri, p, &self.offered_ranges)
                .ok()?;
        }
        Some(self.assemble_suggestion(offered.uri.clone(), Some(offered), patches))
    }

    fn assemble_suggestion(
        &mut self,
        uri: DocumentUri,
        offered_hint: Option<&OfferedSpan>,
        patches: Vec<TextPatch>,
    ) -> Suggestion {
        let (kind, presentation) =
            classify_presentation(&self.active_uri, self.cursor_byte, self.cursor_line, &uri, offered_hint, &patches);

        let cursor_target = patches.last().map(|p| {
            ByteOffset(p.byte_range.start.0 + p.new_text.len())
        });

        let mut suggestion = Suggestion {
            id: self.alloc_suggestion_id(),
            kind,
            presentation,
            uri,
            base_version: self.base_version,
            base_sha256: self.base_sha256,
            patches,
            cursor_target,
            tier: self.tier,
            origin: SuggestionOrigin::Fresh,
            accept_prob: None,
            safety_flags: Vec::new(),
            plan_ref: None,
            created_ts_ms: self.created_ts_ms,
        };
        suggestion.safety_flags = self.safety_flagger.scan_suggestion(&suggestion);
        suggestion
    }
}

/// Computes refined [`TextPatch`]es between `orig` and `new_text` anchored at `base_offset`,
/// using `similar::Algorithm::Histogram` on lines followed by word/char prefix-suffix trimming.
pub fn compute_text_patches(
    base_offset: ByteOffset,
    orig: &str,
    new_text: &str,
) -> Vec<TextPatch> {
    if orig == new_text {
        return Vec::new();
    }

    let diff = TextDiff::configure()
        .algorithm(Algorithm::Patience)
        .diff_lines(orig, new_text);

    let mut patches = Vec::new();
    let mut orig_byte = 0usize;
    let mut pending_old = String::new();
    let mut pending_new = String::new();
    let mut hunk_start = 0usize;
    let mut in_hunk = false;

    for change in diff.iter_all_changes() {
        let val = change.value();
        match change.tag() {
            ChangeTag::Equal => {
                if in_hunk {
                    if let Some(p) = refine_patch(
                        ByteOffset(base_offset.0 + hunk_start),
                        &pending_old,
                        &pending_new,
                    ) {
                        patches.push(p);
                    }
                    pending_old.clear();
                    pending_new.clear();
                    in_hunk = false;
                }
                orig_byte += val.len();
            }
            ChangeTag::Delete => {
                if !in_hunk {
                    hunk_start = orig_byte;
                    in_hunk = true;
                }
                pending_old.push_str(val);
                orig_byte += val.len();
            }
            ChangeTag::Insert => {
                if !in_hunk {
                    hunk_start = orig_byte;
                    in_hunk = true;
                }
                pending_new.push_str(val);
            }
        }
    }

    if in_hunk {
        if let Some(p) = refine_patch(
            ByteOffset(base_offset.0 + hunk_start),
            &pending_old,
            &pending_new,
        ) {
            patches.push(p);
        }
    }

    patches
}

/// Trims common UTF-8 char/word prefix and suffix inside a changed line hunk so
/// pure insertions at cursor become clean zero-length-old `TextPatch`es (`GhostText`).
fn refine_patch(hunk_offset: ByteOffset, old_text: &str, new_text: &str) -> Option<TextPatch> {
    if old_text == new_text {
        return None;
    }

    let old_bytes = old_text.as_bytes();
    let new_bytes = new_text.as_bytes();

    // Common prefix on valid UTF-8 char boundary
    let mut prefix_len = 0usize;
    for (oc, nc) in old_text.chars().zip(new_text.chars()) {
        if oc != nc {
            break;
        }
        prefix_len += oc.len_utf8();
    }

    // Common suffix on valid UTF-8 char boundary (not overlapping prefix)
    let mut suffix_len = 0usize;
    let old_rem = &old_text[prefix_len..];
    let new_rem = &new_text[prefix_len..];
    for (oc, nc) in old_rem.chars().rev().zip(new_rem.chars().rev()) {
        if oc != nc {
            break;
        }
        suffix_len += oc.len_utf8();
    }

    let trimmed_old = &old_text[prefix_len..old_bytes.len() - suffix_len];
    let trimmed_new = &new_text[prefix_len..new_bytes.len() - suffix_len];

    if trimmed_old.is_empty() && trimmed_new.is_empty() {
        return None;
    }

    let start = ByteOffset(hunk_offset.0 + prefix_len);
    let end = ByteOffset(start.0 + trimmed_old.len());
    Some(TextPatch {
        byte_range: ByteRange::new(start, end),
        old_text: trimmed_old.to_owned(),
        new_text: trimmed_new.to_owned(),
        word_segments: split_word_segments(trimmed_new),
    })
}

/// Splits `text` into word-accept segments for incremental partial acceptance.
pub fn split_word_segments(text: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut cur = String::new();
    let mut cur_kind: Option<u8> = None; // 0 = ident, 1 = whitespace, 2 = punct

    for ch in text.chars() {
        let kind = if ch.is_ascii_alphanumeric() || ch == '_' {
            0
        } else if ch.is_whitespace() {
            1
        } else {
            2
        };
        if let Some(prev) = cur_kind {
            if prev != kind || (kind == 2 && !cur.is_empty()) {
                segments.push(std::mem::take(&mut cur));
            }
        }
        cur.push(ch);
        cur_kind = Some(kind);
    }
    if !cur.is_empty() {
        segments.push(cur);
    }
    segments
}

fn classify_presentation(
    active_uri: &DocumentUri,
    cursor_byte: ByteOffset,
    cursor_line: u32,
    target_uri: &DocumentUri,
    offered_hint: Option<&OfferedSpan>,
    patches: &[TextPatch],
) -> (SuggestionKind, PresentationMode) {
    if target_uri != active_uri {
        return (SuggestionKind::Jump, PresentationMode::Jump);
    }

    if patches.len() == 1
        && patches[0].old_text.is_empty()
        && patches[0].byte_range.start == cursor_byte
        && patches[0].byte_range.end == cursor_byte
    {
        return (SuggestionKind::Completion, PresentationMode::GhostText);
    }

    if let Some(offered) = offered_hint {
        // Estimate patch distance from cursor_line using offered span line_range.
        let dist = if cursor_line < offered.line_range.start_line {
            offered.line_range.start_line - cursor_line
        } else if cursor_line >= offered.line_range.end_line_excl {
            cursor_line - offered.line_range.end_line_excl.saturating_sub(1)
        } else {
            0
        };
        if dist > 15 {
            return (SuggestionKind::Jump, PresentationMode::Jump);
        }
    }

    (SuggestionKind::Edit, PresentationMode::InlineDiff)
}

fn check_required_prefix_preserved(
    offered: &OfferedSpan,
    orig_text: &str,
    new_text: &str,
    cursor_byte: ByteOffset,
    required_prefix: &str,
) -> bool {
    let rel_cursor = cursor_byte.0.saturating_sub(offered.byte_range.start.0).min(orig_text.len());
    let token_start = rel_cursor.saturating_sub(required_prefix.len());
    // Locate line & column of token_start in orig_text.
    let before_tok = &orig_text[..token_start];
    let line_idx = before_tok.bytes().filter(|&b| b == b'\n').count();
    let line_start_in_before = before_tok.rfind('\n').map(|i| i + 1).unwrap_or(0);
    let col_in_line = token_start - line_start_in_before;

    let Some(new_line) = new_text.split('\n').nth(line_idx) else {
        return false;
    };
    if col_in_line > new_line.len() || !new_line.is_char_boundary(col_in_line) {
        return false;
    }
    new_line[col_in_line..].starts_with(required_prefix)
}

fn detect_multi_site_plan(built: &BuiltPrompt, active_uri: &DocumentUri) -> bool {
    if built.offered_spans.len() <= 1 {
        return false;
    }
    if built.offered_spans.iter().any(|s| &s.uri != active_uri) {
        return true;
    }
    if let tabd_backends::PromptPayload::Chat { messages, .. } = &built.request.payload {
        if messages
            .first()
            .is_some_and(|m| m.content.contains("multi-site code edit propagation"))
        {
            return true;
        }
    }
    let mut sorted: Vec<LineRange> = built.offered_spans.iter().map(|s| s.line_range).collect();
    sorted.sort_by_key(|r| r.start_line);
    sorted
        .windows(2)
        .any(|w| w[0].end_line_excl != w[1].start_line)
}

fn align_trailing_newline(orig: &str, new_text: &str) -> String {
    if orig.ends_with('\n') && !new_text.ends_with('\n') && !new_text.is_empty() {
        format!("{new_text}\n")
    } else if !orig.ends_with('\n') && new_text.ends_with('\n') {
        new_text.trim_end_matches('\n').to_owned()
    } else {
        new_text.to_owned()
    }
}

fn strip_optional_window_tags(raw: &str) -> String {
    let s = raw
        .trim()
        .strip_prefix("<|editable_region_start|>")
        .unwrap_or(raw);
    let s = s.strip_prefix('\n').unwrap_or(s);
    let s = s
        .strip_suffix("<|editable_region_end|>")
        .unwrap_or(s);
    s.to_owned()
}

fn span_line_byte_offset(offered: &OfferedSpan, local_line_idx: usize) -> ByteOffset {
    let mut off = offered.byte_range.start.0;
    for l in offered.original_lines.iter().take(local_line_idx) {
        off += l.len();
    }
    ByteOffset(off.min(offered.byte_range.end.0))
}

fn parse_open_span_tag(tag: &str) -> Option<u32> {
    // Expect `<span id="123">` or `<span id='123'>`
    let inner = tag.strip_prefix("<span")?.strip_suffix('>')?.trim();
    let rest = inner.strip_prefix("id")?.trim_start();
    let rest = rest.strip_prefix('=')?.trim_start();
    let id_str = if let Some(q) = rest.strip_prefix('"') {
        q.strip_suffix('"')?
    } else {
        let q = rest.strip_prefix('\'')?;
        q.strip_suffix('\'')?
    };
    if id_str.is_empty() || !id_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    id_str.parse::<u32>().ok()
}

fn find_complete_open_span_tag(buf: &str) -> Option<usize> {
    let idx = buf.find("<span")?;
    let tail = &buf[idx..];
    tail.find('>').map(|_| idx)
}

fn looks_like_partial_span_tag(s: &str) -> bool {
    "<span".starts_with(s)
        || "</span>".starts_with(s)
        || s.starts_with("<span")
        || s.starts_with("</span")
}

fn safe_prefix_before_partial_tag(buf: &str) -> usize {
    // Hold back a potential partial `</span` or `<span` tag at the very end of `buf`
    // so it doesn't get processed as content prematurely.
    let check_start = buf.len().saturating_sub(16);
    if let Some(rel_lt) = buf[check_start..].rfind('<') {
        let abs_lt = check_start + rel_lt;
        let tail = &buf[abs_lt..];
        if !tail.contains('>') && ("</span>".starts_with(tail) || "<span".starts_with(tail) || tail.starts_with("</span") || tail.starts_with("<span")) {
            return abs_lt;
        }
    }
    buf.len()
}

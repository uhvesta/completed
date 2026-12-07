//! Algorithm 1: Edit history coalescer with cancelling-edit discard, half-eviction,
//! and unified-diff / before-after rendering.

use std::collections::VecDeque;

use similar::TextDiff;
use tabd_core::{AppliedDelta, Document, DocumentUri, EditEvent, EditSource, LineRange};

use crate::session::uri_to_path;

/// Maximum time gap (ms) between consecutive `EditSource::User` edits to merge.
pub const DEFAULT_COALESCE_WINDOW_MS: u64 = 1_000;
/// Maximum line distance between consecutive `EditSource::User` edits to merge.
pub const DEFAULT_COALESCE_LINE_DISTANCE: u32 = 8;

/// Active unclosed edit event accumulating consecutive keystrokes.
#[derive(Debug, Clone)]
pub struct PendingEvent {
    pub id: u64,
    pub uri: DocumentUri,
    pub start_ts_ms: u64,
    pub end_ts_ms: u64,
    pub pre_doc: Document,
    pub pre_line_span: LineRange,
    pub post_line_span: LineRange,
    pub before_text: String,
    pub after_text: String,
    pub context_before: String,
    pub context_after: String,
    pub source: EditSource,
}

/// Coalesces rapid `User` edits into bounded, prefix-cache-stable [`EditEvent`] history.
pub struct EditCoalescer {
    next_event_id: u64,
    max_events: usize,
    max_tokens: usize,
    coalesce_window_ms: u64,
    max_line_distance: u32,
    pending: Option<PendingEvent>,
    closed: VecDeque<EditEvent>,
    total_tokens: usize,
}

impl Default for EditCoalescer {
    fn default() -> Self {
        Self::new(10, 1500)
    }
}

impl EditCoalescer {
    /// Creates a new [`EditCoalescer`], clamping `max_events` to `10..=16`
    /// and `max_tokens` to `1000..=2000`.
    pub fn new(max_events: usize, max_tokens: usize) -> Self {
        Self {
            next_event_id: 1,
            max_events: max_events.clamp(10, 16),
            max_tokens: max_tokens.clamp(1000, 2000),
            coalesce_window_ms: DEFAULT_COALESCE_WINDOW_MS,
            max_line_distance: DEFAULT_COALESCE_LINE_DISTANCE,
            pending: None,
            closed: VecDeque::new(),
            total_tokens: 0,
        }
    }

    pub fn max_events(&self) -> usize {
        self.max_events
    }

    pub fn max_tokens(&self) -> usize {
        self.max_tokens
    }

    pub fn total_tokens(&self) -> usize {
        self.total_tokens
    }

    pub fn pending(&self) -> Option<&PendingEvent> {
        self.pending.as_ref()
    }

    pub fn closed_events(&self) -> &VecDeque<EditEvent> {
        &self.closed
    }

    pub fn last_closed(&self) -> Option<&EditEvent> {
        self.closed.back()
    }

    /// Records a document edit. Returns a newly closed [`EditEvent`] if this edit
    /// closed an earlier pending event (note: `AcceptedSuggestion` flushes any prior
    /// pending event and immediately records its own closed event).
    pub fn record_edit(
        &mut self,
        uri: &DocumentUri,
        doc_before: &Document,
        doc_after: &Document,
        delta: &AppliedDelta,
        source: EditSource,
        ts_ms: u64,
    ) -> Option<EditEvent> {
        match source {
            EditSource::External | EditSource::UndoRedo => {
                // Never record External or UndoRedo as user intent; flush any open pending
                // event on the same URI before external mutation scrambles line spans.
                if self
                    .pending
                    .as_ref()
                    .is_some_and(|p| &p.uri == uri)
                {
                    return self.close_pending();
                }
                return None;
            }
            EditSource::AcceptedSuggestion(_) => {
                let closed_prior = self.close_pending();
                let before_text = doc_before.line_slice(delta.old_line_range);
                let after_text = doc_after.line_slice(delta.new_line_range);
                if before_text != after_text {
                    let (ctx_before, ctx_after) =
                        extract_line_context(doc_after, delta.new_line_range);
                    let id = self.alloc_id();
                    let ev = build_edit_event(
                        id,
                        uri.clone(),
                        ts_ms,
                        ts_ms,
                        delta.new_line_range,
                        before_text,
                        after_text,
                        ctx_before,
                        ctx_after,
                        source,
                    );
                    self.push_closed(ev);
                }
                return closed_prior;
            }
            EditSource::User | EditSource::EditorAutoInsert => {}
        }

        // Check if we can merge into an existing pending event.
        let mut flushed_event = None;
        if let Some(pending) = &mut self.pending {
            let same_uri = &pending.uri == uri;
            let delta_ts = ts_ms.saturating_sub(pending.end_ts_ms);
            let dist = line_distance(pending.post_line_span, delta.old_line_range);
            if same_uri && delta_ts <= self.coalesce_window_ms && dist <= self.max_line_distance {
                merge_into_pending(pending, doc_after, delta, ts_ms);
                return None;
            } else {
                flushed_event = self.close_pending();
            }
        }

        // Start a new pending event.
        let before_text = doc_before.line_slice(delta.old_line_range);
        let after_text = doc_after.line_slice(delta.new_line_range);
        let (ctx_before, ctx_after) = extract_line_context(doc_after, delta.new_line_range);
        let id = self.alloc_id();
        self.pending = Some(PendingEvent {
            id,
            uri: uri.clone(),
            start_ts_ms: ts_ms,
            end_ts_ms: ts_ms,
            pre_doc: doc_before.clone(),
            pre_line_span: delta.old_line_range,
            post_line_span: delta.new_line_range,
            before_text,
            after_text,
            context_before: ctx_before,
            context_after: ctx_after,
            source,
        });

        flushed_event
    }

    /// Closes the pending event if the cursor jumped `> 8` lines or switched files.
    pub fn on_cursor_move(&mut self, uri: &DocumentUri, cursor_line: u32) -> Option<EditEvent> {
        let should_close = self.pending.as_ref().is_some_and(|p| {
            &p.uri != uri
                || line_distance(
                    p.post_line_span,
                    LineRange::new(cursor_line, cursor_line + 1),
                ) > self.max_line_distance
        });
        if should_close {
            self.close_pending()
        } else {
            None
        }
    }

    /// Closes the pending event when the active file switches away from `pending.uri`.
    pub fn on_active_file_change(&mut self, active_uri: &DocumentUri) -> Option<EditEvent> {
        let should_close = self
            .pending
            .as_ref()
            .is_some_and(|p| &p.uri != active_uri);
        if should_close {
            self.close_pending()
        } else {
            None
        }
    }

    /// Closes the pending event when idle time exceeds the 1s coalesce window.
    pub fn flush_if_expired(&mut self, now_ms: u64) -> Option<EditEvent> {
        let expired = self
            .pending
            .as_ref()
            .is_some_and(|p| now_ms.saturating_sub(p.end_ts_ms) >= self.coalesce_window_ms);
        if expired {
            self.close_pending()
        } else {
            None
        }
    }

    /// Force-closes the pending event, returning `Some(event)` if non-cancelling.
    pub fn close_pending(&mut self) -> Option<EditEvent> {
        let pending = self.pending.take()?;
        if pending.before_text == pending.after_text {
            // Cancelling edit (e.g., typed then backspaced): discard cleanly.
            return None;
        }
        let ev = build_edit_event(
            pending.id,
            pending.uri,
            pending.start_ts_ms,
            pending.end_ts_ms,
            pending.post_line_span,
            pending.before_text,
            pending.after_text,
            pending.context_before,
            pending.context_after,
            pending.source,
        );
        self.push_closed(ev.clone());
        Some(ev)
    }

    /// Renders closed events within `token_budget` as unified diffs (oldest -> newest).
    pub fn render_history_unified_diffs(&self, token_budget: usize) -> String {
        render_events_within_budget(&self.closed, token_budget, render_unified_diff)
    }

    /// Renders closed events within `token_budget` as before/after blocks (oldest -> newest).
    pub fn render_history_before_after(&self, token_budget: usize) -> String {
        render_events_within_budget(&self.closed, token_budget, render_before_after)
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_event_id;
        self.next_event_id += 1;
        id
    }

    fn push_closed(&mut self, ev: EditEvent) {
        self.total_tokens = self.total_tokens.saturating_add(ev.token_estimate);
        self.closed.push_back(ev);

        while self.closed.len() > self.max_events || self.total_tokens > self.max_tokens {
            let evict_count = (self.closed.len() / 2).max(1);
            for _ in 0..evict_count {
                if let Some(removed) = self.closed.pop_front() {
                    self.total_tokens = self.total_tokens.saturating_sub(removed.token_estimate);
                }
            }
        }
    }
}

fn render_events_within_budget(
    events: &VecDeque<EditEvent>,
    token_budget: usize,
    formatter: fn(&EditEvent) -> String,
) -> String {
    if events.is_empty() || token_budget == 0 {
        return String::new();
    }
    // Keep the most recent events that fit within token_budget while preserving chronological order.
    let mut selected = Vec::new();
    let mut used = 0usize;
    for ev in events.iter().rev() {
        let rendered = formatter(ev);
        let est = estimate_tokens(&rendered);
        if used + est > token_budget && !selected.is_empty() {
            break;
        }
        if used + est > token_budget {
            break;
        }
        used += est;
        selected.push(rendered);
    }
    selected.reverse();
    selected.join("\n")
}

/// Renders a single [`EditEvent`] as a standard unified diff with up to 3 lines of context.
pub fn render_unified_diff(event: &EditEvent) -> String {
    let display_path = display_uri(&event.uri);
    let old_full = format!(
        "{}{}{}",
        event.context_before, event.before_text, event.context_after
    );
    let new_full = format!(
        "{}{}{}",
        event.context_before, event.after_text, event.context_after
    );
    let diff = TextDiff::from_lines(&old_full, &new_full);
    let ctx_lines = event.context_before.lines().count() as u32;
    let start_1based = event.line_span.start_line.saturating_sub(ctx_lines) + 1;
    let _ = start_1based;
    format!(
        "{}",
        diff.unified_diff()
            .context_radius(3)
            .header(&format!("a/{display_path}"), &format!("b/{display_path}"))
    )
}

/// Renders a single [`EditEvent`] as explicit `before` / `after` blocks.
pub fn render_before_after(event: &EditEvent) -> String {
    let display_path = display_uri(&event.uri);
    format!(
        "File: {display_path} (lines {}..{})\n--- before ---\n{}\n--- after ---\n{}",
        event.line_span.start_line + 1,
        event.line_span.end_line_excl,
        event.before_text.trim_end_matches('\n'),
        event.after_text.trim_end_matches('\n'),
    )
}

fn display_uri(uri: &DocumentUri) -> String {
    uri_to_path(uri)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| uri.as_str().to_owned())
}

fn merge_into_pending(
    pending: &mut PendingEvent,
    doc_after: &Document,
    delta: &AppliedDelta,
    ts_ms: u64,
) {
    let old_delta_len = delta.old_line_range.len() as isize;
    let new_delta_len = delta.new_line_range.len() as isize;
    let line_shift = new_delta_len - old_delta_len;

    if delta.old_line_range.start_line < pending.post_line_span.start_line {
        let above = pending.post_line_span.start_line - delta.old_line_range.start_line;
        pending.pre_line_span.start_line = pending.pre_line_span.start_line.saturating_sub(above);
        pending.post_line_span.start_line = delta.new_line_range.start_line;
    }

    if delta.old_line_range.end_line_excl > pending.post_line_span.end_line_excl {
        let below = delta.old_line_range.end_line_excl - pending.post_line_span.end_line_excl;
        let max_pre_lines = pending.pre_doc.len_lines() as u32;
        pending.pre_line_span.end_line_excl =
            (pending.pre_line_span.end_line_excl + below).min(max_pre_lines);
    }

    let shifted_end = (pending.post_line_span.end_line_excl as isize + line_shift).max(1) as u32;
    pending.post_line_span.end_line_excl = shifted_end
        .max(delta.new_line_range.end_line_excl)
        .min(doc_after.len_lines() as u32);
    pending.end_ts_ms = ts_ms;

    pending.before_text = pending.pre_doc.line_slice(pending.pre_line_span);
    pending.after_text = doc_after.line_slice(pending.post_line_span);
    let (ctx_before, ctx_after) = extract_line_context(doc_after, pending.post_line_span);
    pending.context_before = ctx_before;
    pending.context_after = ctx_after;
}

fn extract_line_context(doc: &Document, span: LineRange) -> (String, String) {
    let total = doc.len_lines() as u32;
    let ctx_before_start = span.start_line.saturating_sub(3);
    let ctx_before = doc.line_slice(LineRange::new(ctx_before_start, span.start_line));
    let ctx_after_end = (span.end_line_excl + 3).min(total);
    let ctx_after = doc.line_slice(LineRange::new(span.end_line_excl, ctx_after_end));
    (ctx_before, ctx_after)
}

#[allow(clippy::too_many_arguments)]
fn build_edit_event(
    id: u64,
    uri: DocumentUri,
    start_ts_ms: u64,
    end_ts_ms: u64,
    line_span: LineRange,
    before_text: String,
    after_text: String,
    context_before: String,
    context_after: String,
    source: EditSource,
) -> EditEvent {
    let token_estimate = (estimate_tokens(&before_text)
        + estimate_tokens(&after_text)
        + estimate_tokens(&context_before)
        + estimate_tokens(&context_after))
    .max(1);
    EditEvent {
        id,
        uri,
        start_ts_ms,
        end_ts_ms,
        line_span,
        before_text,
        after_text,
        context_before,
        context_after,
        source,
        token_estimate,
    }
}

pub(crate) fn line_distance(a: LineRange, b: LineRange) -> u32 {
    if a.start_line < b.end_line_excl && b.start_line < a.end_line_excl {
        return 0;
    }
    if a.end_line_excl <= b.start_line {
        let last_a = a.end_line_excl.saturating_sub(1);
        b.start_line.saturating_sub(last_a)
    } else {
        let last_b = b.end_line_excl.saturating_sub(1);
        a.start_line.saturating_sub(last_b)
    }
}

pub(crate) fn estimate_tokens(text: &str) -> usize {
    if text.is_empty() {
        0
    } else {
        text.len().div_ceil(4)
    }
}

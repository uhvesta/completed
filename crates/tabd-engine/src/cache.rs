//! Algorithms 6 & 7: Fail-closed type-through cache, `EditorAutoInsert` delimiter matching,
//! delta rebase, replacement policy, and depth-1 speculative follow-up management.

use std::collections::{HashSet, VecDeque};
use std::hash::{Hash, Hasher};

use tabd_core::{
    AppliedDelta, ByteOffset, ByteRange, Document, DocumentUri, EditSource, PresentationMode,
    RequestId, Suggestion, SuggestionId, SuggestionKind, SuggestionOrigin,
};

use crate::stream_diff::split_word_segments;

const MAX_RECENT_REJECTS: usize = 64;

/// Metadata for an in-flight model request used for stale-stream detection and rebase.
#[derive(Debug, Clone)]
pub struct InFlightRequest {
    pub request_id: RequestId,
    pub uri: DocumentUri,
    pub base_version: i64,
    pub base_sha256: [u8; 32],
    pub user_modified_lines: HashSet<u32>,
    pub applied_deltas: Vec<AppliedDelta>,
}

/// Active cached suggestion with optional depth-1 speculative follow-up.
#[derive(Debug, Clone)]
pub struct ActiveSuggestion {
    pub suggestion: Suggestion,
    pub speculative_next: Option<Box<Suggestion>>,
    pub shown: bool,
}

/// Result of feeding a document delta into [`SuggestionCache::on_user_delta`].
#[derive(Debug, Clone)]
pub enum CacheDeltaOutcome {
    /// No active suggestion on this document (or delta did not affect cache).
    NoActive,
    /// Delta matched type-through or `EditorAutoInsert`; serve updated suggestion immediately (`< 20 ms`, zero model call).
    Advance(Suggestion),
    /// User typed the entire remaining suggestion verbatim; clear UI cleanly (or promote speculative).
    ConsumedAll {
        promoted_speculative: Option<Suggestion>,
    },
    /// User diverged or over-deleted; fail closed and hide suggestion.
    InvalidateAndHide,
}

/// Manages active suggestion, type-through state, delta rebase, and depth-1 speculative follow-ups.
#[derive(Debug)]
pub struct SuggestionCache {
    active: Option<ActiveSuggestion>,
    active_speculative_depth: u8,
    in_flight: Option<InFlightRequest>,
    recently_rejected: VecDeque<u64>,
    cache_hits: u64,
}

impl Default for SuggestionCache {
    fn default() -> Self {
        Self::new()
    }
}

impl SuggestionCache {
    pub fn new() -> Self {
        Self {
            active: None,
            active_speculative_depth: 0,
            in_flight: None,
            recently_rejected: VecDeque::new(),
            cache_hits: 0,
        }
    }

    pub fn cache_hits(&self) -> u64 {
        self.cache_hits
    }

    pub fn active(&self) -> Option<&Suggestion> {
        self.active.as_ref().map(|a| &a.suggestion)
    }

    pub fn speculative_next(&self) -> Option<&Suggestion> {
        self.active
            .as_ref()
            .and_then(|a| a.speculative_next.as_deref())
    }

    pub fn in_flight(&self) -> Option<&InFlightRequest> {
        self.in_flight.as_ref()
    }

    /// Registers a newly dispatched in-flight request.
    pub fn set_in_flight(&mut self, req: InFlightRequest) {
        self.in_flight = Some(req);
    }

    /// Clears the active in-flight request tracking record.
    pub fn clear_in_flight(&mut self, request_id: RequestId) {
        if self
            .in_flight
            .as_ref()
            .is_some_and(|r| r.request_id == request_id)
        {
            self.in_flight = None;
        }
    }

    /// Marks the currently active suggestion as shown to the editor.
    pub fn mark_shown(&mut self, suggestion_id: SuggestionId) {
        if let Some(a) = &mut self.active {
            if a.suggestion.id == suggestion_id {
                a.shown = true;
            }
        }
    }

    /// Installs or conditionally replaces the active suggestion after rebasing onto `current_doc`.
    ///
    /// Replacement invariant: replaces `S_curr` ONLY if `S_curr` is invalid or `S_new`
    /// is strictly better (larger edit distance or higher `accept_prob`).
    pub fn install_or_replace(
        &mut self,
        s_new: Suggestion,
        current_doc: &Document,
    ) -> Option<Suggestion> {
        let rebased_new = if s_new.base_version == current_doc.version
            && s_new.base_sha256 == current_doc.sha256
        {
            s_new
        } else {
            let deltas: Vec<AppliedDelta> = self
                .in_flight
                .as_ref()
                .filter(|r| r.uri == s_new.uri && r.base_version == s_new.base_version)
                .map(|r| r.applied_deltas.clone())
                .unwrap_or_default();
            rebase_suggestion(s_new, &deltas, current_doc)?
        };

        let should_install = match &self.active {
            None => true,
            Some(curr) => {
                if curr.suggestion.uri != rebased_new.uri
                    || curr.suggestion.base_sha256 != current_doc.sha256
                {
                    true
                } else {
                    should_replace(&curr.suggestion, &rebased_new)
                }
            }
        };

        if should_install {
            self.active_speculative_depth = if rebased_new.origin == SuggestionOrigin::Speculative {
                1
            } else {
                0
            };
            self.active = Some(ActiveSuggestion {
                suggestion: rebased_new.clone(),
                speculative_next: None,
                shown: false,
            });
            Some(rebased_new)
        } else {
            None
        }
    }

    /// Invalidates the active suggestion and any attached depth-1 speculative follow-up.
    pub fn invalidate(&mut self) {
        self.active = None;
        self.active_speculative_depth = 0;
    }

    /// Returns `true` iff a depth-1 speculative follow-up can be attached to `parent_id`.
    pub fn can_attach_speculative(&self, parent_id: SuggestionId) -> bool {
        let Some(active) = &self.active else {
            return false;
        };
        active.suggestion.id == parent_id
            && self.active_speculative_depth == 0
            && active.suggestion.origin != SuggestionOrigin::Speculative
            && active.speculative_next.is_none()
    }

    /// Attaches a depth-1 speculative follow-up to `parent_id` (never chains to depth 2).
    pub fn attach_speculative(&mut self, parent_id: SuggestionId, mut next: Suggestion) -> bool {
        if !self.can_attach_speculative(parent_id) {
            return false;
        }
        let Some(active) = &mut self.active else {
            return false;
        };
        next.origin = SuggestionOrigin::Speculative;
        active.speculative_next = Some(Box::new(next));
        true
    }

    /// Promotes `speculative_next` immediately when `accepted_id` is accepted.
    pub fn promote_speculative_on_accept(&mut self, accepted_id: SuggestionId) -> Option<Suggestion> {
        self.active_speculative_depth = 0;
        let active = self.active.take()?;
        if active.suggestion.id != accepted_id {
            return None;
        }
        if let Some(next) = active.speculative_next {
            let promoted = *next;
            self.active = Some(ActiveSuggestion {
                suggestion: promoted.clone(),
                speculative_next: None,
                shown: false,
            });
            self.active_speculative_depth = 1;
            self.cache_hits += 1;
            Some(promoted)
        } else {
            None
        }
    }

    /// Discards active suggestion and speculative follow-up on reject, and records
    /// `(old_text, new_text)` hashes for Stage 1 filter veto.
    pub fn discard_on_reject(&mut self, rejected_id: SuggestionId) {
        let patches = if let Some(active) = &self.active {
            if active.suggestion.id == rejected_id {
                Some(active.suggestion.patches.clone())
            } else {
                None
            }
        } else {
            None
        };
        if let Some(patches) = patches {
            for p in &patches {
                self.record_rejected_patch(&p.old_text, &p.new_text);
            }
            self.active = None;
            self.active_speculative_depth = 0;
        }
    }

    /// Records a rejected `(old_text, new_text)` pair for Stage 1 duplicate-reject suppression.
    pub fn record_rejected_patch(&mut self, old_text: &str, new_text: &str) {
        let h = hash_patch_pair(old_text, new_text);
        if self.recently_rejected.len() >= MAX_RECENT_REJECTS {
            self.recently_rejected.pop_front();
        }
        self.recently_rejected.push_back(h);
    }

    /// Checks whether `(old_text, new_text)` matches a recently rejected suggestion.
    pub fn is_recently_rejected(&self, old_text: &str, new_text: &str) -> bool {
        let h = hash_patch_pair(old_text, new_text);
        self.recently_rejected.contains(&h)
    }

    /// Processes a document delta: updates in-flight tracking and performs fail-closed
    /// type-through / `EditorAutoInsert` matching against the active suggestion.
    pub fn on_user_delta(
        &mut self,
        uri: &DocumentUri,
        doc_after: &Document,
        delta: &AppliedDelta,
        source: EditSource,
        now_ms: u64,
    ) -> CacheDeltaOutcome {
        // 1. Update in-flight stale tracking & rebase delta log.
        if let Some(req) = &mut self.in_flight {
            if &req.uri == uri {
                for line in delta.old_line_range.start_line..delta.old_line_range.end_line_excl {
                    req.user_modified_lines.insert(line);
                }
                for line in delta.new_line_range.start_line..delta.new_line_range.end_line_excl {
                    req.user_modified_lines.insert(line);
                }
                req.applied_deltas.push(delta.clone());
            }
        }

        let Some(active) = self.active.as_ref() else {
            return CacheDeltaOutcome::NoActive;
        };
        if &active.suggestion.uri != uri {
            return CacheDeltaOutcome::NoActive;
        }

        if matches!(source, EditSource::External | EditSource::UndoRedo) {
            self.active = None;
            self.active_speculative_depth = 0;
            return CacheDeltaOutcome::InvalidateAndHide;
        }

        if matches!(source, EditSource::AcceptedSuggestion(_)) {
            return CacheDeltaOutcome::NoActive;
        }

        let s = &active.suggestion;
        let Some((s_start, s_end)) = suggestion_span_bounds(s) else {
            self.active = None;
            self.active_speculative_depth = 0;
            return CacheDeltaOutcome::InvalidateAndHide;
        };

        // Fail-closed over-deletion invariant:
        // If user deleted ANY byte outside [S.start..S.end] OR deleted preserved bytes inside S,
        // immediately drop S and speculative_next.
        if !delta.removed_text.is_empty() {
            if delta.byte_range.start < s_start || delta.byte_range.end > s_end {
                self.active = None;
                self.active_speculative_depth = 0;
                return CacheDeltaOutcome::InvalidateAndHide;
            }
            if delta_deletes_preserved_bytes(s, delta) {
                self.active = None;
                self.active_speculative_depth = 0;
                return CacheDeltaOutcome::InvalidateAndHide;
            }
        }

        // EditorAutoInsert handling (auto-closed brackets/quotes ahead of cursor).
        if source == EditSource::EditorAutoInsert {
            return self.handle_auto_insert(doc_after, delta, now_ms);
        }

        // Standard EditSource::User type-through against active suggestion patches.
        self.handle_standard_type_through(doc_after, delta, now_ms)
    }

    fn handle_auto_insert(
        &mut self,
        doc_after: &Document,
        delta: &AppliedDelta,
        now_ms: u64,
    ) -> CacheDeltaOutcome {
        let auto_text = delta.inserted_text.as_str();
        if auto_text.is_empty() || !delta.removed_text.is_empty() {
            self.active = None;
            self.active_speculative_depth = 0;
            return CacheDeltaOutcome::InvalidateAndHide;
        }

        let prev_depth = self.active_speculative_depth;
        self.active_speculative_depth = 0;
        let active = self.active.take().expect("active checked");
        let mut s = active.suggestion;
        let insert_pos = delta.byte_range.start;

        // Find patch at/covering `insert_pos` whose `new_text` aligns with `auto_text`.
        let mut matched_idx = None;
        for (idx, p) in s.patches.iter().enumerate() {
            if insert_pos >= p.byte_range.start
                && insert_pos <= p.byte_range.end
                && (p.new_text.ends_with(auto_text)
                    || find_matching_suffix_delimiter(&p.new_text, auto_text).is_some())
            {
                matched_idx = Some(idx);
                break;
            }
        }

        let Some(p_idx) = matched_idx else {
            return CacheDeltaOutcome::InvalidateAndHide;
        };

        let patch = &mut s.patches[p_idx];
        if patch.new_text.ends_with(auto_text) {
            if patch.old_text.is_empty() {
                let trimmed_len = patch.new_text.len() - auto_text.len();
                patch.new_text.truncate(trimmed_len);
                patch.word_segments = split_word_segments(&patch.new_text);
                // Keep patch anchored right before the auto-inserted closing delimiter.
                patch.byte_range = ByteRange::new(insert_pos, insert_pos);
            } else if insert_pos == patch.byte_range.end {
                let trimmed_len = patch.new_text.len() - auto_text.len();
                patch.new_text.truncate(trimmed_len);
                patch.word_segments = split_word_segments(&patch.new_text);
            } else if insert_pos == patch.byte_range.start {
                patch.byte_range = ByteRange::new(
                    insert_pos,
                    ByteOffset(patch.byte_range.end.0 + auto_text.len()),
                );
                patch.old_text = format!("{auto_text}{}", patch.old_text);
            } else {
                return CacheDeltaOutcome::InvalidateAndHide;
            }
        } else if let Some(delim_pos) = find_matching_suffix_delimiter(&patch.new_text, auto_text) {
            let _ = delim_pos;
            if patch.old_text.is_empty() {
                // Auto-inserted delimiter sits inside `new_text` (e.g. `a, b);` with auto_text `)`).
                // Update patch to replace the auto-inserted delimiter `[insert_pos, insert_pos + auto_text.len())`
                // with `new_text`.
                let after_auto = ByteOffset(insert_pos.0 + auto_text.len());
                patch.byte_range = ByteRange::new(insert_pos, after_auto);
                patch.old_text = auto_text.to_owned();
            } else if insert_pos == patch.byte_range.start {
                patch.byte_range = ByteRange::new(
                    insert_pos,
                    ByteOffset(patch.byte_range.end.0 + auto_text.len()),
                );
                patch.old_text = format!("{auto_text}{}", patch.old_text);
            } else {
                return CacheDeltaOutcome::InvalidateAndHide;
            }
        }

        // Shift subsequent patches by +auto_text.len().
        for p in s.patches.iter_mut().skip(p_idx + 1) {
            p.byte_range.start.0 += auto_text.len();
            p.byte_range.end.0 += auto_text.len();
        }

        // Remove empty no-op patches.
        s.patches
            .retain(|p| !p.old_text.is_empty() || !p.new_text.is_empty());

        if s.patches.is_empty() {
            let promoted = active.speculative_next.map(|b| *b);
            if let Some(ref p) = promoted {
                self.active = Some(ActiveSuggestion {
                    suggestion: p.clone(),
                    speculative_next: None,
                    shown: false,
                });
                self.active_speculative_depth = 1;
            }
            return CacheDeltaOutcome::ConsumedAll {
                promoted_speculative: promoted,
            };
        }

        s.base_version = doc_after.version;
        s.base_sha256 = doc_after.sha256;
        s.origin = SuggestionOrigin::TypeThrough;
        s.created_ts_ms = now_ms;
        s.cursor_target = s
            .patches
            .last()
            .map(|p| ByteOffset(p.byte_range.start.0 + p.new_text.len()));

        self.cache_hits += 1;
        self.active = Some(ActiveSuggestion {
            suggestion: s.clone(),
            speculative_next: active.speculative_next,
            shown: true,
        });
        self.active_speculative_depth = prev_depth;
        CacheDeltaOutcome::Advance(s)
    }

    fn handle_standard_type_through(
        &mut self,
        doc_after: &Document,
        delta: &AppliedDelta,
        now_ms: u64,
    ) -> CacheDeltaOutcome {
        let prev_depth = self.active_speculative_depth;
        self.active_speculative_depth = 0;
        let active = self.active.take().expect("active checked");
        let mut s = active.suggestion;
        let u_start = delta.byte_range.start;
        let u_end = delta.byte_range.end;
        let u_ins = delta.inserted_text.as_str();
        let u_rem = delta.removed_text.as_str();
        let len_delta: isize = u_ins.len() as isize - u_rem.len() as isize;

        // Locate the patch that this delta advances.
        let mut target_idx = None;
        for (idx, p) in s.patches.iter().enumerate() {
            if u_start >= p.byte_range.start && u_end <= p.byte_range.end {
                target_idx = Some(idx);
                break;
            }
        }

        let Some(p_idx) = target_idx else {
            return CacheDeltaOutcome::InvalidateAndHide;
        };

        let patch = &mut s.patches[p_idx];
        let rel_start = u_start.0 - patch.byte_range.start.0;
        let rel_end = u_end.0 - patch.byte_range.start.0;

        // Verify user's deletion matches the expected prefix of `patch.old_text`.
        if !u_rem.is_empty() {
            if rel_start != 0 || !patch.old_text.starts_with(u_rem) {
                return CacheDeltaOutcome::InvalidateAndHide;
            }
            patch.old_text = patch.old_text[u_rem.len()..].to_owned();
            // Since removed bytes were stripped from doc_after, patch.byte_range shrinks accordingly.
        } else if rel_start != 0 {
            // Insertion must occur at the start of the remaining patch (where cursor is typing).
            return CacheDeltaOutcome::InvalidateAndHide;
        }

        let _ = rel_end;

        // Verify user's insertion matches a strict prefix of `patch.new_text`.
        if !u_ins.is_empty() {
            if !patch.new_text.starts_with(u_ins) {
                return CacheDeltaOutcome::InvalidateAndHide;
            }
            patch.new_text = patch.new_text[u_ins.len()..].to_owned();
            patch.word_segments = split_word_segments(&patch.new_text);
        }

        let new_patch_start = ByteOffset(u_start.0 + u_ins.len());
        let new_patch_end = ByteOffset(new_patch_start.0 + patch.old_text.len());
        patch.byte_range = ByteRange::new(new_patch_start, new_patch_end);

        // Shift subsequent patches by `len_delta`.
        for p in s.patches.iter_mut().skip(p_idx + 1) {
            p.byte_range.start = shift_offset(p.byte_range.start, len_delta);
            p.byte_range.end = shift_offset(p.byte_range.end, len_delta);
        }

        s.patches
            .retain(|p| !p.old_text.is_empty() || !p.new_text.is_empty());

        if s.patches.is_empty() {
            let promoted = active.speculative_next.map(|b| *b);
            if let Some(ref p) = promoted {
                self.active = Some(ActiveSuggestion {
                    suggestion: p.clone(),
                    speculative_next: None,
                    shown: false,
                });
                self.active_speculative_depth = 1;
            }
            return CacheDeltaOutcome::ConsumedAll {
                promoted_speculative: promoted,
            };
        }

        s.base_version = doc_after.version;
        s.base_sha256 = doc_after.sha256;
        s.origin = SuggestionOrigin::TypeThrough;
        s.created_ts_ms = now_ms;
        if s.patches.len() == 1 && s.patches[0].old_text.is_empty() {
            s.kind = SuggestionKind::Completion;
            s.presentation = PresentationMode::GhostText;
        }
        s.cursor_target = s
            .patches
            .last()
            .map(|p| ByteOffset(p.byte_range.start.0 + p.new_text.len()));

        self.cache_hits += 1;
        self.active = Some(ActiveSuggestion {
            suggestion: s.clone(),
            speculative_next: active.speculative_next,
            shown: true,
        });
        self.active_speculative_depth = prev_depth;
        CacheDeltaOutcome::Advance(s)
    }
}

/// Replays unconflicted `deltas` onto `s`, failing closed (`None`) on any overlap conflict.
pub fn rebase_suggestion(
    mut s: Suggestion,
    deltas: &[AppliedDelta],
    current_doc: &Document,
) -> Option<Suggestion> {
    let doc_len = current_doc.len_bytes();
    for delta in deltas {
        let d_start = delta.byte_range.start.0;
        let d_end = delta.byte_range.end.0;
        let shift = delta.inserted_text.len() as isize - delta.removed_text.len() as isize;

        for patch in &mut s.patches {
            let p_start = patch.byte_range.start.0;
            let p_end = patch.byte_range.end.0;

            if d_start == d_end && d_start == p_start && p_start == p_end {
                // Pure insertion at the exact insertion point: only survive if user's typed
                // text is a strict prefix of the predicted insertion, advancing past it.
                if !delta.inserted_text.is_empty() && patch.new_text.starts_with(&delta.inserted_text)
                {
                    patch.new_text = patch.new_text[delta.inserted_text.len()..].to_owned();
                    patch.word_segments = split_word_segments(&patch.new_text);
                    patch.byte_range.start = shift_offset(patch.byte_range.start, shift);
                    patch.byte_range.end = shift_offset(patch.byte_range.end, shift);
                } else {
                    return None;
                }
            } else if d_end <= p_start {
                // Strictly before patch: shift patch offsets.
                patch.byte_range.start = shift_offset(patch.byte_range.start, shift);
                patch.byte_range.end = shift_offset(patch.byte_range.end, shift);
            } else if d_start >= p_end {
                // Strictly after patch: unaffected.
            } else {
                // Overlap conflict: fail closed!
                return None;
            }
        }
    }

    s.patches
        .retain(|p| !p.old_text.is_empty() || !p.new_text.is_empty());
    if s.patches.is_empty() {
        return None;
    }

    // Verify rebased patch ranges & `old_text` match `current_doc` verbatim.
    for patch in &s.patches {
        if patch.byte_range.end.0 > doc_len {
            return None;
        }
        let actual = current_doc.slice_bytes(patch.byte_range).ok()?;
        if actual != patch.old_text {
            return None;
        }
    }

    s.base_version = current_doc.version;
    s.base_sha256 = current_doc.sha256;
    s.cursor_target = s
        .patches
        .last()
        .map(|p| ByteOffset(p.byte_range.start.0 + p.new_text.len()));
    Some(s)
}

/// Applies `suggestion` patches to a cloned in-memory [`Document`] (used for depth-1 speculative follow-up).
pub fn apply_suggestion_to_doc_clone(doc: &Document, suggestion: &Suggestion) -> Option<Document> {
    if doc.uri != suggestion.uri || doc.sha256 != suggestion.base_sha256 {
        return None;
    }
    let mut cloned = doc.clone();
    // Apply patches from right to left so earlier byte ranges stay valid.
    let mut sorted = suggestion.patches.clone();
    sorted.sort_by_key(|a| std::cmp::Reverse(a.byte_range.start));
    for patch in &sorted {
        if patch.byte_range.start > patch.byte_range.end
            || patch.byte_range.end.0 > cloned.len_bytes()
        {
            return None;
        }
        let actual = cloned.slice_bytes(patch.byte_range).ok()?;
        if actual != patch.old_text {
            return None;
        }
        let start_char = cloned.rope.byte_to_char(patch.byte_range.start.0);
        let end_char = cloned.rope.byte_to_char(patch.byte_range.end.0);
        if start_char < end_char {
            cloned.rope.remove(start_char..end_char);
        }
        if !patch.new_text.is_empty() {
            cloned.rope.insert(start_char, &patch.new_text);
        }
    }
    cloned.version += 1;
    cloned.recompute_sha256();
    Some(cloned)
}

/// Returns `true` iff `new_s` covers strictly more edit distance (or higher `accept_prob` on tie).
pub fn should_replace(curr: &Suggestion, new_s: &Suggestion) -> bool {
    let curr_dist = total_edit_distance(curr);
    let new_dist = total_edit_distance(new_s);
    if new_dist != curr_dist {
        return new_dist > curr_dist;
    }
    let curr_p = curr.accept_prob.unwrap_or(0.0);
    let new_p = new_s.accept_prob.unwrap_or(0.0);
    new_p > curr_p
}

fn total_edit_distance(s: &Suggestion) -> usize {
    s.patches
        .iter()
        .map(|p| p.old_text.len() + p.new_text.len())
        .sum()
}

fn suggestion_span_bounds(s: &Suggestion) -> Option<(ByteOffset, ByteOffset)> {
    let first = s.patches.first()?;
    let mut min_s = first.byte_range.start;
    let mut max_e = first.byte_range.end;
    for p in &s.patches[1..] {
        min_s = min_s.min(p.byte_range.start);
        max_e = max_e.max(p.byte_range.end);
    }
    Some((min_s, max_e))
}

fn delta_deletes_preserved_bytes(s: &Suggestion, delta: &AppliedDelta) -> bool {
    let d_start = delta.byte_range.start;
    let d_end = delta.byte_range.end;
    // Any byte inside [S.start..S.end] that does NOT fall inside a patch's deleted `old_text`
    // is a preserved byte `P_S`!
    // Furthermore, even inside a patch, if `patch.old_text` is empty or delta goes beyond
    // `patch.byte_range`, it deletes preserved bytes.
    for patch in &s.patches {
        if d_start >= patch.byte_range.start && d_end <= patch.byte_range.end {
            // Only allowed if patch actually deletes those bytes (non-empty old_text) and
            // delta starts at patch start (or matches old_text).
            if patch.old_text.is_empty() {
                return true;
            }
            return false;
        }
    }
    true
}

fn find_matching_suffix_delimiter(pred: &str, auto_text: &str) -> Option<usize> {
    if auto_text.len() != 1 {
        return pred.rfind(auto_text);
    }
    let ch = auto_text.chars().next()?;
    let open = match ch {
        ')' => Some('('),
        ']' => Some('['),
        '}' => Some('{'),
        _ => None,
    };
    if let Some(open_ch) = open {
        let mut depth = 0i32;
        for (idx, c) in pred.char_indices() {
            if c == open_ch {
                depth += 1;
            } else if c == ch {
                if depth == 0 {
                    return Some(idx);
                }
                depth -= 1;
            }
        }
        None
    } else {
        pred.find(auto_text)
    }
}

fn shift_offset(off: ByteOffset, delta: isize) -> ByteOffset {
    if delta >= 0 {
        ByteOffset(off.0.saturating_add(delta as usize))
    } else {
        ByteOffset(off.0.saturating_sub((-delta) as usize))
    }
}

pub(crate) fn hash_patch_pair(old_text: &str, new_text: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    old_text.hash(&mut hasher);
    new_text.hash(&mut hasher);
    hasher.finish()
}

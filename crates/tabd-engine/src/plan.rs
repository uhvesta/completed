//! Algorithm 8: Multi-site propagation planner (4 cheap rules + fallback, < 5 ms, max 8 sites),
//! nearest-first `PlanQueue`, unopened disk SHA-256 verification, content-anchored re-anchoring,
//! step invalidation, whole-plan rebuild triggers, and two-step / bulk preview accept.

use std::collections::HashSet;

use tabd_core::{
    AppliedDelta, ByteOffset, ByteRange, ContentAnchor, DiagnosticSeverity, Document, DocumentUri,
    EditEvent, IgnorePolicy, LineRange, Plan, PlanId, PlanStep, PresentationMode, StepStatus,
    Suggestion, SuggestionKind, SuggestionOrigin,
};
use thiserror::Error;

use crate::context::{extract_non_keyword_identifiers, tokenize_code, Bm25Index};
use crate::prompt::{build_content_anchor, line_range_to_byte_range};
use crate::scope::ScopeResolver;
use crate::session::{uri_to_path, DocumentStore, SessionState};

/// Propagation rule that discovered a candidate edit site.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SiteRule {
    RenamedIdentifier { old_name: String, new_name: String },
    ChangedSignature { symbol: String },
    TokenReplacement { old_token: String, new_token: String },
    CausedDiagnostic { message: String },
    SharedIdentifierFallback,
}

/// Candidate site emitted by [`PropagationPlanner::generate_sites`].
#[derive(Debug, Clone)]
pub struct CandidateSite {
    pub uri: DocumentUri,
    pub line_range: LineRange,
    pub byte_range: ByteRange,
    pub rule: SiteRule,
    pub score: f32,
    pub anchor: ContentAnchor,
    pub unopened_file_hash: Option<[u8; 32]>,
}

/// Result of applying a document delta to [`PlanQueue`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanDeltaEffect {
    Unchanged,
    Updated { invalidated_steps: usize },
    RebuildRequested,
}

/// Result of recording a rejection on the active plan step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanRejectOutcome {
    AdvancedToNext,
    Exhausted,
    RebuildRequested,
}

/// Errors verifying an unopened cross-file plan step on disk.
#[derive(Debug, Error)]
pub enum PlanVerifyError {
    #[error("step {step_index} in {uri} has no unopened file hash")]
    MissingHash { step_index: usize, uri: DocumentUri },

    #[error("unopened file {uri} changed on disk (SHA-256 mismatch)")]
    HashMismatch { uri: DocumentUri },

    #[error("unopened file {uri} could not be read or is ignored: {reason}")]
    ReadFailed { uri: DocumentUri, reason: String },
}

/// Errors executing bulk plan acceptance.
#[derive(Debug, Error)]
pub enum BulkAcceptError {
    #[error("no active plan")]
    NoActivePlan,

    #[error("bulk plan accept requires presenting every remaining step preview and safety flags first")]
    PreviewNotPresented,
}

/// Diff & safety preview of a single remaining plan step required prior to `AcceptPlan`.
#[derive(Debug, Clone)]
pub struct StepPreview {
    pub step_index: usize,
    pub uri: DocumentUri,
    pub is_unopened: bool,
    pub old_text: String,
    pub new_text: String,
    pub safety_flags: Vec<tabd_core::SafetyFlag>,
}

/// Complete preview bundle for remaining steps in a [`Plan`].
#[derive(Debug, Clone)]
pub struct BulkPlanPreview {
    pub plan_id: PlanId,
    pub steps: Vec<StepPreview>,
}

/// Generates up to `max_sites` propagation candidate sites in `< 5 ms` using 4 rules + fallback.
#[derive(Debug, Default, Clone, Copy)]
pub struct PropagationPlanner;

impl PropagationPlanner {
    pub const fn new() -> Self {
        Self
    }

    /// Generates ranked, deduplicated candidate sites from `origin_event`.
    #[allow(clippy::too_many_arguments)]
    pub fn generate_sites(
        &self,
        origin_event: &EditEvent,
        session: &SessionState,
        scope: &dyn ScopeResolver,
        workspace_index: Option<&Bm25Index>,
        ignore: &IgnorePolicy,
        max_sites: usize,
    ) -> Vec<CandidateSite> {
        if max_sites == 0 {
            return Vec::new();
        }
        if is_uri_ignored(&origin_event.uri, ignore) {
            return Vec::new();
        }

        // Gather searchable documents: open docs + recent unopened files + workspace BM25 hits.
        let mut searchable_docs: Vec<(Document, Option<[u8; 32]>)> = Vec::new();
        let mut seen_uris: HashSet<DocumentUri> = HashSet::new();

        if let Some(orig_doc) = session.get(&origin_event.uri) {
            if is_open_doc_ignored(orig_doc, ignore) {
                return Vec::new();
            }
            searchable_docs.push((orig_doc.clone(), None));
            seen_uris.insert(origin_event.uri.clone());
        }

        for recent_uri in session.recent_files() {
            if !seen_uris.insert(recent_uri.clone()) {
                continue;
            }
            if let Some(d) = session.get(&recent_uri) {
                if !is_open_doc_ignored(d, ignore) {
                    searchable_docs.push((d.clone(), None));
                }
            } else if let Ok(snap) = session.read_unopened_uri(&recent_uri, ignore) {
                let doc = Document::new(snap.uri.clone(), Some(snap.path), "", 0, &snap.text);
                searchable_docs.push((doc, Some(snap.sha256)));
            }
        }

        if let Some(ws) = workspace_index {
            let query_ids = extract_non_keyword_identifiers(&origin_event.before_text);
            if !query_ids.is_empty() {
                let hits = ws.chunks_for_identifiers(&query_ids, 8, Some(&origin_event.uri));
                for hit in hits {
                    if !seen_uris.insert(hit.uri.clone()) {
                        continue;
                    }
                    if let Some(d) = session.get(&hit.uri) {
                        if !is_open_doc_ignored(d, ignore) {
                            searchable_docs.push((d.clone(), None));
                        }
                    } else if let Ok(snap) = session.read_unopened_uri(&hit.uri, ignore) {
                        let doc =
                            Document::new(snap.uri.clone(), Some(snap.path), "", 0, &snap.text);
                        searchable_docs.push((doc, Some(snap.sha256)));
                    }
                }
            }
        }

        let mut candidates: Vec<CandidateSite> = Vec::new();

        // Rule 1: Renamed identifier (`old_id -> new_id`)
        if let Some((old_id, new_id)) =
            detect_renamed_identifier(&origin_event.before_text, &origin_event.after_text)
        {
            for (doc, unopened_hash) in &searchable_docs {
                collect_identifier_sites(
                    doc,
                    *unopened_hash,
                    &old_id,
                    origin_event,
                    SiteRule::RenamedIdentifier {
                        old_name: old_id.clone(),
                        new_name: new_id.clone(),
                    },
                    100.0,
                    &mut candidates,
                );
            }
        }

        // Rule 2: Changed function/method signature header (`ScopeResolver`)
        if let Some(orig_doc) = session.get(&origin_event.uri) {
            if let Some(symbol) =
                scope.detect_function_header_edit(orig_doc, origin_event.line_span)
            {
                for (doc, unopened_hash) in &searchable_docs {
                    collect_call_sites(
                        doc,
                        *unopened_hash,
                        &symbol,
                        origin_event,
                        SiteRule::ChangedSignature {
                            symbol: symbol.clone(),
                        },
                        90.0,
                        &mut candidates,
                    );
                }
            }
        }

        // Rule 3: Token-level replacement (including deletions where `T_new == ""`)
        if let Some((t_old, t_new, surrounding_tokens)) =
            extract_token_replacement(&origin_event.before_text, &origin_event.after_text)
        {
            for (doc, unopened_hash) in &searchable_docs {
                collect_token_replacement_sites(
                    doc,
                    *unopened_hash,
                    &t_old,
                    &t_new,
                    &surrounding_tokens,
                    origin_event,
                    80.0,
                    &mut candidates,
                );
            }
        }

        // Rule 4: Caused diagnostics on other lines/files
        for diag in session.all_diagnostics() {
            if !matches!(
                diag.severity,
                DiagnosticSeverity::Error | DiagnosticSeverity::Warning
            ) {
                continue;
            }
            if diag.uri == origin_event.uri
                && lines_overlap(diag.line_range, origin_event.line_span)
            {
                continue;
            }
            if let Some((doc, unopened_hash)) =
                searchable_docs.iter().find(|(d, _)| d.uri == diag.uri)
            {
                let lr = clamp_line_range(doc, diag.line_range);
                if !lr.is_empty() {
                    candidates.push(make_candidate_site(
                        doc,
                        *unopened_hash,
                        lr,
                        SiteRule::CausedDiagnostic {
                            message: diag.message.clone(),
                        },
                        85.0,
                    ));
                }
            }
        }

        // Fallback: lines sharing rare identifiers with the closed edit
        let mut origin_ids = extract_non_keyword_identifiers(&origin_event.before_text);
        for id in extract_non_keyword_identifiers(&origin_event.after_text) {
            if !origin_ids.contains(&id) {
                origin_ids.push(id);
            }
        }
        if candidates.len() < max_sites && !origin_ids.is_empty() {
            for (doc, unopened_hash) in &searchable_docs {
                collect_shared_identifier_fallback(
                    doc,
                    *unopened_hash,
                    &origin_ids,
                    origin_event,
                    &mut candidates,
                );
            }
        }

        // Deduplicate overlapping sites on the same URI, keeping highest score.
        candidates.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.uri.cmp(&b.uri))
                .then_with(|| a.line_range.start_line.cmp(&b.line_range.start_line))
        });

        let mut deduped: Vec<CandidateSite> = Vec::new();
        for site in candidates {
            let overlaps = deduped.iter().any(|existing| {
                existing.uri == site.uri && lines_overlap(existing.line_range, site.line_range)
            });
            if !overlaps {
                deduped.push(site);
                if deduped.len() >= max_sites {
                    break;
                }
            }
        }
        deduped
    }
}

/// Active propagation plan queue with content re-anchoring, invalidation, and bulk-preview gating.
pub struct PlanQueue {
    next_plan_id: u64,
    active_plan: Option<Plan>,
    origin_uri: Option<DocumentUri>,
    origin_line_span: Option<LineRange>,
    bulk_preview_presented: bool,
}

impl Default for PlanQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl PlanQueue {
    pub fn new() -> Self {
        Self {
            next_plan_id: 1,
            active_plan: None,
            origin_uri: None,
            origin_line_span: None,
            bulk_preview_presented: false,
        }
    }

    pub fn active_plan(&self) -> Option<&Plan> {
        self.active_plan.as_ref()
    }

    pub fn active_step(&self) -> Option<&PlanStep> {
        let plan = self.active_plan.as_ref()?;
        plan.steps.get(plan.cursor_idx).filter(|s| {
            matches!(s.status, StepStatus::Active | StepStatus::Pending)
        })
    }

    pub fn clear(&mut self) {
        self.active_plan = None;
        self.origin_uri = None;
        self.origin_line_span = None;
        self.bulk_preview_presented = false;
    }

    /// Builds and activates a nearest-first [`Plan`] from candidate sites and model suggestions.
    ///
    /// Ordering: same file (by cursor distance) -> other open files -> unopened disk files.
    #[allow(clippy::too_many_arguments)]
    pub fn build_from_suggestions(
        &mut self,
        origin_event: &EditEvent,
        sites: &[CandidateSite],
        mut suggestions: Vec<Suggestion>,
        session: &SessionState,
        active_uri: &DocumentUri,
        cursor_line: u32,
        now_ms: u64,
    ) -> Option<Plan> {
        suggestions.retain(|s| !s.patches.is_empty());
        if suggestions.is_empty() {
            return None;
        }

        let plan_id = PlanId(self.next_plan_id);
        self.next_plan_id += 1;

        let mut raw_steps: Vec<(u8, u32, PlanStep)> = Vec::new();
        for mut s in suggestions {
            // Match back to corresponding CandidateSite by URI + strict interior byte range first,
            // falling back to inclusive end boundary only for EOF insertions.
            let matched_site = sites
                .iter()
                .find(|site| {
                    site.uri == s.uri
                        && s.patches.first().is_some_and(|p| {
                            p.byte_range.start >= site.byte_range.start
                                && p.byte_range.start < site.byte_range.end
                        })
                })
                .or_else(|| {
                    sites.iter().find(|site| {
                        site.uri == s.uri
                            && s.patches.first().is_some_and(|p| {
                                p.byte_range.start >= site.byte_range.start
                                    && p.byte_range.start <= site.byte_range.end
                            })
                    })
                });

            let (anchor, unopened_hash, site_line) = if let Some(site) = matched_site {
                (
                    site.anchor.clone(),
                    site.unopened_file_hash,
                    site.line_range.start_line,
                )
            } else if let Some(doc) = session.get(&s.uri) {
                let first_byte = s
                    .patches
                    .first()
                    .map(|p| p.byte_range.start.0.min(doc.len_bytes()))
                    .unwrap_or(0);
                let line = doc.rope.byte_to_line(first_byte) as u32;
                let end_line = (line + 1).min(doc.len_lines() as u32);
                (
                    build_content_anchor(doc, LineRange::new(line, end_line)),
                    None,
                    line,
                )
            } else {
                continue;
            };

            let tier_rank = if &s.uri == active_uri {
                0
            } else if session.get(&s.uri).is_some() {
                1
            } else {
                2
            };
            let dist = if tier_rank == 0 {
                site_line.abs_diff(cursor_line)
            } else {
                site_line
            };

            s.origin = SuggestionOrigin::PlanStep;
            if tier_rank != 0 || dist > 15 {
                s.kind = SuggestionKind::Jump;
                s.presentation = PresentationMode::Jump;
            }

            raw_steps.push((
                tier_rank,
                dist,
                PlanStep {
                    step_index: 0,
                    uri: s.uri.clone(),
                    anchor,
                    unopened_file_hash: unopened_hash,
                    suggestion: s,
                    status: StepStatus::Pending,
                },
            ));
        }

        if raw_steps.is_empty() {
            return None;
        }

        raw_steps.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.uri.cmp(&b.2.uri))
        });

        let total = raw_steps.len();
        let mut steps = Vec::with_capacity(total);
        for (idx, (_, _, mut step)) in raw_steps.into_iter().enumerate() {
            step.step_index = idx;
            step.status = if idx == 0 {
                StepStatus::Active
            } else {
                StepStatus::Pending
            };
            step.suggestion.plan_ref = Some((plan_id, idx, total));
            steps.push(step);
        }

        let plan = Plan {
            id: plan_id,
            origin_event_id: origin_event.id,
            steps,
            cursor_idx: 0,
            consecutive_rejects: 0,
            created_ts_ms: now_ms,
        };
        self.active_plan = Some(plan.clone());
        self.origin_uri = Some(origin_event.uri.clone());
        self.origin_line_span = Some(origin_event.line_span);
        self.bulk_preview_presented = false;
        Some(plan)
    }

    /// Re-anchors or invalidates steps in `uri` upon a document delta, and triggers
    /// whole-plan rebuild if the user edited inside the `origin_event` region.
    pub fn on_document_delta(
        &mut self,
        uri: &DocumentUri,
        doc_after: &Document,
        delta: &AppliedDelta,
        search_radius: u32,
    ) -> PlanDeltaEffect {
        let Some(plan) = &mut self.active_plan else {
            return PlanDeltaEffect::Unchanged;
        };

        // Whole-plan rebuild trigger 1: user edited lines inside the origin_event_id region.
        if self.origin_uri.as_ref() == Some(uri) {
            if let Some(orig_span) = self.origin_line_span {
                if lines_overlap(delta.old_line_range, orig_span) {
                    self.clear();
                    return PlanDeltaEffect::RebuildRequested;
                }
                // Shift origin_line_span if delta occurred strictly above it.
                if delta.old_line_range.end_line_excl <= orig_span.start_line {
                    let shift = delta.new_line_range.len() as isize
                        - delta.old_line_range.len() as isize;
                    let new_start = (orig_span.start_line as isize + shift).max(0) as u32;
                    let new_end = (orig_span.end_line_excl as isize + shift).max(1) as u32;
                    self.origin_line_span = Some(LineRange::new(new_start, new_end));
                }
            }
        }

        let mut invalidated = 0usize;
        let mut any_changed = false;

        for step in &mut plan.steps {
            if &step.uri != uri
                || !matches!(step.status, StepStatus::Pending | StepStatus::Active)
            {
                continue;
            }
            any_changed = true;
            let step_len = (step.anchor.target_lines.len() as u32).max(1);
            let old_step_lines = LineRange::new(
                step.anchor.approx_line,
                step.anchor.approx_line + step_len,
            );

            // Check if delta touched any line of target_lines directly.
            let touched_target = lines_overlap(delta.old_line_range, old_step_lines);

            // Re-anchor by searching `ContentAnchor` within `±search_radius` lines, then full file.
            if touched_target {
                step.status = StepStatus::Invalidated;
                invalidated += 1;
                continue;
            }

            if let Some(new_start_line) = reanchor_content(doc_after, &step.anchor, search_radius) {
                let new_end_line =
                    (new_start_line + step_len).min(doc_after.len_lines() as u32);
                let span_bytes = line_range_to_byte_range(
                    doc_after,
                    LineRange::new(new_start_line, new_end_line),
                );
                let byte_shift =
                    delta.inserted_text.len() as isize - delta.removed_text.len() as isize;

                let mut valid = true;
                for patch in &mut step.suggestion.patches {
                    let candidate_range = if delta.byte_range.end <= patch.byte_range.start {
                        ByteRange::new(
                            shift_offset(patch.byte_range.start, byte_shift),
                            shift_offset(patch.byte_range.end, byte_shift),
                        )
                    } else if delta.byte_range.start >= patch.byte_range.end {
                        patch.byte_range
                    } else {
                        valid = false;
                        break;
                    };

                    if span_bytes.contains_range(&candidate_range)
                        && doc_after
                            .slice_bytes(candidate_range)
                            .is_ok_and(|slice| slice == patch.old_text)
                    {
                        patch.byte_range = candidate_range;
                    } else if !patch.old_text.is_empty() {
                        let span_slice = doc_after.slice_bytes(span_bytes).unwrap_or_default();
                        if let Some(rel) = span_slice.find(&patch.old_text) {
                            let new_s = ByteOffset(span_bytes.start.0 + rel);
                            let new_e = ByteOffset(new_s.0 + patch.old_text.len());
                            patch.byte_range = ByteRange::new(new_s, new_e);
                        } else {
                            valid = false;
                            break;
                        }
                    } else {
                        valid = false;
                        break;
                    }
                }

                if valid {
                    step.anchor.approx_line = new_start_line;
                    step.suggestion.base_version = doc_after.version;
                    step.suggestion.base_sha256 = doc_after.sha256;
                    step.suggestion.cursor_target = step
                        .suggestion
                        .patches
                        .last()
                        .map(|p| ByteOffset(p.byte_range.start.0 + p.new_text.len()));
                } else {
                    step.status = StepStatus::Invalidated;
                    invalidated += 1;
                }
            } else {
                step.status = StepStatus::Invalidated;
                invalidated += 1;
            }
        }

        // Invalidate bulk preview whenever the plan mutates.
        if any_changed {
            self.bulk_preview_presented = false;
        }

        // Advance cursor_idx if the active step was invalidated.
        advance_cursor_to_next_valid(plan);

        if invalidated > 0 {
            PlanDeltaEffect::Updated {
                invalidated_steps: invalidated,
            }
        } else {
            PlanDeltaEffect::Unchanged
        }
    }

    /// Re-reads an unopened target file from disk and verifies its SHA-256 matches
    /// `step.unopened_file_hash` before rendering or applying.
    pub fn verify_unopened_step(
        &mut self,
        step_index: usize,
        session: &SessionState,
        ignore: &IgnorePolicy,
    ) -> Result<String, PlanVerifyError> {
        let Some(plan) = &mut self.active_plan else {
            return Err(PlanVerifyError::ReadFailed {
                uri: DocumentUri::from(""),
                reason: "no active plan".to_owned(),
            });
        };
        let (step_uri, expected) = {
            let step = plan.steps.get(step_index).ok_or_else(|| PlanVerifyError::ReadFailed {
                uri: DocumentUri::from(""),
                reason: format!("invalid step index {step_index}"),
            })?;
            let expected = step.unopened_file_hash.ok_or_else(|| PlanVerifyError::MissingHash {
                step_index,
                uri: step.uri.clone(),
            })?;
            (step.uri.clone(), expected)
        };
        match session.read_unopened_uri(&step_uri, ignore) {
            Ok(snap) => {
                if snap.sha256 != expected {
                    if let Some(step) = plan.steps.get_mut(step_index) {
                        step.status = StepStatus::Invalidated;
                    }
                    advance_cursor_to_next_valid(plan);
                    Err(PlanVerifyError::HashMismatch { uri: step_uri })
                } else {
                    Ok(snap.text)
                }
            }
            Err(e) => {
                if let Some(step) = plan.steps.get_mut(step_index) {
                    step.status = StepStatus::Invalidated;
                }
                advance_cursor_to_next_valid(plan);
                Err(PlanVerifyError::ReadFailed {
                    uri: step_uri,
                    reason: e.to_string(),
                })
            }
        }
    }

    /// Records acceptance of the active step, resets `consecutive_rejects`, and advances.
    pub fn record_step_accept(&mut self) -> Option<usize> {
        let plan = self.active_plan.as_mut()?;
        let idx = plan.cursor_idx;
        if let Some(step) = plan.steps.get_mut(idx) {
            step.status = StepStatus::Accepted;
        }
        plan.consecutive_rejects = 0;
        self.bulk_preview_presented = false;
        advance_cursor_to_next_valid(plan)
    }

    /// Records rejection of the active step; triggers whole-plan rebuild when
    /// `consecutive_rejects >= consecutive_rejects_limit` (default 2).
    pub fn record_step_reject(&mut self, consecutive_rejects_limit: u8) -> PlanRejectOutcome {
        let Some(plan) = self.active_plan.as_mut() else {
            return PlanRejectOutcome::Exhausted;
        };
        let idx = plan.cursor_idx;
        if let Some(step) = plan.steps.get_mut(idx) {
            step.status = StepStatus::Rejected;
        }
        plan.consecutive_rejects = plan.consecutive_rejects.saturating_add(1);
        self.bulk_preview_presented = false;

        if plan.consecutive_rejects >= consecutive_rejects_limit.max(1) {
            self.clear();
            return PlanRejectOutcome::RebuildRequested;
        }

        if advance_cursor_to_next_valid(plan).is_some() {
            PlanRejectOutcome::AdvancedToNext
        } else {
            self.clear();
            PlanRejectOutcome::Exhausted
        }
    }

    /// Builds and marks as presented the diff + [`SafetyFlag`] preview for all remaining steps.
    /// Drops any unopened steps whose disk SHA-256 fails verification.
    pub fn prepare_bulk_accept(
        &mut self,
        session: &SessionState,
        ignore: &IgnorePolicy,
    ) -> Result<BulkPlanPreview, BulkAcceptError> {
        // First verify all unopened steps so mismatched disk files are invalidated before preview.
        let indices_to_verify: Vec<usize> = self
            .active_plan
            .as_ref()
            .ok_or(BulkAcceptError::NoActivePlan)?
            .steps
            .iter()
            .filter(|s| {
                matches!(s.status, StepStatus::Active | StepStatus::Pending)
                    && s.unopened_file_hash.is_some()
                    && session.get(&s.uri).is_none()
            })
            .map(|s| s.step_index)
            .collect();

        for idx in indices_to_verify {
            let _ = self.verify_unopened_step(idx, session, ignore);
        }

        let plan = self
            .active_plan
            .as_ref()
            .ok_or(BulkAcceptError::NoActivePlan)?;

        let previews = plan
            .steps
            .iter()
            .filter(|s| matches!(s.status, StepStatus::Active | StepStatus::Pending))
            .map(|s| {
                let old_text = s
                    .suggestion
                    .patches
                    .iter()
                    .map(|p| p.old_text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                let new_text = s
                    .suggestion
                    .patches
                    .iter()
                    .map(|p| p.new_text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                StepPreview {
                    step_index: s.step_index,
                    uri: s.uri.clone(),
                    is_unopened: s.unopened_file_hash.is_some() && session.get(&s.uri).is_none(),
                    old_text,
                    new_text,
                    safety_flags: s.suggestion.safety_flags.clone(),
                }
            })
            .collect();

        self.bulk_preview_presented = true;
        Ok(BulkPlanPreview {
            plan_id: plan.id,
            steps: previews,
        })
    }

    /// Returns all remaining valid steps for bulk application ONLY if `prepare_bulk_accept`
    /// was already called after the last plan mutation.
    pub fn execute_bulk_accept(&mut self) -> Result<Vec<PlanStep>, BulkAcceptError> {
        if !self.bulk_preview_presented {
            return Err(BulkAcceptError::PreviewNotPresented);
        }
        let plan = self
            .active_plan
            .take()
            .ok_or(BulkAcceptError::NoActivePlan)?;
        self.origin_uri = None;
        self.origin_line_span = None;
        self.bulk_preview_presented = false;
        Ok(plan
            .steps
            .into_iter()
            .filter(|s| matches!(s.status, StepStatus::Active | StepStatus::Pending))
            .collect())
    }
}

/// Searches `doc` for `anchor` within `±search_radius` of `anchor.approx_line`,
/// falling back to a full-file unique search if not found locally.
pub fn reanchor_content(
    doc: &Document,
    anchor: &ContentAnchor,
    search_radius: u32,
) -> Option<u32> {
    if anchor.target_lines.is_empty() {
        return Some(anchor.approx_line.min(doc.len_lines().saturating_sub(1) as u32));
    }
    let total = doc.len_lines();
    let target_len = anchor.target_lines.len();
    if total < target_len {
        return None;
    }

    let doc_lines: Vec<String> = (0..total as u32)
        .filter_map(|l| doc.line_text(l))
        .map(|s| s.trim_end_matches(['\r', '\n']).to_owned())
        .collect();

    let min_local = anchor.approx_line.saturating_sub(search_radius) as usize;
    let max_local = ((anchor.approx_line + search_radius) as usize).min(total - target_len);

    // 1. Search within ±search_radius with full context_before + target_lines + context_after.
    let local_full = find_anchor_matches(&doc_lines, anchor, min_local, max_local, true);
    if local_full.len() == 1 {
        return Some(local_full[0] as u32);
    }

    // 2. Search within ±search_radius matching target_lines uniquely.
    let local_target = find_anchor_matches(&doc_lines, anchor, min_local, max_local, false);
    if local_target.len() == 1 {
        return Some(local_target[0] as u32);
    }

    // 3. Full file search with context, then target-only unique match.
    let global_full = find_anchor_matches(&doc_lines, anchor, 0, total - target_len, true);
    if global_full.len() == 1 {
        return Some(global_full[0] as u32);
    }

    let global_target = find_anchor_matches(&doc_lines, anchor, 0, total - target_len, false);
    if global_target.len() == 1 {
        return Some(global_target[0] as u32);
    }

    // If multiple exact full-context matches exist locally, pick the closest to approx_line.
    if !local_full.is_empty() {
        return local_full
            .into_iter()
            .min_by_key(|&i| (i as u32).abs_diff(anchor.approx_line))
            .map(|i| i as u32);
    }

    None
}

fn find_anchor_matches(
    doc_lines: &[String],
    anchor: &ContentAnchor,
    start_idx: usize,
    end_idx_incl: usize,
    require_context: bool,
) -> Vec<usize> {
    let mut matches = Vec::new();
    let tlen = anchor.target_lines.len();
    if start_idx > end_idx_incl || end_idx_incl + tlen > doc_lines.len() {
        return matches;
    }
    for i in start_idx..=end_idx_incl {
        if doc_lines[i..i + tlen] != anchor.target_lines[..] {
            continue;
        }
        if require_context {
            let cb_len = anchor.context_before.len();
            if cb_len > 0 && i >= cb_len && doc_lines[i - cb_len..i] != anchor.context_before[..] {
                continue;
            }
            if cb_len > i {
                continue;
            }
            let ca_len = anchor.context_after.len();
            if ca_len > 0
                && (i + tlen + ca_len > doc_lines.len()
                    || doc_lines[i + tlen..i + tlen + ca_len] != anchor.context_after[..])
            {
                continue;
            }
        }
        matches.push(i);
    }
    matches
}

fn advance_cursor_to_next_valid(plan: &mut Plan) -> Option<usize> {
    if let Some(pos) = plan
        .steps
        .iter()
        .position(|s| matches!(s.status, StepStatus::Active | StepStatus::Pending))
    {
        plan.cursor_idx = pos;
        plan.steps[pos].status = StepStatus::Active;
        Some(pos)
    } else {
        plan.cursor_idx = plan.steps.len();
        None
    }
}

fn detect_renamed_identifier(before: &str, after: &str) -> Option<(String, String)> {
    let b_ids = extract_non_keyword_identifiers(before);
    let a_ids = extract_non_keyword_identifiers(after);
    let b_set: HashSet<&String> = b_ids.iter().collect();
    let a_set: HashSet<&String> = a_ids.iter().collect();

    let removed: Vec<&String> = b_ids.iter().filter(|id| !a_set.contains(id)).collect();
    let added: Vec<&String> = a_ids.iter().filter(|id| !b_set.contains(id)).collect();

    if removed.len() == 1 && added.len() == 1 && removed[0] != added[0] {
        Some((removed[0].clone(), added[0].clone()))
    } else {
        None
    }
}

/// Extracts minimal token-level replacement `T_old -> T_new` (allowing `T_new == ""` for deletions)
/// plus surrounding context tokens from the edited line.
fn extract_token_replacement(before: &str, after: &str) -> Option<(String, String, Vec<String>)> {
    let b_tokens = tokenize_all_non_ws(before);
    let a_tokens = tokenize_all_non_ws(after);
    if b_tokens.is_empty() || b_tokens == a_tokens {
        return None;
    }

    let mut prefix = 0usize;
    while prefix < b_tokens.len() && prefix < a_tokens.len() && b_tokens[prefix] == a_tokens[prefix] {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix + prefix < b_tokens.len()
        && suffix + prefix < a_tokens.len()
        && b_tokens[b_tokens.len() - 1 - suffix] == a_tokens[a_tokens.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let b_mid = &b_tokens[prefix..b_tokens.len() - suffix];
    let a_mid = &a_tokens[prefix..a_tokens.len() - suffix];
    if b_mid.is_empty() || b_mid.len() > 3 || a_mid.len() > 3 {
        return None;
    }
    let t_old = b_mid.join(" ");
    let t_new = a_mid.join(" ");
    if t_old.len() < 2 {
        return None;
    }

    let mut surrounding = Vec::new();
    for tok in b_tokens[..prefix].iter().chain(b_tokens[b_tokens.len() - suffix..].iter()) {
        if tok.chars().any(|c| c.is_ascii_alphanumeric() || c == '_') && tok != &t_old {
            surrounding.push(tok.clone());
        }
    }
    Some((t_old, t_new, surrounding))
}

fn tokenize_all_non_ws(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
        } else if ch.is_ascii_alphanumeric() || ch == '_' {
            cur.push(ch);
        } else {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            out.push(ch.to_string());
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn collect_identifier_sites(
    doc: &Document,
    unopened_hash: Option<[u8; 32]>,
    ident: &str,
    origin: &EditEvent,
    rule: SiteRule,
    base_score: f32,
    out: &mut Vec<CandidateSite>,
) {
    let total = doc.len_lines() as u32;
    for l in 0..total {
        if doc.uri == origin.uri && origin.line_span.contains_line(l) {
            continue;
        }
        let Some(line) = doc.line_text(l) else {
            continue;
        };
        if contains_word(&line, ident) {
            let lr = LineRange::new(l, (l + 1).min(total));
            let dist = if doc.uri == origin.uri {
                l.abs_diff(origin.line_span.start_line) as f32
            } else {
                50.0
            };
            out.push(make_candidate_site(
                doc,
                unopened_hash,
                lr,
                rule.clone(),
                base_score - dist * 0.1,
            ));
        }
    }
}

fn collect_call_sites(
    doc: &Document,
    unopened_hash: Option<[u8; 32]>,
    symbol: &str,
    origin: &EditEvent,
    rule: SiteRule,
    base_score: f32,
    out: &mut Vec<CandidateSite>,
) {
    let total = doc.len_lines() as u32;
    for l in 0..total {
        if doc.uri == origin.uri && origin.line_span.contains_line(l) {
            continue;
        }
        let Some(line) = doc.line_text(l) else {
            continue;
        };
        if contains_call(&line, symbol) {
            let lr = LineRange::new(l, (l + 1).min(total));
            let dist = if doc.uri == origin.uri {
                l.abs_diff(origin.line_span.start_line) as f32
            } else {
                50.0
            };
            out.push(make_candidate_site(
                doc,
                unopened_hash,
                lr,
                rule.clone(),
                base_score - dist * 0.1,
            ));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_token_replacement_sites(
    doc: &Document,
    unopened_hash: Option<[u8; 32]>,
    t_old: &str,
    t_new: &str,
    surrounding: &[String],
    origin: &EditEvent,
    base_score: f32,
    out: &mut Vec<CandidateSite>,
) {
    let total = doc.len_lines() as u32;
    for l in 0..total {
        if doc.uri == origin.uri && origin.line_span.contains_line(l) {
            continue;
        }
        let Some(line) = doc.line_text(l) else {
            continue;
        };
        if !line.contains(t_old) {
            continue;
        }
        let line_tokens: HashSet<String> = tokenize_code(&line).into_iter().collect();
        let shared = surrounding
            .iter()
            .filter(|t| line_tokens.contains(*t))
            .count();
        if surrounding.is_empty() || shared >= 1 {
            let lr = LineRange::new(l, (l + 1).min(total));
            out.push(make_candidate_site(
                doc,
                unopened_hash,
                lr,
                SiteRule::TokenReplacement {
                    old_token: t_old.to_owned(),
                    new_token: t_new.to_owned(),
                },
                base_score + (shared as f32) * 2.0,
            ));
        }
    }
}

fn collect_shared_identifier_fallback(
    doc: &Document,
    unopened_hash: Option<[u8; 32]>,
    origin_ids: &[String],
    origin: &EditEvent,
    out: &mut Vec<CandidateSite>,
) {
    let origin_set: HashSet<&String> = origin_ids.iter().collect();
    let total = doc.len_lines() as u32;
    for l in 0..total {
        if doc.uri == origin.uri && origin.line_span.contains_line(l) {
            continue;
        }
        let Some(line) = doc.line_text(l) else {
            continue;
        };
        let ids = extract_non_keyword_identifiers(&line);
        let overlap = ids.iter().filter(|id| origin_set.contains(id)).count();
        if overlap > 0 {
            let dist = if doc.uri == origin.uri {
                l.abs_diff(origin.line_span.start_line) as f32
            } else {
                100.0
            };
            let lr = LineRange::new(l, (l + 1).min(total));
            out.push(make_candidate_site(
                doc,
                unopened_hash,
                lr,
                SiteRule::SharedIdentifierFallback,
                10.0 + (overlap as f32) * 5.0 - dist * 0.05,
            ));
        }
    }
}

fn make_candidate_site(
    doc: &Document,
    unopened_file_hash: Option<[u8; 32]>,
    line_range: LineRange,
    rule: SiteRule,
    score: f32,
) -> CandidateSite {
    let byte_range = line_range_to_byte_range(doc, line_range);
    let anchor = build_content_anchor(doc, line_range);
    CandidateSite {
        uri: doc.uri.clone(),
        line_range,
        byte_range,
        rule,
        score,
        anchor,
        unopened_file_hash,
    }
}

fn clamp_line_range(doc: &Document, lr: LineRange) -> LineRange {
    let total = doc.len_lines() as u32;
    if total == 0 {
        return LineRange::new(0, 0);
    }
    let s = lr.start_line.min(total - 1);
    let e = lr.end_line_excl.max(s + 1).min(total);
    LineRange::new(s, e)
}

fn lines_overlap(a: LineRange, b: LineRange) -> bool {
    a.start_line < b.end_line_excl && b.start_line < a.end_line_excl
}

fn contains_word(haystack: &str, word: &str) -> bool {
    tokenize_code(haystack).iter().any(|t| t == word)
}

fn contains_call(haystack: &str, symbol: &str) -> bool {
    let mut rest = haystack;
    while let Some(idx) = rest.find(symbol) {
        let before_ok = idx == 0
            || !rest[..idx]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        let after = &rest[idx + symbol.len()..];
        let after_ok = after.trim_start().starts_with('(');
        if before_ok && after_ok {
            return true;
        }
        rest = &rest[idx + symbol.len()..];
    }
    false
}

fn shift_offset(off: ByteOffset, delta: isize) -> ByteOffset {
    if delta >= 0 {
        ByteOffset(off.0.saturating_add(delta as usize))
    } else {
        ByteOffset(off.0.saturating_sub((-delta) as usize))
    }
}

fn is_uri_ignored(uri: &DocumentUri, ignore: &IgnorePolicy) -> bool {
    uri_to_path(uri).is_some_and(|p| ignore.is_path_ignored(&p).is_some())
}

fn is_open_doc_ignored(doc: &Document, ignore: &IgnorePolicy) -> bool {
    if let Some(p) = doc.path.as_deref() {
        if ignore.is_path_ignored(p).is_some() {
            return true;
        }
    } else if is_uri_ignored(&doc.uri, ignore) {
        return true;
    }
    ignore.is_content_ignored(doc.text().as_bytes()).is_some()
}

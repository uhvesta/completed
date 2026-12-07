//! Algorithm 11: 3-stage suggestion show/suppress filter
//! (Stage 1 hard vetoes, Stage 2 `FilterFeatures`, Stage 3 `FilterModel` threshold).

use std::path::Path;

use tabd_core::{
    ByteOffset, Document, EditEvent, FilterConfig, FilterFeatures, FilterModel, ModelTier,
    Suggestion, SuggestionOrigin,
};

use crate::cache::SuggestionCache;
use crate::session::{DocumentStore, SessionState};

/// Reason a suggestion was suppressed by Stage 1 or Stage 3 of [`SuggestionFilter`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilterSuppressReason {
    WhitespaceOnly,
    RevertsLastEdit,
    RecentlyRejected,
    DuplicatesNextLines,
    ViolatesCursorTokenPrefix,
    BelowCostRatio,
}

/// Decision produced by [`SuggestionFilter::evaluate`].
#[derive(Debug, Clone, PartialEq)]
pub enum FilterDecision {
    Show { accept_prob: f32 },
    Suppress { reason: FilterSuppressReason },
}

/// Runtime context supplied to [`SuggestionFilter`] for Stage 1 & Stage 2 evaluation.
#[derive(Debug, Clone)]
pub struct FilterContext<'a> {
    pub doc: &'a Document,
    pub cursor: ByteOffset,
    pub cursor_token_prefix: &'a str,
    pub last_closed_edit: Option<&'a EditEvent>,
    pub cache: &'a SuggestionCache,
    pub session: &'a SessionState,
    pub ms_since_last_edit: u32,
    pub typing_speed_cps: f32,
    pub recent_accept_count: u16,
    pub recent_reject_count: u16,
    pub just_deleted_text: bool,
    pub cost_ratio_override: Option<f32>,
}

/// 3-stage show/suppress suggestion filter backed by [`FilterModel`].
pub struct SuggestionFilter {
    enabled: bool,
    cost_ratio: f32,
    model: FilterModel,
}

impl Default for SuggestionFilter {
    fn default() -> Self {
        Self::from_config(&FilterConfig::default())
    }
}

impl SuggestionFilter {
    /// Initializes [`SuggestionFilter`] from [`FilterConfig`], loading a trained JSON
    /// model if present or falling back to [`FilterModel::default_baseline`].
    pub fn from_config(cfg: &FilterConfig) -> Self {
        let model = load_model_or_baseline(cfg.model_path.as_deref());
        Self {
            enabled: cfg.enabled,
            cost_ratio: cfg.cost_ratio,
            model,
        }
    }

    pub fn with_model(mut self, model: FilterModel) -> Self {
        self.model = model;
        self
    }

    pub fn model(&self) -> &FilterModel {
        &self.model
    }

    /// Evaluates `suggestion` through Stages 1-3 and returns `Show` or `Suppress`.
    pub fn evaluate(&self, suggestion: &Suggestion, ctx: &FilterContext<'_>) -> FilterDecision {
        if !self.enabled {
            return FilterDecision::Show { accept_prob: 1.0 };
        }

        // Stage 1: Hard vetoes
        if let Some(reason) = stage1_hard_veto(suggestion, ctx) {
            return FilterDecision::Suppress { reason };
        }

        // Stage 2: Feature extraction
        let features = extract_features(suggestion, ctx);

        // Stage 3: GBDT / decision-stump inference
        let p_accept = self.model.predict_accept_prob(&features);
        let threshold = ctx.cost_ratio_override.unwrap_or(self.cost_ratio);
        if p_accept >= threshold {
            FilterDecision::Show {
                accept_prob: p_accept,
            }
        } else {
            FilterDecision::Suppress {
                reason: FilterSuppressReason::BelowCostRatio,
            }
        }
    }
}

fn load_model_or_baseline(configured_path: Option<&Path>) -> FilterModel {
    if let Some(p) = configured_path {
        if let Ok(m) = FilterModel::load_json(p) {
            return m;
        }
    }
    if let Some(data_dir) = default_filter_model_path() {
        if data_dir.is_file() {
            if let Ok(m) = FilterModel::load_json(&data_dir) {
                return m;
            }
        }
    }
    FilterModel::default_baseline()
}

fn default_filter_model_path() -> Option<std::path::PathBuf> {
    std::env::var_os("XDG_DATA_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".local/share"))
        })
        .map(|d| d.join("tabd").join("filter_model.json"))
}

fn stage1_hard_veto(
    suggestion: &Suggestion,
    ctx: &FilterContext<'_>,
) -> Option<FilterSuppressReason> {
    if suggestion.patches.is_empty() {
        return None;
    }

    // 1. Whitespace-only diff across all patches
    let all_ws_only = suggestion.patches.iter().all(|p| {
        let o: String = p.old_text.split_whitespace().collect();
        let n: String = p.new_text.split_whitespace().collect();
        o == n
    });
    if all_ws_only {
        return Some(FilterSuppressReason::WhitespaceOnly);
    }

    // 2. Reverts last closed edit
    if let Some(last) = ctx.last_closed_edit {
        if last.uri == suggestion.uri && suggestion_reverts_edit(suggestion, last) {
            return Some(FilterSuppressReason::RevertsLastEdit);
        }
    }

    // 3. Repeats recently rejected `(old_text, new_text)` hash
    if suggestion
        .patches
        .iter()
        .any(|p| ctx.cache.is_recently_rejected(&p.old_text, &p.new_text))
    {
        return Some(FilterSuppressReason::RecentlyRejected);
    }

    // 4. Duplicates next 1-3 following lines below the patch's end line
    if duplicates_next_lines(ctx.doc, suggestion) {
        return Some(FilterSuppressReason::DuplicatesNextLines);
    }

    // 5. Violates `cursor_token_prefix`
    if !ctx.cursor_token_prefix.is_empty()
        && violates_cursor_token_prefix(ctx.doc, ctx.cursor, ctx.cursor_token_prefix, suggestion)
    {
        return Some(FilterSuppressReason::ViolatesCursorTokenPrefix);
    }

    None
}

fn suggestion_reverts_edit(suggestion: &Suggestion, last: &EditEvent) -> bool {
    let last_before = last.before_text.trim();
    let last_after = last.after_text.trim();
    if last_before == last_after {
        return false;
    }
    // Check if any patch directly swaps `after` back to `before`, or if applying the
    // suggestion to the edited span produces `last.before_text`.
    for p in &suggestion.patches {
        if p.old_text.trim() == last_after && p.new_text.trim() == last_before {
            return true;
        }
        if !last_after.is_empty()
            && !last_before.is_empty()
            && last_after.contains(p.old_text.trim())
            && !p.old_text.trim().is_empty()
        {
            let reverted = last_after.replacen(p.old_text.trim(), p.new_text.trim(), 1);
            if reverted == last_before {
                return true;
            }
        }
    }
    false
}

fn duplicates_next_lines(doc: &Document, suggestion: &Suggestion) -> bool {
    let total_lines = doc.len_lines();
    for p in &suggestion.patches {
        let added = p.new_text.trim();
        if added.is_empty() {
            continue;
        }
        let end_byte = p.byte_range.end.0.min(doc.len_bytes());
        let end_line = doc.rope.byte_to_line(end_byte);
        let next_start = end_line + 1;
        if next_start >= total_lines {
            continue;
        }
        let next_end = (next_start + 3).min(total_lines);
        let next_block: String = (next_start..next_end)
            .filter_map(|l| doc.line_text(l as u32))
            .collect();
        let next_lines_norm: Vec<&str> = next_block
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        let added_lines_norm: Vec<&str> = added
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();

        if added_lines_norm.is_empty() || next_lines_norm.is_empty() {
            continue;
        }
        // Check if the added non-empty lines identically duplicate the next 1-3 lines.
        if added_lines_norm.len() <= 3
            && next_lines_norm.len() >= added_lines_norm.len()
            && next_lines_norm[..added_lines_norm.len()] == added_lines_norm[..]
        {
            return true;
        }
    }
    false
}

fn violates_cursor_token_prefix(
    doc: &Document,
    cursor: ByteOffset,
    prefix: &str,
    suggestion: &Suggestion,
) -> bool {
    let token_start = ByteOffset(cursor.0.saturating_sub(prefix.len()));
    for p in &suggestion.patches {
        if p.byte_range.start <= token_start && p.byte_range.end >= cursor {
            // Patch replaces the token containing `prefix`.
            let rel_tok = token_start.0 - p.byte_range.start.0;
            if rel_tok > p.new_text.len()
                || !p.new_text.is_char_boundary(rel_tok)
                || !p.new_text[rel_tok..].starts_with(prefix)
            {
                return true;
            }
        } else if p.byte_range.start > token_start && p.byte_range.start < cursor {
            // Patch modifies inside the middle of the already-typed prefix!
            return true;
        }
        let _ = doc;
    }
    false
}

/// Extracts [`FilterFeatures`] for Stage 2 / Stage 3 scoring.
pub fn extract_features(suggestion: &Suggestion, ctx: &FilterContext<'_>) -> FilterFeatures {
    let doc_text = ctx.doc.text();
    let clamped = ctx.cursor.0.min(doc_text.len());
    let left_is_ident = clamped > 0 && is_ident_byte(doc_text.as_bytes()[clamped - 1]);
    let right_is_ident = clamped < doc_text.len() && is_ident_byte(doc_text.as_bytes()[clamped]);
    let is_mid_identifier = left_is_ident && right_is_ident;

    let cursor_line = ctx.doc.rope.byte_to_line(clamped) as u32;
    let line_text = ctx.doc.line_text(cursor_line).unwrap_or_default();
    let line_start_byte = ctx.doc.rope.line_to_byte(cursor_line as usize);
    let col_bytes = clamped.saturating_sub(line_start_byte).min(line_text.len());
    let chars_after_cursor = line_text[col_bytes..]
        .trim_end_matches(['\r', '\n'])
        .chars()
        .count()
        .min(u16::MAX as usize) as u16;

    let added_chars: u16 = suggestion
        .patches
        .iter()
        .map(|p| p.new_text.chars().count())
        .sum::<usize>()
        .min(u16::MAX as usize) as u16;
    let removed_chars: u16 = suggestion
        .patches
        .iter()
        .map(|p| p.old_text.chars().count())
        .sum::<usize>()
        .min(u16::MAX as usize) as u16;

    let diag_range = tabd_core::LineRange::new(
        cursor_line.saturating_sub(5),
        cursor_line.saturating_add(6),
    );
    let has_diagnostic_near_cursor = !ctx
        .session
        .diagnostics_near(&suggestion.uri, diag_range)
        .is_empty();

    FilterFeatures {
        is_mid_identifier,
        chars_after_cursor,
        ms_since_last_edit: ctx.ms_since_last_edit,
        typing_speed_cps: ctx.typing_speed_cps,
        recent_accept_count: ctx.recent_accept_count,
        recent_reject_count: ctx.recent_reject_count,
        added_chars,
        removed_chars,
        just_deleted_text: ctx.just_deleted_text,
        is_cache_hit: matches!(
            suggestion.origin,
            SuggestionOrigin::TypeThrough | SuggestionOrigin::Speculative
        ),
        has_diagnostic_near_cursor,
        tier_is_deep: suggestion.tier == ModelTier::Deep,
    }
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

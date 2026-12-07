//! Local pure-Rust GBDT / depth-2 decision tree trainer (`FilterTrainer`) for Stage 3
//! suggestion filtering, evaluated with 5-fold cross-validated retained-chars-per-shown
//! at `cost_ratio = 0.25`.

use std::collections::{HashMap, VecDeque};

use serde::{Deserialize, Serialize};
use tabd_core::{
    ByteOffset, DecisionNode, DecisionTree, DiagnosticItem, Document, DocumentUri, EditSource,
    FilterFeatures, FilterModel, ModelTier, Outcome, PositionEncoding, SuggestionId,
    SuggestionOrigin, TraceEventKind, TraceRecord, NUM_FILTER_FEATURES,
};

use crate::error::EvalError;

/// Hyperparameters for [`FilterTrainer::train`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrainConfig {
    /// Minimum acceptance probability threshold (`p_accept >= cost_ratio`) to show a suggestion.
    pub cost_ratio: f32,
    /// Number of boosting iterations (depth <= 2 trees).
    pub num_trees: usize,
    /// Shrinkage factor applied to each tree's Newton leaf updates.
    pub learning_rate: f32,
    /// Minimum number of labeled shown suggestions required to train.
    pub min_samples: usize,
}

impl Default for TrainConfig {
    fn default() -> Self {
        Self {
            cost_ratio: 0.25,
            num_trees: 24,
            learning_rate: 0.15,
            min_samples: 20,
        }
    }
}

/// Cross-validated evaluation report returned by [`FilterTrainer::train`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrainReport {
    pub total_examples: usize,
    pub positive_examples: usize,
    pub negative_examples: usize,
    pub cost_ratio: f32,
    pub num_trees: usize,
    pub baseline_retained_per_shown: f64,
    pub trained_retained_per_shown: f64,
    pub baseline_show_rate: f64,
    pub trained_show_rate: f64,
    pub cv_log_loss_baseline: f64,
    pub cv_log_loss_trained: f64,
    /// `true` iff cross-validated retained characters per shown suggestion strictly beats baseline.
    pub improved: bool,
}

/// Extracted labeled training sample from a trace stream.
#[derive(Debug, Clone)]
pub struct TrainingExample {
    pub features: FilterFeatures,
    pub accepted: bool,
    pub retained_chars: usize,
}

/// Pure-Rust gradient-boosted depth-2 tree trainer for [`FilterModel`].
#[derive(Debug, Default, Clone, Copy)]
pub struct FilterTrainer;

impl FilterTrainer {
    /// Extracts labeled examples from `records`, trains a [`FilterModel`], and evaluates
    /// 5-fold cross-validated retained characters per shown suggestion against the baseline.
    pub fn train(
        records: &[TraceRecord],
        cfg: &TrainConfig,
    ) -> Result<(FilterModel, TrainReport), EvalError> {
        let examples = extract_training_examples(records);
        if examples.len() < cfg.min_samples {
            return Err(EvalError::InsufficientTrainingData {
                count: examples.len(),
                min_samples: cfg.min_samples,
            });
        }

        let positive_examples = examples.iter().filter(|e| e.accepted).count();
        let negative_examples = examples.len() - positive_examples;
        if positive_examples == 0 || negative_examples == 0 {
            return Err(EvalError::InvalidData(format!(
                "training traces require both positive and negative examples (pos={positive_examples}, neg={negative_examples})"
            )));
        }

        // 5-fold stratified cross-validation
        let folds = assign_stratified_folds(&examples, 5);
        let k_folds = folds.iter().copied().max().unwrap_or(0) + 1;
        let baseline = FilterModel::default_baseline();

        let mut base_shown = 0usize;
        let mut base_retained = 0usize;
        let mut base_loss_sum = 0.0f64;

        let mut trained_shown = 0usize;
        let mut trained_retained = 0usize;
        let mut trained_loss_sum = 0.0f64;

        for fold in 0..k_folds {
            let mut train_sub = Vec::new();
            let mut val_sub = Vec::new();
            for (ex, &f_idx) in examples.iter().zip(folds.iter()) {
                if f_idx == fold {
                    val_sub.push(ex);
                } else {
                    train_sub.push(ex.clone());
                }
            }
            if train_sub.is_empty() || val_sub.is_empty() {
                continue;
            }
            let fold_model = fit_gbdt(&train_sub, cfg);

            for ex in val_sub {
                let y = if ex.accepted { 1.0f64 } else { 0.0f64 };

                let p_base = f64::from(baseline.predict_accept_prob(&ex.features)).clamp(1e-6, 1.0 - 1e-6);
                base_loss_sum += -(y * p_base.ln() + (1.0 - y) * (1.0 - p_base).ln());
                if p_base as f32 >= cfg.cost_ratio {
                    base_shown += 1;
                    if ex.accepted {
                        base_retained += ex.retained_chars;
                    }
                }

                let p_tr = f64::from(fold_model.predict_accept_prob(&ex.features)).clamp(1e-6, 1.0 - 1e-6);
                trained_loss_sum += -(y * p_tr.ln() + (1.0 - y) * (1.0 - p_tr).ln());
                if p_tr as f32 >= cfg.cost_ratio {
                    trained_shown += 1;
                    if ex.accepted {
                        trained_retained += ex.retained_chars;
                    }
                }
            }
        }

        let n_f = examples.len() as f64;
        let baseline_retained_per_shown = if base_shown == 0 {
            0.0
        } else {
            base_retained as f64 / base_shown as f64
        };
        let trained_retained_per_shown = if trained_shown == 0 {
            0.0
        } else {
            trained_retained as f64 / trained_shown as f64
        };
        let baseline_show_rate = base_shown as f64 / n_f;
        let trained_show_rate = trained_shown as f64 / n_f;
        let cv_log_loss_baseline = base_loss_sum / n_f;
        let cv_log_loss_trained = trained_loss_sum / n_f;
        let improved = trained_shown > 0 && trained_retained_per_shown > baseline_retained_per_shown;

        // Fit final model on 100% of examples
        let final_model = fit_gbdt(&examples, cfg);

        let report = TrainReport {
            total_examples: examples.len(),
            positive_examples,
            negative_examples,
            cost_ratio: cfg.cost_ratio,
            num_trees: final_model.trees.len(),
            baseline_retained_per_shown,
            trained_retained_per_shown,
            baseline_show_rate,
            trained_show_rate,
            cv_log_loss_baseline,
            cv_log_loss_trained,
            improved,
        };

        Ok((final_model, report))
    }
}

/// Extracts `(FilterFeatures, accepted, retained_chars)` examples from a trace stream.
pub fn extract_training_examples(records: &[TraceRecord]) -> Vec<TrainingExample> {
    #[derive(Default, Clone, Copy)]
    struct OutcomeResolution {
        accepted: Option<bool>,
        undone: bool,
        partial_chars: Option<usize>,
        retained_chars: Option<usize>,
    }

    let mut resolutions: HashMap<SuggestionId, OutcomeResolution> = HashMap::new();
    for rec in records {
        match &rec.kind {
            TraceEventKind::Outcome(outcome) => match outcome {
                Outcome::Accepted { suggestion_id, .. } => {
                    let e = resolutions.entry(*suggestion_id).or_default();
                    if !e.undone {
                        e.accepted = Some(true);
                    }
                }
                Outcome::PartiallyAccepted {
                    suggestion_id,
                    accepted_chars,
                    ..
                } => {
                    let e = resolutions.entry(*suggestion_id).or_default();
                    if !e.undone {
                        e.accepted = Some(*accepted_chars > 0);
                        e.partial_chars = Some(*accepted_chars);
                    }
                }
                Outcome::Rejected { suggestion_id, .. }
                | Outcome::Ignored { suggestion_id, .. } => {
                    let e = resolutions.entry(*suggestion_id).or_default();
                    e.accepted = Some(false);
                }
                Outcome::UndoneAfterAccept { suggestion_id, .. } => {
                    let e = resolutions.entry(*suggestion_id).or_default();
                    e.undone = true;
                    e.accepted = Some(false);
                    e.retained_chars = Some(0);
                }
                Outcome::Shown { .. } => {}
            },
            TraceEventKind::RetainedCheck {
                suggestion_id,
                retained_chars,
                ..
            } => {
                let e = resolutions.entry(*suggestion_id).or_default();
                if !e.undone {
                    e.retained_chars = Some(*retained_chars);
                }
            }
            _ => {}
        }
    }

    let mut docs: HashMap<DocumentUri, Document> = HashMap::new();
    let mut cursors: HashMap<DocumentUri, ByteOffset> = HashMap::new();
    let mut diagnostics: HashMap<DocumentUri, Vec<DiagnosticItem>> = HashMap::new();
    let mut last_user_edit_ts: Option<u64> = None;
    let mut keystroke_timestamps: VecDeque<u64> = VecDeque::with_capacity(32);
    let mut last_edit_was_deletion = false;
    let mut recent_accept_count = 0u16;
    let mut recent_reject_count = 0u16;

    let mut examples = Vec::new();

    for rec in records {
        match &rec.kind {
            TraceEventKind::DocOpen {
                uri,
                language_id,
                version,
                ..
            } => {
                docs.insert(
                    uri.clone(),
                    Document::new(uri.clone(), None, language_id.clone(), *version, ""),
                );
                cursors.insert(uri.clone(), ByteOffset(0));
            }
            TraceEventKind::DocChange {
                uri,
                version,
                delta,
                source,
            } => {
                let doc = docs.entry(uri.clone()).or_insert_with(|| {
                    Document::new(uri.clone(), None, "rust", *version - 1, "")
                });
                if delta.byte_range.end.0 > doc.len_bytes() {
                    let pad = " ".repeat(delta.byte_range.end.0 - doc.len_bytes());
                    let end_pos =
                        doc.from_byte_offset(ByteOffset(doc.len_bytes()), PositionEncoding::Utf8);
                    let _ = doc.apply_change(
                        Some((end_pos, end_pos)),
                        &pad,
                        doc.version,
                        PositionEncoding::Utf8,
                    );
                }
                let s = doc.from_byte_offset(delta.byte_range.start, PositionEncoding::Utf8);
                let e = doc.from_byte_offset(delta.byte_range.end, PositionEncoding::Utf8);
                let _ = doc.apply_change(
                    Some((s, e)),
                    &delta.inserted_text,
                    *version,
                    PositionEncoding::Utf8,
                );
                cursors.insert(uri.clone(), delta.cursor_hint);

                if *source == EditSource::User {
                    last_user_edit_ts = Some(rec.ts_ms);
                    last_edit_was_deletion =
                        !delta.removed_text.is_empty() && delta.inserted_text.is_empty();
                    if keystroke_timestamps.len() >= 32 {
                        keystroke_timestamps.pop_front();
                    }
                    keystroke_timestamps.push_back(rec.ts_ms);
                }
            }
            TraceEventKind::CursorMove { uri, offset, .. } => {
                cursors.insert(uri.clone(), *offset);
            }
            TraceEventKind::Diagnostic {
                uri,
                diagnostics: diags,
            } => {
                diagnostics.insert(uri.clone(), diags.clone());
            }
            TraceEventKind::Outcome(outcome) => match outcome {
                Outcome::Accepted { .. } | Outcome::PartiallyAccepted { .. } => {
                    recent_accept_count = recent_accept_count.saturating_add(1);
                    recent_reject_count = 0;
                }
                Outcome::Rejected { .. }
                | Outcome::Ignored { .. }
                | Outcome::UndoneAfterAccept { .. } => {
                    recent_reject_count = recent_reject_count.saturating_add(1);
                }
                Outcome::Shown { .. } => {}
            },
            TraceEventKind::SuggestionShown { suggestion, .. } => {
                let Some(res) = resolutions.get(&suggestion.id) else {
                    continue;
                };
                let Some(accepted) = res.accepted else {
                    continue;
                };

                let patch_added_chars: usize = suggestion
                    .patches
                    .iter()
                    .map(|p| p.new_text.chars().count())
                    .sum();
                let patch_removed_chars: usize = suggestion
                    .patches
                    .iter()
                    .map(|p| p.old_text.chars().count())
                    .sum();

                let retained_chars = if !accepted {
                    0
                } else {
                    res.retained_chars
                        .or(res.partial_chars)
                        .unwrap_or(patch_added_chars)
                };

                let doc_opt = docs.get(&suggestion.uri);
                let cursor = cursors
                    .get(&suggestion.uri)
                    .copied()
                    .or_else(|| suggestion.patches.first().map(|p| p.byte_range.start))
                    .unwrap_or(ByteOffset(0));

                let (is_mid_identifier, chars_after_cursor, cursor_line) = if let Some(doc) = doc_opt
                {
                    let text = doc.text();
                    let bytes = text.as_bytes();
                    let c = cursor.0.min(bytes.len());
                    let left = c > 0 && is_ident_byte(bytes[c - 1]);
                    let right = c < bytes.len() && is_ident_byte(bytes[c]);
                    let line = doc.rope.byte_to_line(c) as u32;
                    let line_txt = doc.line_text(line).unwrap_or_default();
                    let line_start = doc.rope.line_to_byte(line as usize);
                    let col = c.saturating_sub(line_start).min(line_txt.len());
                    let after = line_txt[col..]
                        .trim_end_matches(['\r', '\n'])
                        .chars()
                        .count()
                        .min(u16::MAX as usize) as u16;
                    (left && right, after, line)
                } else {
                    (false, 0, 0)
                };

                let has_diagnostic_near_cursor = diagnostics
                    .get(&suggestion.uri)
                    .map(|ds| {
                        ds.iter().any(|d| {
                            d.line_range.start_line <= cursor_line.saturating_add(5)
                                && cursor_line.saturating_sub(5) < d.line_range.end_line_excl
                        })
                    })
                    .unwrap_or(false);

                let ms_since_last_edit = last_user_edit_ts
                    .map(|t| rec.ts_ms.saturating_sub(t).min(u32::MAX as u64) as u32)
                    .unwrap_or(250);

                let typing_speed_cps = compute_cps(&keystroke_timestamps, rec.ts_ms);

                let features = FilterFeatures {
                    is_mid_identifier,
                    chars_after_cursor,
                    ms_since_last_edit,
                    typing_speed_cps,
                    recent_accept_count,
                    recent_reject_count,
                    added_chars: patch_added_chars.min(u16::MAX as usize) as u16,
                    removed_chars: patch_removed_chars.min(u16::MAX as usize) as u16,
                    just_deleted_text: last_edit_was_deletion,
                    is_cache_hit: matches!(
                        suggestion.origin,
                        SuggestionOrigin::TypeThrough | SuggestionOrigin::Speculative
                    ),
                    has_diagnostic_near_cursor,
                    tier_is_deep: suggestion.tier == ModelTier::Deep,
                };

                examples.push(TrainingExample {
                    features,
                    accepted,
                    retained_chars,
                });
            }
            _ => {}
        }
    }

    examples
}

fn compute_cps(timestamps: &VecDeque<u64>, now_ms: u64) -> f32 {
    let cutoff = now_ms.saturating_sub(2_000);
    let recent = timestamps.iter().filter(|&&t| t >= cutoff).count();
    if recent == 0 {
        0.0
    } else {
        recent as f32 / 2.0
    }
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn assign_stratified_folds(examples: &[TrainingExample], k: usize) -> Vec<usize> {
    let k = k.max(2).min(examples.len().max(2));
    let mut folds = vec![0usize; examples.len()];
    let mut pos_idx = 0usize;
    let mut neg_idx = 0usize;
    for (i, ex) in examples.iter().enumerate() {
        if ex.accepted {
            folds[i] = pos_idx % k;
            pos_idx += 1;
        } else {
            folds[i] = neg_idx % k;
            neg_idx += 1;
        }
    }
    folds
}

fn fit_gbdt(examples: &[TrainingExample], cfg: &TrainConfig) -> FilterModel {
    // Compute normalized sample weights so high-retained-char accepts carry greater weight
    // while keeping mean positive weight = 1.0 (preserving calibrated probability estimates).
    let pos_weights_raw: Vec<f32> = examples
        .iter()
        .filter(|e| e.accepted)
        .map(|e| 1.0 + 0.05 * (e.retained_chars as f32).min(60.0))
        .collect();
    let mean_pos_w = if pos_weights_raw.is_empty() {
        1.0
    } else {
        pos_weights_raw.iter().sum::<f32>() / pos_weights_raw.len() as f32
    };

    let weights: Vec<f32> = examples
        .iter()
        .map(|e| {
            if e.accepted {
                (1.0 + 0.05 * (e.retained_chars as f32).min(60.0)) / mean_pos_w
            } else {
                1.0
            }
        })
        .collect();

    let mut pos_w_sum = 0.0f32;
    let mut neg_w_sum = 0.0f32;
    for (e, &w) in examples.iter().zip(weights.iter()) {
        if e.accepted {
            pos_w_sum += w;
        } else {
            neg_w_sum += w;
        }
    }
    let base_logit = ((pos_w_sum + 1e-4) / (neg_w_sum + 1e-4))
        .ln()
        .clamp(-4.0, 4.0);

    let mut logits = vec![base_logit; examples.len()];
    let mut trees = Vec::with_capacity(cfg.num_trees);
    let lr = cfg.learning_rate.clamp(0.01, 1.0);
    let lambda = 1.0f32;

    let all_indices: Vec<usize> = (0..examples.len()).collect();

    for _ in 0..cfg.num_trees {
        let mut grads = Vec::with_capacity(examples.len());
        let mut hess = Vec::with_capacity(examples.len());
        for (i, ex) in examples.iter().enumerate() {
            let p = sigmoid(logits[i]);
            let y = if ex.accepted { 1.0f32 } else { 0.0f32 };
            let w = weights[i];
            grads.push(w * (y - p));
            hess.push((w * p * (1.0 - p)).max(1e-6));
        }

        let root = build_tree_node(
            examples,
            &all_indices,
            &grads,
            &hess,
            0,
            2,
            lambda,
            lr,
        );
        let tree = DecisionTree { root };
        for (i, ex) in examples.iter().enumerate() {
            logits[i] += tree.evaluate(&ex.features);
        }
        trees.push(tree);
    }

    FilterModel {
        version: 1,
        base_logit,
        trees,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_tree_node(
    examples: &[TrainingExample],
    indices: &[usize],
    grads: &[f32],
    hess: &[f32],
    depth: usize,
    max_depth: usize,
    lambda: f32,
    lr: f32,
) -> DecisionNode {
    let g_sum: f32 = indices.iter().map(|&i| grads[i]).sum();
    let h_sum: f32 = indices.iter().map(|&i| hess[i]).sum();
    let leaf_val = (lr * (g_sum / (h_sum + lambda))).clamp(-2.5, 2.5);

    if depth >= max_depth || indices.len() < 4 {
        return DecisionNode::Leaf { value: leaf_val };
    }

    let parent_score = (g_sum * g_sum) / (h_sum + lambda);
    let mut best_gain = 1e-4f32;
    let mut best_split: Option<(usize, f32, Vec<usize>, Vec<usize>)> = None;

    for feat_idx in 0..NUM_FILTER_FEATURES {
        let mut pairs: Vec<(f32, usize)> = indices
            .iter()
            .map(|&i| (examples[i].features.feature_value(feat_idx), i))
            .collect();
        pairs.sort_by(|a, b| a.0.total_cmp(&b.0));

        let mut g_left = 0.0f32;
        let mut h_left = 0.0f32;

        for pos in 0..(pairs.len() - 1) {
            let (val, idx) = pairs[pos];
            g_left += grads[idx];
            h_left += hess[idx];

            let next_val = pairs[pos + 1].0;
            if (next_val - val).abs() < 1e-7 {
                continue;
            }
            let left_count = pos + 1;
            let right_count = pairs.len() - left_count;
            if left_count < 2 || right_count < 2 {
                continue;
            }

            let g_right = g_sum - g_left;
            let h_right = h_sum - h_left;
            let gain = 0.5
                * ((g_left * g_left) / (h_left + lambda)
                    + (g_right * g_right) / (h_right + lambda)
                    - parent_score);
            if gain > best_gain {
                best_gain = gain;
                let threshold = 0.5 * (val + next_val);
                let left_indices: Vec<usize> = pairs[..=pos].iter().map(|&(_, i)| i).collect();
                let right_indices: Vec<usize> = pairs[pos + 1..].iter().map(|&(_, i)| i).collect();
                best_split = Some((feat_idx, threshold, left_indices, right_indices));
            }
        }
    }

    match best_split {
        Some((feature_idx, threshold, left_idx, right_idx)) => DecisionNode::Split {
            feature_idx,
            threshold,
            left: Box::new(build_tree_node(
                examples,
                &left_idx,
                grads,
                hess,
                depth + 1,
                max_depth,
                lambda,
                lr,
            )),
            right: Box::new(build_tree_node(
                examples,
                &right_idx,
                grads,
                hess,
                depth + 1,
                max_depth,
                lambda,
                lr,
            )),
        },
        None => DecisionNode::Leaf { value: leaf_val },
    }
}

#[inline]
fn sigmoid(x: f32) -> f32 {
    if x >= 0.0 {
        let z = (-x).exp();
        1.0 / (1.0 + z)
    } else {
        let z = x.exp();
        z / (1.0 + z)
    }
}

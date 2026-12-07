//! Local GBDT / depth-2 decision stump inference model for Stage 3 suggestion filtering.

use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Total number of features in [`FilterFeatures`].
pub const NUM_FILTER_FEATURES: usize = 12;

/// Runtime feature vector extracted by `SuggestionFilter` before showing a suggestion.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FilterFeatures {
    pub is_mid_identifier: bool,
    pub chars_after_cursor: u16,
    pub ms_since_last_edit: u32,
    pub typing_speed_cps: f32,
    pub recent_accept_count: u16,
    pub recent_reject_count: u16,
    pub added_chars: u16,
    pub removed_chars: u16,
    pub just_deleted_text: bool,
    pub is_cache_hit: bool,
    pub has_diagnostic_near_cursor: bool,
    pub tier_is_deep: bool,
}

impl Default for FilterFeatures {
    fn default() -> Self {
        Self {
            is_mid_identifier: false,
            chars_after_cursor: 0,
            ms_since_last_edit: 250,
            typing_speed_cps: 3.0,
            recent_accept_count: 0,
            recent_reject_count: 0,
            added_chars: 16,
            removed_chars: 0,
            just_deleted_text: false,
            is_cache_hit: false,
            has_diagnostic_near_cursor: false,
            tier_is_deep: false,
        }
    }
}

impl FilterFeatures {
    /// Returns the numeric feature value at index `0..12` for tree evaluation.
    pub fn feature_value(&self, idx: usize) -> f32 {
        match idx {
            0 => bool_f32(self.is_mid_identifier),
            1 => f32::from(self.chars_after_cursor),
            2 => self.ms_since_last_edit as f32,
            3 => self.typing_speed_cps,
            4 => f32::from(self.recent_accept_count),
            5 => f32::from(self.recent_reject_count),
            6 => f32::from(self.added_chars),
            7 => f32::from(self.removed_chars),
            8 => bool_f32(self.just_deleted_text),
            9 => bool_f32(self.is_cache_hit),
            10 => bool_f32(self.has_diagnostic_near_cursor),
            11 => bool_f32(self.tier_is_deep),
            _ => 0.0,
        }
    }
}

#[inline]
fn bool_f32(v: bool) -> f32 {
    if v {
        1.0
    } else {
        0.0
    }
}

/// Node in a binary decision tree (`left` taken when `feature <= threshold`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DecisionNode {
    Split {
        feature_idx: usize,
        threshold: f32,
        left: Box<DecisionNode>,
        right: Box<DecisionNode>,
    },
    Leaf {
        value: f32,
    },
}

impl DecisionNode {
    /// Evaluates the tree rooted at `self` for feature vector `f`.
    pub fn evaluate(&self, f: &FilterFeatures) -> f32 {
        let mut node = self;
        loop {
            match node {
                Self::Leaf { value } => return *value,
                Self::Split {
                    feature_idx,
                    threshold,
                    left,
                    right,
                } => {
                    if *feature_idx >= NUM_FILTER_FEATURES {
                        return 0.0;
                    }
                    let val = f.feature_value(*feature_idx);
                    node = if val <= *threshold { left } else { right };
                }
            }
        }
    }
}

/// Single decision tree / stump in a [`FilterModel`] additive ensemble.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecisionTree {
    pub root: DecisionNode,
}

impl DecisionTree {
    /// Convenience constructor for a 1-split decision stump (`feature <= threshold -> left_val else right_val`).
    pub fn stump(feature_idx: usize, threshold: f32, left_val: f32, right_val: f32) -> Self {
        Self {
            root: DecisionNode::Split {
                feature_idx,
                threshold,
                left: Box::new(DecisionNode::Leaf { value: left_val }),
                right: Box::new(DecisionNode::Leaf { value: right_val }),
            },
        }
    }

    /// Evaluates this tree on `f`.
    pub fn evaluate(&self, f: &FilterFeatures) -> f32 {
        self.root.evaluate(f)
    }
}

/// Errors loading or saving a [`FilterModel`].
#[derive(Debug, Error)]
pub enum FilterModelError {
    #[error("failed to read/write filter model at {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to serialize/deserialize filter model JSON: {0}")]
    Json(#[from] serde_json::Error),
}

/// Compact pure-Rust GBDT / decision-stump ensemble predicting `P(accept)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FilterModel {
    pub version: u32,
    pub base_logit: f32,
    pub trees: Vec<DecisionTree>,
}

impl Default for FilterModel {
    fn default() -> Self {
        Self::default_baseline()
    }
}

impl FilterModel {
    /// Returns a sensible hand-calibrated baseline ensemble prior to trace training.
    pub fn default_baseline() -> Self {
        Self {
            version: 1,
            base_logit: -0.35,
            trees: vec![
                // idx 0: is_mid_identifier -> suppress slightly when mid-identifier
                DecisionTree::stump(0, 0.5, 0.15, -0.45),
                // idx 8: just_deleted_text -> user just backspaced/deleted
                DecisionTree::stump(8, 0.5, 0.10, -0.50),
                // idx 9: is_cache_hit -> type-through/speculative cache hits have high acceptance
                DecisionTree::stump(9, 0.5, -0.05, 0.55),
                // idx 10: has_diagnostic_near_cursor -> fix suggestions near diagnostics are valuable
                DecisionTree::stump(10, 0.5, 0.0, 0.45),
                // idx 5: recent_reject_count > 1 -> back off after repeated rejects
                DecisionTree::stump(5, 1.5, 0.10, -0.55),
                // idx 4: recent_accept_count > 0 -> positive momentum
                DecisionTree::stump(4, 0.5, -0.05, 0.35),
                // idx 3: typing_speed_cps > 7.5 -> fast burst typing
                DecisionTree::stump(3, 7.5, 0.15, -0.60),
                // idx 11: tier_is_deep -> deep-tier on-demand/plan suggestions
                DecisionTree::stump(11, 0.5, 0.0, 0.40),
            ],
        }
    }

    /// Computes predicted acceptance probability `sigmoid(base_logit + sum(tree_outputs))` in `(0.0, 1.0)`.
    pub fn predict_accept_prob(&self, f: &FilterFeatures) -> f32 {
        let mut logit = self.base_logit;
        for tree in &self.trees {
            logit += tree.evaluate(f);
        }
        sigmoid(logit)
    }

    /// Loads a [`FilterModel`] from a JSON file.
    pub fn load_json(path: &Path) -> Result<Self, FilterModelError> {
        let bytes = fs::read_to_string(path).map_err(|source| FilterModelError::Io {
            path: path.display().to_string(),
            source,
        })?;
        Ok(serde_json::from_str(&bytes)?)
    }

    /// Saves this [`FilterModel`] as pretty-printed JSON, creating parent directories if needed.
    pub fn save_json(&self, path: &Path) -> Result<(), FilterModelError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|source| FilterModelError::Io {
                    path: parent.display().to_string(),
                    source,
                })?;
            }
        }
        let json = serde_json::to_string_pretty(self)?;
        fs::write(path, json).map_err(|source| FilterModelError::Io {
            path: path.display().to_string(),
            source,
        })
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn baseline_model_ordering_and_probability_bounds() {
        let model = FilterModel::default_baseline();

        let favorable = FilterFeatures {
            is_mid_identifier: false,
            just_deleted_text: false,
            is_cache_hit: true,
            has_diagnostic_near_cursor: true,
            recent_accept_count: 2,
            recent_reject_count: 0,
            typing_speed_cps: 2.0,
            tier_is_deep: true,
            ..Default::default()
        };
        let unfavorable = FilterFeatures {
            is_mid_identifier: true,
            just_deleted_text: true,
            is_cache_hit: false,
            has_diagnostic_near_cursor: false,
            recent_accept_count: 0,
            recent_reject_count: 3,
            typing_speed_cps: 12.0,
            tier_is_deep: false,
            ..Default::default()
        };

        let p_good = model.predict_accept_prob(&favorable);
        let p_bad = model.predict_accept_prob(&unfavorable);

        assert!(p_good > 0.75 && p_good < 1.0, "p_good={p_good}");
        assert!(p_bad > 0.0 && p_bad < 0.25, "p_bad={p_bad}");
        assert!(p_good > p_bad);
    }

    #[test]
    fn depth_two_tree_and_json_roundtrip() {
        let tree = DecisionTree {
            root: DecisionNode::Split {
                feature_idx: 1, // chars_after_cursor
                threshold: 0.0,
                left: Box::new(DecisionNode::Leaf { value: 0.6 }),
                right: Box::new(DecisionNode::Split {
                    feature_idx: 6, // added_chars
                    threshold: 10.0,
                    left: Box::new(DecisionNode::Leaf { value: 0.1 }),
                    right: Box::new(DecisionNode::Leaf { value: -0.4 }),
                }),
            },
        };
        let model = FilterModel {
            version: 2,
            base_logit: 0.0,
            trees: vec![tree],
        };

        let f1 = FilterFeatures {
            chars_after_cursor: 0,
            added_chars: 50,
            ..Default::default()
        };
        let f2 = FilterFeatures {
            chars_after_cursor: 5,
            added_chars: 25,
            ..Default::default()
        };
        assert!((model.predict_accept_prob(&f1) - sigmoid(0.6)).abs() < 1e-6);
        assert!((model.predict_accept_prob(&f2) - sigmoid(-0.4)).abs() < 1e-6);

        let dir = std::env::temp_dir().join(format!(
            "tabd_filter_model_test_{}",
            std::process::id()
        ));
        let path = dir.join("model.json");
        model.save_json(&path).unwrap();
        let loaded = FilterModel::load_json(&path).unwrap();
        assert_eq!(model, loaded);
        let _ = fs::remove_dir_all(&dir);
    }
}

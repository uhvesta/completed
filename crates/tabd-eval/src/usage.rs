//! Granular token, prompt-cache, billing, and dollar-cost aggregation over JSONL traces.

use std::cmp::Ordering;
use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tabd_core::{
    DocumentUri, ModelTier, Outcome, SuggestionId, SuggestionOrigin, TraceEventKind, TraceRecord,
};

const ONE_DAY_MS: u64 = 86_400_000;

/// Aggregated usage, prompt-cache, dollar-cost, and retention-efficiency metrics for one bucket.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageBucket {
    pub key: String,
    pub requests: u64,
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub cache_write_tokens: u64,
    pub output_tokens: u64,
    pub cache_hit_ratio: f64,
    pub cost_usd: f64,
    pub cache_savings_usd: f64,
    pub billing_units: f64,
    pub accepted_chars: usize,
    pub retained_chars: usize,
    pub usd_per_1k_retained_chars: f64,
    pub tokens_per_retained_char: f64,
}

impl UsageBucket {
    fn new(key: String) -> Self {
        Self {
            key,
            ..Default::default()
        }
    }

    fn finalize(&mut self) {
        self.cache_hit_ratio = if self.input_tokens > 0 {
            (self.cached_input_tokens as f64 / self.input_tokens as f64).min(1.0)
        } else {
            0.0
        };
        if self.retained_chars > 0 {
            let retained = self.retained_chars as f64;
            self.usd_per_1k_retained_chars = (self.cost_usd / retained) * 1000.0;
            self.tokens_per_retained_char =
                (self.input_tokens.saturating_add(self.output_tokens)) as f64 / retained;
        } else {
            self.usd_per_1k_retained_chars = 0.0;
            self.tokens_per_retained_char = 0.0;
        }
    }
}

/// Multi-dimensional usage and cost breakdown across model, role, language, and UTC day.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageReport {
    pub since_ts_ms: Option<u64>,
    pub until_ts_ms: Option<u64>,
    pub totals: UsageBucket,
    pub by_model: Vec<UsageBucket>,
    pub by_role: Vec<UsageBucket>,
    pub by_language: Vec<UsageBucket>,
    pub by_day: Vec<UsageBucket>,
}

#[derive(Debug, Clone)]
struct Attribution {
    model: String,
    role: String,
    language: String,
}

impl Default for Attribution {
    fn default() -> Self {
        Self {
            model: "unknown".to_owned(),
            role: "unknown".to_owned(),
            language: "unknown".to_owned(),
        }
    }
}

#[derive(Debug, Clone)]
struct ShownInfo {
    chars: usize,
    attr: Attribution,
}

#[derive(Debug, Clone, Default)]
struct SuggestionOutcomeAccum {
    accepted_chars: Option<usize>,
    retained_chars: Option<usize>,
    undone: bool,
    accepted_day: Option<String>,
    retained_day: Option<String>,
    attr: Attribution,
    has_attr: bool,
}

/// Aggregates `QuotaUsage`, `Outcome`, and `RetainedCheck` events across `model`, `role`,
/// `language`, and UTC `day` dimensions, optionally filtering to `ts_ms >= since_ts_ms`.
pub fn aggregate_usage(records: &[TraceRecord], since_ts_ms: Option<u64>) -> UsageReport {
    let mut ordered_indices: Vec<usize> = (0..records.len()).collect();
    ordered_indices.sort_by_key(|&i| (records[i].ts_ms, i));

    let mut uri_lang: HashMap<DocumentUri, String> = HashMap::new();
    let mut last_quota_by_session: HashMap<String, Attribution> = HashMap::new();
    let mut last_quota_by_session_tier: HashMap<(String, &'static str), Attribution> =
        HashMap::new();
    let mut last_quota_by_session_lang: HashMap<(String, String), Attribution> = HashMap::new();
    let mut shown_by_id: HashMap<SuggestionId, ShownInfo> = HashMap::new();

    let mut totals = UsageBucket::new("total".to_owned());
    let mut by_model_map: HashMap<String, UsageBucket> = HashMap::new();
    let mut by_role_map: HashMap<String, UsageBucket> = HashMap::new();
    let mut by_language_map: HashMap<String, UsageBucket> = HashMap::new();
    let mut by_day_map: HashMap<String, UsageBucket> = HashMap::new();

    let mut suggestion_outcomes: HashMap<SuggestionId, SuggestionOutcomeAccum> = HashMap::new();
    let mut min_ts_ms: Option<u64> = None;
    let mut max_ts_ms: Option<u64> = None;

    for idx in ordered_indices {
        let rec = &records[idx];
        let in_window = since_ts_ms.is_none_or(|s| rec.ts_ms >= s);

        if in_window {
            min_ts_ms = Some(min_ts_ms.map_or(rec.ts_ms, |m| m.min(rec.ts_ms)));
            max_ts_ms = Some(max_ts_ms.map_or(rec.ts_ms, |m| m.max(rec.ts_ms)));
        }

        match &rec.kind {
            TraceEventKind::DocOpen {
                uri, language_id, ..
            } => {
                if !language_id.is_empty() {
                    uri_lang.insert(uri.clone(), language_id.clone());
                }
            }
            TraceEventKind::QuotaUsage {
                backend_id,
                model,
                role,
                language,
                usage,
                cost_usd,
                cache_savings_usd,
                ..
            } => {
                let model_key = if !model.is_empty() {
                    model.clone()
                } else if !backend_id.is_empty() {
                    backend_id.clone()
                } else {
                    "unknown".to_owned()
                };
                let role_key = if !role.is_empty() {
                    role.clone()
                } else {
                    "unknown".to_owned()
                };
                let lang_key = language
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("unknown")
                    .to_owned();

                if role_key != "warm" {
                    let attr = Attribution {
                        model: model_key.clone(),
                        role: role_key.clone(),
                        language: lang_key.clone(),
                    };
                    last_quota_by_session.insert(rec.session_id.clone(), attr.clone());
                    let tier_key = match role_key.as_str() {
                        "plan" | "on_demand" | "deep" => "deep",
                        _ => "fast",
                    };
                    last_quota_by_session_tier
                        .insert((rec.session_id.clone(), tier_key), attr.clone());
                    if lang_key != "unknown" {
                        last_quota_by_session_lang
                            .insert((rec.session_id.clone(), lang_key.clone()), attr);
                    }
                }

                if in_window {
                    let day_key = utc_day_str(rec.ts_ms);
                    let billing_units = usage.billing_multiplier.unwrap_or(0.0);

                    let add_quota = |b: &mut UsageBucket| {
                        b.requests = b.requests.saturating_add(1);
                        b.input_tokens = b.input_tokens.saturating_add(usage.input_tokens);
                        b.cached_input_tokens = b
                            .cached_input_tokens
                            .saturating_add(usage.cached_input_tokens);
                        b.cache_write_tokens =
                            b.cache_write_tokens.saturating_add(usage.cache_write_tokens);
                        b.output_tokens = b.output_tokens.saturating_add(usage.output_tokens);
                        b.cost_usd += *cost_usd;
                        b.cache_savings_usd += *cache_savings_usd;
                        b.billing_units += billing_units;
                    };

                    add_quota(&mut totals);
                    add_quota(
                        by_model_map
                            .entry(model_key.clone())
                            .or_insert_with(|| UsageBucket::new(model_key)),
                    );
                    add_quota(
                        by_role_map
                            .entry(role_key.clone())
                            .or_insert_with(|| UsageBucket::new(role_key)),
                    );
                    add_quota(
                        by_language_map
                            .entry(lang_key.clone())
                            .or_insert_with(|| UsageBucket::new(lang_key)),
                    );
                    add_quota(
                        by_day_map
                            .entry(day_key.clone())
                            .or_insert_with(|| UsageBucket::new(day_key)),
                    );
                }
            }
            TraceEventKind::SuggestionShown { suggestion, .. } => {
                let chars: usize = suggestion
                    .patches
                    .iter()
                    .map(|p| p.new_text.chars().count())
                    .sum();
                let language = uri_lang
                    .get(&suggestion.uri)
                    .cloned()
                    .unwrap_or_else(|| infer_language_from_uri(&suggestion.uri));
                let fallback_role = match (suggestion.origin, suggestion.tier) {
                    (SuggestionOrigin::Speculative, _) => "speculative",
                    (SuggestionOrigin::PlanStep, _) => "plan",
                    (_, ModelTier::Deep) if suggestion.plan_ref.is_some() => "plan",
                    (_, ModelTier::Deep) => "on_demand",
                    (_, ModelTier::Fast) => "fast",
                };
                let tier_key = match suggestion.tier {
                    ModelTier::Fast => "fast",
                    ModelTier::Deep => "deep",
                };
                let quota_attr = last_quota_by_session_tier
                    .get(&(rec.session_id.clone(), tier_key))
                    .or_else(|| last_quota_by_session.get(&rec.session_id));

                let (model, role) = match quota_attr {
                    Some(qa) => (
                        qa.model.clone(),
                        if qa.role != "unknown" {
                            qa.role.clone()
                        } else {
                            fallback_role.to_owned()
                        },
                    ),
                    None => ("unknown".to_owned(), fallback_role.to_owned()),
                };

                shown_by_id.insert(
                    suggestion.id,
                    ShownInfo {
                        chars,
                        attr: Attribution {
                            model,
                            role,
                            language,
                        },
                    },
                );
            }
            TraceEventKind::Outcome(outcome) if in_window => {
                let day = utc_day_str(rec.ts_ms);
                match outcome {
                    Outcome::Accepted { suggestion_id, .. } => {
                        let entry = suggestion_outcomes.entry(*suggestion_id).or_default();
                        if let Some(shown) = shown_by_id.get(suggestion_id) {
                            if entry.accepted_chars.is_none() {
                                entry.accepted_chars = Some(shown.chars);
                            }
                            entry.attr = shown.attr.clone();
                            entry.has_attr = true;
                        } else if !entry.has_attr {
                            if let Some(qa) = last_quota_by_session.get(&rec.session_id) {
                                entry.attr = qa.clone();
                                entry.has_attr = true;
                            }
                        }
                        if entry.accepted_day.is_none() {
                            entry.accepted_day = Some(day);
                        }
                    }
                    Outcome::PartiallyAccepted {
                        suggestion_id,
                        accepted_chars,
                        ..
                    } => {
                        let entry = suggestion_outcomes.entry(*suggestion_id).or_default();
                        entry.accepted_chars = Some(
                            entry
                                .accepted_chars
                                .unwrap_or(0)
                                .saturating_add(*accepted_chars),
                        );
                        if let Some(shown) = shown_by_id.get(suggestion_id) {
                            entry.attr = shown.attr.clone();
                            entry.has_attr = true;
                        } else if !entry.has_attr {
                            if let Some(qa) = last_quota_by_session.get(&rec.session_id) {
                                entry.attr = qa.clone();
                                entry.has_attr = true;
                            }
                        }
                        if entry.accepted_day.is_none() {
                            entry.accepted_day = Some(day);
                        }
                    }
                    Outcome::UndoneAfterAccept { suggestion_id, .. } => {
                        let entry = suggestion_outcomes.entry(*suggestion_id).or_default();
                        entry.undone = true;
                        entry.retained_chars = Some(0);
                        if entry.retained_day.is_none() {
                            entry.retained_day = Some(day);
                        }
                    }
                    Outcome::Shown { .. }
                    | Outcome::Rejected { .. }
                    | Outcome::Ignored { .. } => {}
                }
            }
            TraceEventKind::RetainedCheck {
                suggestion_id,
                uri,
                accepted_chars,
                retained_chars,
                ..
            } if in_window => {
                let day = utc_day_str(rec.ts_ms);
                let entry = suggestion_outcomes.entry(*suggestion_id).or_default();
                if entry.accepted_chars.is_none() && *accepted_chars > 0 {
                    entry.accepted_chars = Some(*accepted_chars);
                }
                if entry.accepted_day.is_none() {
                    entry.accepted_day = Some(day.clone());
                }
                if !entry.undone {
                    entry.retained_chars = Some(*retained_chars);
                }
                if entry.retained_day.is_none() {
                    entry.retained_day = Some(day);
                }

                if let Some(shown) = shown_by_id.get(suggestion_id) {
                    entry.attr = shown.attr.clone();
                    entry.has_attr = true;
                } else {
                    let lang = uri_lang
                        .get(uri)
                        .cloned()
                        .unwrap_or_else(|| infer_language_from_uri(uri));
                    if !entry.has_attr {
                        let qa = last_quota_by_session_lang
                            .get(&(rec.session_id.clone(), lang.clone()))
                            .or_else(|| last_quota_by_session.get(&rec.session_id));
                        if let Some(qa) = qa {
                            entry.attr = Attribution {
                                model: qa.model.clone(),
                                role: qa.role.clone(),
                                language: if lang != "unknown" {
                                    lang
                                } else {
                                    qa.language.clone()
                                },
                            };
                        } else {
                            entry.attr.language = lang;
                        }
                        entry.has_attr = true;
                    } else if entry.attr.language == "unknown" && lang != "unknown" {
                        entry.attr.language = lang;
                    }
                }
            }
            _ => {}
        }
    }

    for entry in suggestion_outcomes.into_values() {
        let accepted = entry.accepted_chars.unwrap_or(0);
        let retained = if entry.undone {
            0
        } else {
            entry.retained_chars.unwrap_or(0)
        };
        if accepted == 0 && retained == 0 {
            continue;
        }
        let attr = &entry.attr;
        if accepted > 0 {
            totals.accepted_chars = totals.accepted_chars.saturating_add(accepted);
            let b_m = by_model_map
                .entry(attr.model.clone())
                .or_insert_with(|| UsageBucket::new(attr.model.clone()));
            b_m.accepted_chars = b_m.accepted_chars.saturating_add(accepted);
            let b_r = by_role_map
                .entry(attr.role.clone())
                .or_insert_with(|| UsageBucket::new(attr.role.clone()));
            b_r.accepted_chars = b_r.accepted_chars.saturating_add(accepted);
            let b_l = by_language_map
                .entry(attr.language.clone())
                .or_insert_with(|| UsageBucket::new(attr.language.clone()));
            b_l.accepted_chars = b_l.accepted_chars.saturating_add(accepted);
            if let Some(day) = &entry.accepted_day {
                let b_d = by_day_map
                    .entry(day.clone())
                    .or_insert_with(|| UsageBucket::new(day.clone()));
                b_d.accepted_chars = b_d.accepted_chars.saturating_add(accepted);
            }
        }
        if retained > 0 {
            totals.retained_chars = totals.retained_chars.saturating_add(retained);
            let b_m = by_model_map
                .entry(attr.model.clone())
                .or_insert_with(|| UsageBucket::new(attr.model.clone()));
            b_m.retained_chars = b_m.retained_chars.saturating_add(retained);
            let b_r = by_role_map
                .entry(attr.role.clone())
                .or_insert_with(|| UsageBucket::new(attr.role.clone()));
            b_r.retained_chars = b_r.retained_chars.saturating_add(retained);
            let b_l = by_language_map
                .entry(attr.language.clone())
                .or_insert_with(|| UsageBucket::new(attr.language.clone()));
            b_l.retained_chars = b_l.retained_chars.saturating_add(retained);
            if let Some(day) = &entry.retained_day {
                let b_d = by_day_map
                    .entry(day.clone())
                    .or_insert_with(|| UsageBucket::new(day.clone()));
                b_d.retained_chars = b_d.retained_chars.saturating_add(retained);
            }
        }
    }

    totals.finalize();
    let by_model = finalize_and_sort_by_cost(by_model_map);
    let by_role = finalize_and_sort_by_cost(by_role_map);
    let by_language = finalize_and_sort_by_cost(by_language_map);
    let mut by_day: Vec<UsageBucket> = by_day_map
        .into_values()
        .map(|mut b| {
            b.finalize();
            b
        })
        .collect();
    by_day.sort_by(|a, b| a.key.cmp(&b.key));

    UsageReport {
        since_ts_ms: since_ts_ms.or(min_ts_ms),
        until_ts_ms: max_ts_ms,
        totals,
        by_model,
        by_role,
        by_language,
        by_day,
    }
}

fn finalize_and_sort_by_cost(map: HashMap<String, UsageBucket>) -> Vec<UsageBucket> {
    let mut buckets: Vec<UsageBucket> = map
        .into_values()
        .map(|mut b| {
            b.finalize();
            b
        })
        .collect();
    buckets.sort_by(|a, b| {
        b.cost_usd
            .partial_cmp(&a.cost_usd)
            .unwrap_or(Ordering::Equal)
            .then_with(|| b.requests.cmp(&a.requests))
            .then_with(|| a.key.cmp(&b.key))
    });
    buckets
}

fn utc_day_str(ts_ms: u64) -> String {
    let day_secs = ((ts_ms / ONE_DAY_MS) * 86_400) as i64;
    DateTime::<Utc>::from_timestamp(day_secs, 0)
        .unwrap_or(DateTime::<Utc>::UNIX_EPOCH)
        .format("%Y-%m-%d")
        .to_string()
}

fn infer_language_from_uri(uri: &DocumentUri) -> String {
    let ext = uri
        .as_str()
        .rsplit('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    match ext.as_str() {
        "rs" => "rust",
        "py" => "python",
        "ts" => "typescript",
        "tsx" => "typescriptreact",
        "js" => "javascript",
        "jsx" => "javascriptreact",
        "go" => "go",
        "c" => "c",
        "cpp" | "cc" | "cxx" | "hpp" | "h" => "cpp",
        "java" => "java",
        "md" => "markdown",
        "toml" => "toml",
        "json" => "json",
        "yaml" | "yml" => "yaml",
        "sh" | "zsh" | "bash" => "shellscript",
        _ => "unknown",
    }
    .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tabd_core::{
        ByteOffset, ByteRange, PresentationMode, Suggestion, SuggestionKind, TextPatch, TokenUsage,
    };

    fn make_rec(ts_ms: u64, kind: TraceEventKind) -> TraceRecord {
        TraceRecord {
            ts_ms,
            session_id: "sess-1".to_owned(),
            workspace_hash: "ws-1".to_owned(),
            kind,
        }
    }

    #[test]
    fn aggregate_usage_computes_exact_totals_and_four_dimensions() {
        let day1_ts = 20_000 * ONE_DAY_MS + 1_000;
        let day2_ts = 20_001 * ONE_DAY_MS + 1_000;
        let day1_str = utc_day_str(day1_ts);
        let day2_str = utc_day_str(day2_ts);

        let rs_uri = DocumentUri::from("file:///repo/src/main.rs");
        let py_uri = DocumentUri::from("file:///repo/app.py");

        let records = vec![
            make_rec(
                day1_ts,
                TraceEventKind::DocOpen {
                    uri: rs_uri.clone(),
                    language_id: "rust".to_owned(),
                    version: 1,
                    sha256_hex: "aa".to_owned(),
                },
            ),
            make_rec(
                day1_ts + 10,
                TraceEventKind::QuotaUsage {
                    backend_id: "anthropic".to_owned(),
                    model: "claude-haiku-5-5".to_owned(),
                    role: "fast".to_owned(),
                    language: Some("rust".to_owned()),
                    usage: TokenUsage {
                        input_tokens: 1_000_000,
                        cached_input_tokens: 600_000,
                        cache_write_tokens: 200_000,
                        output_tokens: 100_000,
                        billing_multiplier: Some(1.0),
                        provider_cost_units: None,
                    },
                    cost_usd: 1.01,
                    cache_savings_usd: 0.54,
                    latency_ms: Some(90),
                    is_cache_hit: true,
                    requests_in_hour: 1,
                    tokens_today: 1_100_000,
                },
            ),
            make_rec(
                day1_ts + 20,
                TraceEventKind::SuggestionShown {
                    suggestion: Suggestion {
                        id: SuggestionId(1),
                        kind: SuggestionKind::Completion,
                        presentation: PresentationMode::GhostText,
                        uri: rs_uri.clone(),
                        base_version: 1,
                        base_sha256: [0; 32],
                        patches: vec![TextPatch {
                            byte_range: ByteRange::new(ByteOffset(0), ByteOffset(0)),
                            old_text: String::new(),
                            new_text: "x".repeat(500),
                            word_segments: vec!["x".repeat(500)],
                        }],
                        cursor_target: None,
                        tier: ModelTier::Fast,
                        origin: SuggestionOrigin::Fresh,
                        accept_prob: Some(0.9),
                        safety_flags: vec![],
                        plan_ref: None,
                        created_ts_ms: day1_ts + 20,
                    },
                    latency_ms: 90,
                },
            ),
            make_rec(
                day1_ts + 30,
                TraceEventKind::Outcome(Outcome::Accepted {
                    suggestion_id: SuggestionId(1),
                    ts_ms: day1_ts + 30,
                }),
            ),
            make_rec(
                day1_ts + 40,
                TraceEventKind::RetainedCheck {
                    suggestion_id: SuggestionId(1),
                    uri: rs_uri.clone(),
                    accepted_chars: 500,
                    retained_chars: 500,
                    elapsed_ms: 300_000,
                },
            ),
            // Day 2: sonnet on python on_demand
            make_rec(
                day2_ts,
                TraceEventKind::DocOpen {
                    uri: py_uri.clone(),
                    language_id: "python".to_owned(),
                    version: 1,
                    sha256_hex: "bb".to_owned(),
                },
            ),
            make_rec(
                day2_ts + 10,
                TraceEventKind::QuotaUsage {
                    backend_id: "anthropic".to_owned(),
                    model: "claude-sonnet-4-5".to_owned(),
                    role: "on_demand".to_owned(),
                    language: Some("python".to_owned()),
                    usage: TokenUsage {
                        input_tokens: 500_000,
                        cached_input_tokens: 0,
                        cache_write_tokens: 0,
                        output_tokens: 50_000,
                        billing_multiplier: Some(2.0),
                        provider_cost_units: None,
                    },
                    cost_usd: 2.25,
                    cache_savings_usd: 0.0,
                    latency_ms: Some(180),
                    is_cache_hit: false,
                    requests_in_hour: 1,
                    tokens_today: 550_000,
                },
            ),
            make_rec(
                day2_ts + 20,
                TraceEventKind::Outcome(Outcome::PartiallyAccepted {
                    suggestion_id: SuggestionId(2),
                    accepted_chars: 300,
                    ts_ms: day2_ts + 20,
                }),
            ),
            make_rec(
                day2_ts + 30,
                TraceEventKind::RetainedCheck {
                    suggestion_id: SuggestionId(2),
                    uri: py_uri,
                    accepted_chars: 300,
                    retained_chars: 250,
                    elapsed_ms: 300_000,
                },
            ),
        ];

        let report = aggregate_usage(&records, None);
        assert_eq!(report.since_ts_ms, Some(day1_ts));
        assert_eq!(report.until_ts_ms, Some(day2_ts + 30));

        // Totals: cost = 3.26, retained = 750, accepted = 800 (no double-counting!)
        assert_eq!(report.totals.requests, 2);
        assert_eq!(report.totals.input_tokens, 1_500_000);
        assert_eq!(report.totals.cached_input_tokens, 600_000);
        assert_eq!(report.totals.cache_write_tokens, 200_000);
        assert_eq!(report.totals.output_tokens, 150_000);
        assert!((report.totals.cache_hit_ratio - 0.4).abs() < 1e-12);
        assert!((report.totals.cost_usd - 3.26).abs() < 1e-12);
        assert!((report.totals.cache_savings_usd - 0.54).abs() < 1e-12);
        assert!((report.totals.billing_units - 3.0).abs() < 1e-12);
        assert_eq!(report.totals.accepted_chars, 800);
        assert_eq!(report.totals.retained_chars, 750);
        let expected_usd_per_1k = (3.26 / 750.0) * 1000.0;
        assert!((report.totals.usd_per_1k_retained_chars - expected_usd_per_1k).abs() < 1e-9);
        let expected_tok_per_ch = 1_650_000.0 / 750.0;
        assert!((report.totals.tokens_per_retained_char - expected_tok_per_ch).abs() < 1e-9);

        // by_model (sorted by cost desc: sonnet then haiku)
        assert_eq!(report.by_model.len(), 2);
        assert_eq!(report.by_model[0].key, "claude-sonnet-4-5");
        assert_eq!(report.by_model[0].retained_chars, 250);
        assert!((report.by_model[0].usd_per_1k_retained_chars - (2.25 / 250.0) * 1000.0).abs() < 1e-9);
        assert_eq!(report.by_model[1].key, "claude-haiku-5-5");
        assert_eq!(report.by_model[1].retained_chars, 500);
        assert!((report.by_model[1].usd_per_1k_retained_chars - (1.01 / 500.0) * 1000.0).abs() < 1e-9);

        // by_role
        assert_eq!(report.by_role.len(), 2);
        assert_eq!(report.by_role[0].key, "on_demand");
        assert_eq!(report.by_role[1].key, "fast");

        // by_language
        assert_eq!(report.by_language.len(), 2);
        assert_eq!(report.by_language[0].key, "python");
        assert_eq!(report.by_language[1].key, "rust");

        // by_day (chronological)
        assert_eq!(report.by_day.len(), 2);
        assert_eq!(report.by_day[0].key, day1_str);
        assert_eq!(report.by_day[0].accepted_chars, 500);
        assert_eq!(report.by_day[1].key, day2_str);
        assert_eq!(report.by_day[1].accepted_chars, 300);

        // since_ts_ms filtering isolates day 2
        let day2_only = aggregate_usage(&records, Some(day2_ts));
        assert_eq!(day2_only.since_ts_ms, Some(day2_ts));
        assert_eq!(day2_only.totals.requests, 1);
        assert_eq!(day2_only.totals.retained_chars, 250);
        assert!((day2_only.totals.cost_usd - 2.25).abs() < 1e-12);
    }
}

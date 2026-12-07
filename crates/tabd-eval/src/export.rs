//! Training dataset exporter (`zeta` & `sweep` JSONL formats) and reproducible
//! LoRA fine-tuning recipe generator for open next-edit models.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tabd_core::{
    ByteOffset, DefaultSecretGuard, Document, DocumentUri, IgnorePolicy, Outcome, PositionEncoding,
    SecretGuard, Suggestion, SuggestionId, TraceEventKind, TraceRecord, DEFAULT_MAX_FILE_BYTES,
};
use tabd_engine::{apply_suggestion_to_doc_clone, uri_to_path};

use crate::error::EvalError;

/// Supported fine-tuning export dataset formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExportFormat {
    Zeta,
    Sweep,
}

/// Summary statistics returned by [`export_traces`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportStats {
    pub format: ExportFormat,
    pub total_records_read: usize,
    pub examples_exported: usize,
    pub positive_examples: usize,
    pub negative_examples: usize,
    pub skipped_records: usize,
    pub output_path: PathBuf,
}

#[derive(Debug, Serialize, Deserialize)]
struct ZetaExportRow {
    prompt: String,
    completion: String,
    label: String,
    uri: String,
    suggestion_id: u64,
    ts_ms: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct SweepExportRow {
    original_file: String,
    current_file: String,
    updated_file: String,
    label: String,
    uri: String,
    suggestion_id: u64,
    ts_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FinalLabel {
    Positive,
    Negative,
}

#[derive(Debug, Clone)]
struct CapturedSuggestion {
    suggestion: Suggestion,
    ts_ms: u64,
    original_file: String,
    current_file: String,
    prompt_text: Option<String>,
}

/// Exports `records` into `Zeta` or `Sweep` JSONL training examples at `out_path`.
///
/// Enforces `IgnorePolicy` and scrubs all exported text via `SecretGuard::redact_for_trace`.
pub fn export_traces(
    records: &[TraceRecord],
    format: ExportFormat,
    out_path: &Path,
) -> Result<ExportStats, EvalError> {
    let ignore = IgnorePolicy::new(None, &[], DEFAULT_MAX_FILE_BYTES)?;
    let secret_guard = DefaultSecretGuard::new();

    // First pass: collect final outcome labels per SuggestionId (UndoneAfterAccept overrides Accepted).
    let mut outcomes: HashMap<SuggestionId, FinalLabel> = HashMap::new();
    for rec in records {
        if let TraceEventKind::Outcome(outcome) = &rec.kind {
            match outcome {
                Outcome::UndoneAfterAccept { suggestion_id, .. } => {
                    outcomes.insert(*suggestion_id, FinalLabel::Negative);
                }
                Outcome::Rejected { suggestion_id, .. }
                | Outcome::Ignored { suggestion_id, .. } => {
                    outcomes.entry(*suggestion_id).or_insert(FinalLabel::Negative);
                }
                Outcome::Accepted { suggestion_id, .. } => {
                    outcomes.entry(*suggestion_id).or_insert(FinalLabel::Positive);
                }
                Outcome::PartiallyAccepted {
                    suggestion_id,
                    accepted_chars,
                    ..
                } => {
                    let lbl = if *accepted_chars > 0 {
                        FinalLabel::Positive
                    } else {
                        FinalLabel::Negative
                    };
                    outcomes.entry(*suggestion_id).or_insert(lbl);
                }
                Outcome::Shown { .. } => {}
            }
        }
    }

    // Second pass: reconstruct document text snapshots and capture shown suggestions with context.
    let mut docs: HashMap<DocumentUri, Document> = HashMap::new();
    let mut prev_docs: HashMap<DocumentUri, String> = HashMap::new();
    let mut last_request_prompt: Option<String> = None;
    let mut captured: Vec<CapturedSuggestion> = Vec::new();
    let mut skipped_records = 0usize;

    for rec in records {
        match &rec.kind {
            TraceEventKind::DocOpen {
                uri,
                language_id,
                version,
                ..
            } => {
                if is_uri_ignored(uri, &ignore) {
                    skipped_records += 1;
                    continue;
                }
                docs.insert(
                    uri.clone(),
                    Document::new(uri.clone(), None, language_id.clone(), *version, ""),
                );
                prev_docs.insert(uri.clone(), String::new());
            }
            TraceEventKind::DocChange {
                uri,
                version,
                delta,
                ..
            } => {
                if is_uri_ignored(uri, &ignore) {
                    skipped_records += 1;
                    continue;
                }
                let doc = docs.entry(uri.clone()).or_insert_with(|| {
                    Document::new(uri.clone(), None, "rust", *version - 1, "")
                });
                let before_snapshot = doc.text();
                if delta.byte_range.end.0 > doc.len_bytes() {
                    let missing = delta.byte_range.end.0 - doc.len_bytes();
                    let pad = " ".repeat(missing);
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
                prev_docs.insert(uri.clone(), before_snapshot);
            }
            TraceEventKind::Request {
                prompt_redacted, ..
            } => {
                last_request_prompt = prompt_redacted.clone();
            }
            TraceEventKind::SuggestionShown { suggestion, .. } => {
                if is_uri_ignored(&suggestion.uri, &ignore) {
                    skipped_records += 1;
                    continue;
                }
                let current_file = docs
                    .get(&suggestion.uri)
                    .map(Document::text)
                    .unwrap_or_default();
                let original_file = prev_docs
                    .get(&suggestion.uri)
                    .cloned()
                    .unwrap_or_else(|| current_file.clone());
                captured.push(CapturedSuggestion {
                    suggestion: suggestion.clone(),
                    ts_ms: rec.ts_ms,
                    original_file,
                    current_file,
                    prompt_text: last_request_prompt.clone(),
                });
            }
            _ => {}
        }
    }

    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| EvalError::io(parent.display().to_string(), e))?;
        }
    }
    let file =
        File::create(out_path).map_err(|e| EvalError::io(out_path.display().to_string(), e))?;
    let mut writer = BufWriter::new(file);

    let mut examples_exported = 0usize;
    let mut positive_examples = 0usize;
    let mut negative_examples = 0usize;

    for item in captured {
        let Some(label) = outcomes.get(&item.suggestion.id).copied() else {
            skipped_records += 1;
            continue;
        };

        let cur_doc = Document::new(
            item.suggestion.uri.clone(),
            None,
            "text",
            item.suggestion.base_version,
            &item.current_file,
        );
        let updated_text = match label {
            FinalLabel::Positive => apply_suggestion_to_doc_clone(&cur_doc, &item.suggestion)
                .map(|d| d.text())
                .unwrap_or_else(|| apply_fallback_patches(&item.current_file, &item.suggestion)),
            FinalLabel::Negative => item.current_file.clone(),
        };

        let orig_redacted = secret_guard.redact_for_trace(&item.original_file);
        let curr_redacted = secret_guard.redact_for_trace(&item.current_file);
        let upd_redacted = secret_guard.redact_for_trace(&updated_text);
        let label_str = match label {
            FinalLabel::Positive => {
                positive_examples += 1;
                "edit"
            }
            FinalLabel::Negative => {
                negative_examples += 1;
                "no_edit"
            }
        };

        match format {
            ExportFormat::Zeta => {
                let prompt = item
                    .prompt_text
                    .as_deref()
                    .map(|p| secret_guard.redact_for_trace(p))
                    .unwrap_or_else(|| {
                        format!(
                            "### User Excerpt:\n```{}\n<|editable_region_start|>\n<span id=\"1\">\n{}\n</span>\n<|editable_region_end|>\n```\n",
                            item.suggestion.uri, curr_redacted
                        )
                    });
                let completion = match label {
                    FinalLabel::Positive => {
                        let new_body = item
                            .suggestion
                            .patches
                            .iter()
                            .map(|p| secret_guard.redact_for_trace(&p.new_text))
                            .collect::<Vec<_>>()
                            .join("\n");
                        format!("<span id=\"1\">\n{new_body}\n</span>")
                    }
                    FinalLabel::Negative => "NO_EDIT".to_owned(),
                };
                let row = ZetaExportRow {
                    prompt,
                    completion,
                    label: label_str.to_owned(),
                    uri: item.suggestion.uri.to_string(),
                    suggestion_id: item.suggestion.id.0,
                    ts_ms: item.ts_ms,
                };
                serde_json::to_writer(&mut writer, &row)?;
                writeln!(writer).map_err(|e| EvalError::io(out_path.display().to_string(), e))?;
            }
            ExportFormat::Sweep => {
                let row = SweepExportRow {
                    original_file: orig_redacted,
                    current_file: curr_redacted,
                    updated_file: upd_redacted,
                    label: label_str.to_owned(),
                    uri: item.suggestion.uri.to_string(),
                    suggestion_id: item.suggestion.id.0,
                    ts_ms: item.ts_ms,
                };
                serde_json::to_writer(&mut writer, &row)?;
                writeln!(writer).map_err(|e| EvalError::io(out_path.display().to_string(), e))?;
            }
        }
        examples_exported += 1;
    }

    writer
        .flush()
        .map_err(|e| EvalError::io(out_path.display().to_string(), e))?;

    Ok(ExportStats {
        format,
        total_records_read: records.len(),
        examples_exported,
        positive_examples,
        negative_examples,
        skipped_records,
        output_path: out_path.to_path_buf(),
    })
}

/// Generates a reproducible LoRA fine-tuning YAML + shell recipe for open next-edit models
/// (`Zeta 2.1` or `Sweep 1.5B–7B`) using the exported dataset at `dataset_path`.
pub fn generate_lora_recipe(format: ExportFormat, dataset_path: &Path) -> String {
    let ds = dataset_path.display();
    match format {
        ExportFormat::Zeta => format!(
            r#"# Reproducible LoRA Fine-Tuning Recipe for Zeta 2.1 (Marker-Span Next-Edit)
# Dataset: {ds} (prompt / marker-span completion + explicit NO_EDIT negatives)

# --- axolotl / peft config (zeta_lora.yaml) ---
base_model: Qwen/Qwen2.5-Coder-3B
model_type: Qwen2ForCausalLM
tokenizer_type: AutoTokenizer

load_in_4bit: false
bf16: auto
sequence_len: 4096
sample_packing: true
eval_sample_packing: false

datasets:
  - path: {ds}
    type: completion
    field_prompt: prompt
    field_completion: completion

adapter: lora
lora_r: 32
lora_alpha: 64
lora_dropout: 0.05
lora_target_linear: true

learning_rate: 1.5e-4
lr_scheduler: cosine
warmup_ratio: 0.05
num_epochs: 3
micro_batch_size: 4
gradient_accumulation_steps: 4
output_dir: ./outputs/tabd-zeta-lora

# --- Launch command ---
# accelerate launch -m axolotl.cli.train zeta_lora.yaml
# After merge, convert to GGUF and configure tabd:
#   [fast]
#   adapter = "llamacpp-infill" # or "ollama"
#   format = "zeta2_1"
"#
        ),
        ExportFormat::Sweep => format!(
            r#"# Reproducible LoRA Fine-Tuning Recipe for Sweep 1.5B-7B (File-Triple Next-Edit)
# Dataset: {ds} (original_file / current_file / updated_file + label)

# --- axolotl / peft config (sweep_lora.yaml) ---
base_model: sweepai/sweep-next-edit-1.5b # or Qwen/Qwen2.5-Coder-7B
model_type: Qwen2ForCausalLM
tokenizer_type: AutoTokenizer

load_in_4bit: false
bf16: auto
sequence_len: 8192
sample_packing: false

datasets:
  - path: {ds}
    type: alpaca
    prompt_template: |
      <|file_sep|>original_file
      {{original_file}}
      <|file_sep|>current_file
      {{current_file}}
      <|file_sep|>updated_file
    completion_field: updated_file

adapter: lora
lora_r: 32
lora_alpha: 64
lora_dropout: 0.05
lora_target_linear: true

learning_rate: 1.0e-4
lr_scheduler: cosine
warmup_ratio: 0.05
num_epochs: 3
micro_batch_size: 2
gradient_accumulation_steps: 8
output_dir: ./outputs/tabd-sweep-lora

# --- Launch command ---
# accelerate launch -m axolotl.cli.train sweep_lora.yaml
# After merge, serve via llama.cpp / vLLM / Ollama and configure tabd:
#   [fast]
#   adapter = "ollama"
#   format = "sweep"
"#
        ),
    }
}

fn is_uri_ignored(uri: &DocumentUri, ignore: &IgnorePolicy) -> bool {
    uri_to_path(uri).is_some_and(|p| ignore.is_path_ignored(&p).is_some())
}

fn apply_fallback_patches(text: &str, s: &Suggestion) -> String {
    let mut out = text.to_owned();
    let mut patches = s.patches.clone();
    patches.sort_by_key(|p| std::cmp::Reverse(p.byte_range.start.0));
    for p in patches {
        let start = p.byte_range.start.0.min(out.len());
        let end = p.byte_range.end.0.min(out.len()).max(start);
        if out.is_char_boundary(start) && out.is_char_boundary(end) {
            out.replace_range(start..end, &p.new_text);
        }
    }
    out
}

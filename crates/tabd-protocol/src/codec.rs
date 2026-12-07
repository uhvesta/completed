//! Boundary translation between internal UTF-8 byte coordinates (`ByteOffset`, `ByteRange`)
//! and negotiated LSP wire coordinates (`LineCol`, `LspRange`, `LspPosition`).

use std::fs;

use tabd_core::{
    ByteOffset, ByteRange, Document, LineCol, Plan, PositionEncoding, PositionError, Suggestion,
};
use tabd_engine::{uri_to_path, DocumentStore};

use crate::messages::{
    InlineCompletionItem, InlineCompletionList, LspPosition, LspRange, LspTextRange, WirePatch,
    WirePlan, WirePlanStep, WireSuggestion,
};

/// Negotiates [`PositionEncoding`] from the client's `capabilities.general.positionEncodings`
/// preference list, defaulting to [`PositionEncoding::Utf16`] per LSP 3.17/3.18.
pub fn negotiate_position_encoding(client_encodings: Option<&[String]>) -> PositionEncoding {
    let Some(list) = client_encodings else {
        return PositionEncoding::Utf16;
    };
    for enc in list {
        match enc.trim().to_ascii_lowercase().as_str() {
            "utf-8" | "utf8" => return PositionEncoding::Utf8,
            "utf-16" | "utf16" => return PositionEncoding::Utf16,
            "utf-32" | "utf32" => return PositionEncoding::Utf32,
            _ => {}
        }
    }
    PositionEncoding::Utf16
}

/// Returns the canonical LSP string name for a [`PositionEncoding`].
pub const fn position_encoding_to_lsp(enc: PositionEncoding) -> &'static str {
    match enc {
        PositionEncoding::Utf8 => "utf-8",
        PositionEncoding::Utf16 => "utf-16",
        PositionEncoding::Utf32 => "utf-32",
    }
}

/// Converts a standard LSP `{ line, character }` position into [`LineCol`].
pub const fn lsp_pos_to_line_col(pos: LspPosition) -> LineCol {
    LineCol::new(pos.line, pos.character)
}

/// Converts a [`LineCol`] into a standard LSP `{ line, character }` position.
pub const fn line_col_to_lsp_pos(lc: LineCol) -> LspPosition {
    LspPosition::new(lc.line, lc.col)
}

/// Converts a standard LSP range `{ start, end }` into `(LineCol, LineCol)`.
pub const fn lsp_text_range_to_line_cols(range: LspTextRange) -> (LineCol, LineCol) {
    (
        lsp_pos_to_line_col(range.start),
        lsp_pos_to_line_col(range.end),
    )
}

/// Converts a wire [`LineCol`] in `enc` to a UTF-8 [`ByteOffset`] within `doc`.
pub fn line_col_to_byte_offset(
    doc: &Document,
    pos: LineCol,
    enc: PositionEncoding,
) -> Result<ByteOffset, PositionError> {
    doc.to_byte_offset(pos, enc)
}

/// Converts a UTF-8 [`ByteOffset`] within `doc` to a wire [`LineCol`] in `enc`.
pub fn byte_offset_to_line_col(
    doc: &Document,
    offset: ByteOffset,
    enc: PositionEncoding,
) -> LineCol {
    doc.from_byte_offset(offset, enc)
}

/// Converts a wire [`LspRange`] in `enc` to a UTF-8 [`ByteRange`] within `doc`.
pub fn lsp_range_to_byte_range(
    doc: &Document,
    range: LspRange,
    enc: PositionEncoding,
) -> Result<ByteRange, PositionError> {
    let start = doc.to_byte_offset(range.start, enc)?;
    let end = doc.to_byte_offset(range.end, enc)?;
    if start > end {
        return Err(PositionError::InvalidRange {
            start: range.start,
            end: range.end,
        });
    }
    Ok(ByteRange::new(start, end))
}

/// Converts a UTF-8 [`ByteRange`] within `doc` to a wire [`LspRange`] in `enc`.
pub fn byte_range_to_lsp_range(
    doc: &Document,
    range: ByteRange,
    enc: PositionEncoding,
) -> LspRange {
    LspRange::new(
        doc.from_byte_offset(range.start, enc),
        doc.from_byte_offset(range.end, enc),
    )
}

/// Converts a UTF-8 [`ByteRange`] within `doc` to a standard LSP [`LspTextRange`] in `enc`.
pub fn byte_range_to_lsp_text_range(
    doc: &Document,
    range: ByteRange,
    enc: PositionEncoding,
) -> LspTextRange {
    let r = byte_range_to_lsp_range(doc, range, enc);
    LspTextRange::new(line_col_to_lsp_pos(r.start), line_col_to_lsp_pos(r.end))
}

/// Converts an internal [`Suggestion`] into a [`WireSuggestion`] using `doc` and `enc`.
pub fn suggestion_to_wire(
    suggestion: &Suggestion,
    doc: &Document,
    enc: PositionEncoding,
) -> WireSuggestion {
    let patches = suggestion
        .patches
        .iter()
        .map(|p| WirePatch {
            range: byte_range_to_lsp_range(doc, p.byte_range, enc),
            old_text: p.old_text.clone(),
            new_text: p.new_text.clone(),
            word_segments: p.word_segments.clone(),
        })
        .collect();

    let cursor_target = suggestion
        .cursor_target
        .map(|offset| doc.from_byte_offset(offset, enc));

    WireSuggestion {
        id: suggestion.id,
        kind: suggestion.kind,
        presentation: suggestion.presentation,
        uri: suggestion.uri.clone(),
        base_version: suggestion.base_version,
        patches,
        cursor_target,
        tier: suggestion.tier,
        origin: suggestion.origin,
        accept_prob: suggestion.accept_prob,
        safety_flags: suggestion.safety_flags.clone(),
        plan_ref: suggestion.plan_ref,
        created_ts_ms: suggestion.created_ts_ms,
    }
}

/// Converts an internal [`Plan`] into a [`WirePlan`], resolving coordinates for both open
/// documents in `store` and unopened disk files.
pub fn plan_to_wire(plan: &Plan, store: &dyn DocumentStore, enc: PositionEncoding) -> WirePlan {
    let steps = plan
        .steps
        .iter()
        .map(|step| {
            let open_doc = store.get(&step.uri);
            let is_unopened = open_doc.is_none();
            let wire_suggestion = if let Some(doc) = open_doc {
                suggestion_to_wire(&step.suggestion, doc, enc)
            } else if let Some(disk_doc) = load_unopened_doc(&step.uri, step.suggestion.base_version)
            {
                suggestion_to_wire(&step.suggestion, &disk_doc, enc)
            } else {
                fallback_wire_suggestion(&step.suggestion, step.anchor.approx_line)
            };

            WirePlanStep {
                step_index: step.step_index,
                uri: step.uri.clone(),
                approx_line: step.anchor.approx_line,
                is_unopened,
                suggestion: wire_suggestion,
                status: step.status,
            }
        })
        .collect();

    WirePlan {
        id: plan.id,
        origin_event_id: plan.origin_event_id,
        steps,
        cursor_idx: plan.cursor_idx,
        consecutive_rejects: plan.consecutive_rejects,
        created_ts_ms: plan.created_ts_ms,
    }
}

/// Converts a [`Suggestion`] into an LSP 3.18 [`InlineCompletionList`] for ghost-text fallback.
pub fn suggestion_to_inline_completion(
    suggestion: &Suggestion,
    doc: &Document,
    enc: PositionEncoding,
) -> InlineCompletionList {
    let items = suggestion
        .patches
        .iter()
        .map(|patch| InlineCompletionItem {
            insert_text: patch.new_text.clone(),
            range: Some(byte_range_to_lsp_text_range(doc, patch.byte_range, enc)),
            filter_text: None,
        })
        .collect();
    InlineCompletionList { items }
}

fn load_unopened_doc(uri: &tabd_core::DocumentUri, version: i64) -> Option<Document> {
    let path = uri_to_path(uri)?;
    let text = fs::read_to_string(&path).ok()?;
    Some(Document::new(uri.clone(), Some(path), "", version, &text))
}

fn fallback_wire_suggestion(suggestion: &Suggestion, approx_line: u32) -> WireSuggestion {
    let approx_pos = LineCol::new(approx_line, 0);
    let patches = suggestion
        .patches
        .iter()
        .map(|p| WirePatch {
            range: LspRange::new(approx_pos, approx_pos),
            old_text: p.old_text.clone(),
            new_text: p.new_text.clone(),
            word_segments: p.word_segments.clone(),
        })
        .collect();

    WireSuggestion {
        id: suggestion.id,
        kind: suggestion.kind,
        presentation: suggestion.presentation,
        uri: suggestion.uri.clone(),
        base_version: suggestion.base_version,
        patches,
        cursor_target: suggestion.cursor_target.map(|_| approx_pos),
        tier: suggestion.tier,
        origin: suggestion.origin,
        accept_prob: suggestion.accept_prob,
        safety_flags: suggestion.safety_flags.clone(),
        plan_ref: suggestion.plan_ref,
        created_ts_ms: suggestion.created_ts_ms,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tabd_core::{
        ContentAnchor, DocumentUri, ModelTier, PlanId, PlanStep, PresentationMode, StepStatus,
        SuggestionId, SuggestionKind, SuggestionOrigin, TextPatch,
    };
    use tabd_engine::SessionState;

    fn sample_doc() -> Document {
        // Line 0: "let c = '🦀';\n"
        // '🦀' sits at bytes 9..13, UTF-16 cols 9..11, UTF-32 cols 9..10
        Document::new(
            DocumentUri::from("file:///main.rs"),
            None,
            "rust",
            1,
            "let c = '🦀';\nlet next = 1;\n",
        )
    }

    #[test]
    fn encoding_negotiation_defaults_and_honors_client_order() {
        assert_eq!(negotiate_position_encoding(None), PositionEncoding::Utf16);
        assert_eq!(
            negotiate_position_encoding(Some(&[])),
            PositionEncoding::Utf16
        );
        assert_eq!(
            negotiate_position_encoding(Some(&["utf-8".into(), "utf-16".into()])),
            PositionEncoding::Utf8
        );
        assert_eq!(
            negotiate_position_encoding(Some(&["utf-32".into()])),
            PositionEncoding::Utf32
        );
        assert_eq!(position_encoding_to_lsp(PositionEncoding::Utf16), "utf-16");
    }

    #[test]
    fn boundary_roundtrip_utf16_utf8_utf32_with_emoji() {
        let doc = sample_doc();
        // Byte offset right after "'🦀';" -> "let c = '🦀';" is 15 bytes:
        // "let c = '" (9) + "🦀" (4) + "';" (2) = 15
        let byte_range = ByteRange::new(ByteOffset(13), ByteOffset(15));

        let r16 = byte_range_to_lsp_range(&doc, byte_range, PositionEncoding::Utf16);
        assert_eq!(r16.start, LineCol::new(0, 11));
        assert_eq!(r16.end, LineCol::new(0, 13));
        assert_eq!(
            lsp_range_to_byte_range(&doc, r16, PositionEncoding::Utf16).unwrap(),
            byte_range
        );

        let r8 = byte_range_to_lsp_range(&doc, byte_range, PositionEncoding::Utf8);
        assert_eq!(r8.start, LineCol::new(0, 13));
        assert_eq!(r8.end, LineCol::new(0, 15));

        let r32 = byte_range_to_lsp_range(&doc, byte_range, PositionEncoding::Utf32);
        assert_eq!(r32.start, LineCol::new(0, 10));
        assert_eq!(r32.end, LineCol::new(0, 12));
    }

    #[test]
    fn suggestion_and_plan_to_wire_convert_open_and_unopened_steps() {
        let doc = sample_doc();
        let mut session = SessionState::new(PositionEncoding::Utf16, 8);
        session.open_document(
            doc.uri.clone(),
            None,
            "rust",
            1,
            &doc.text(),
        );

        let suggestion = Suggestion {
            id: SuggestionId(7),
            kind: SuggestionKind::Edit,
            presentation: PresentationMode::InlineDiff,
            uri: doc.uri.clone(),
            base_version: 1,
            base_sha256: doc.sha256,
            patches: vec![TextPatch {
                byte_range: ByteRange::new(ByteOffset(14), ByteOffset(15)),
                old_text: ";".into(),
                new_text: " // crab\n".into(),
                word_segments: vec![" // crab".into()],
            }],
            cursor_target: Some(ByteOffset(15)),
            tier: ModelTier::Fast,
            origin: SuggestionOrigin::Fresh,
            accept_prob: Some(0.9),
            safety_flags: vec![],
            plan_ref: Some((PlanId(1), 0, 2)),
            created_ts_ms: 100,
        };

        let wire = suggestion_to_wire(&suggestion, &doc, PositionEncoding::Utf16);
        assert_eq!(wire.patches[0].range.start, LineCol::new(0, 12));
        assert_eq!(wire.patches[0].range.end, LineCol::new(0, 13));
        assert_eq!(wire.cursor_target, Some(LineCol::new(0, 13)));

        let plan = Plan {
            id: PlanId(1),
            origin_event_id: 1,
            steps: vec![
                PlanStep {
                    step_index: 0,
                    uri: doc.uri.clone(),
                    anchor: ContentAnchor {
                        target_lines: vec!["let c = '🦀';".into()],
                        context_before: vec![],
                        context_after: vec![],
                        approx_line: 0,
                    },
                    unopened_file_hash: None,
                    suggestion: suggestion.clone(),
                    status: StepStatus::Active,
                },
                PlanStep {
                    step_index: 1,
                    uri: DocumentUri::from("file:///nonexistent_unopened_xyz.rs"),
                    anchor: ContentAnchor {
                        target_lines: vec!["fn f() {}".into()],
                        context_before: vec![],
                        context_after: vec![],
                        approx_line: 12,
                    },
                    unopened_file_hash: Some([0; 32]),
                    suggestion: Suggestion {
                        uri: DocumentUri::from("file:///nonexistent_unopened_xyz.rs"),
                        ..suggestion
                    },
                    status: StepStatus::Pending,
                },
            ],
            cursor_idx: 0,
            consecutive_rejects: 0,
            created_ts_ms: 100,
        };

        let wire_plan = plan_to_wire(&plan, &session, PositionEncoding::Utf16);
        assert_eq!(wire_plan.steps.len(), 2);
        assert!(!wire_plan.steps[0].is_unopened);
        assert_eq!(wire_plan.steps[0].suggestion.patches[0].range.start, LineCol::new(0, 12));
        assert!(wire_plan.steps[1].is_unopened);
        assert_eq!(wire_plan.steps[1].approx_line, 12);
    }
}

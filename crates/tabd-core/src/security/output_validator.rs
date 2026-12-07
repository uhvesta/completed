//! Output bounds and structural validation for model-emitted edits.

use thiserror::Error;

use crate::document::{ByteRange, DocumentUri};
use crate::types::{Suggestion, TextPatch};

/// An offered editable byte range within a specific document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfferedRange {
    pub uri: DocumentUri,
    pub byte_range: ByteRange,
}

impl OfferedRange {
    /// Creates a new `OfferedRange`.
    pub const fn new(uri: DocumentUri, byte_range: ByteRange) -> Self {
        Self { uri, byte_range }
    }
}

/// Rejection reasons emitted by [`OutputValidator`].
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum OutputValidationError {
    #[error("suggestion for {uri} contains no patches and no cursor target")]
    EmptySuggestion { uri: DocumentUri },

    #[error("patch range [{start}, {end}) in {uri} falls outside all offered spans")]
    PatchOutsideOfferedSpan {
        uri: DocumentUri,
        start: usize,
        end: usize,
    },

    #[error("patch in {uri} has inverted byte range [{start}, {end})")]
    InvertedByteRange {
        uri: DocumentUri,
        start: usize,
        end: usize,
    },

    #[error("patch text contains disallowed control byte 0x{byte:02x}")]
    InvalidControlChar { byte: u8 },

    #[error("patch text contains forbidden file or command directive: {directive}")]
    ForbiddenDirective { directive: &'static str },
}

/// Validates that emitted suggestions stay strictly inside offered byte ranges,
/// contain no NUL/invalid control characters, and cannot name new files or commands.
#[derive(Debug, Default, Clone, Copy)]
pub struct OutputValidator;

/// File-creation / patch-framing / command-execution directives that model output
/// must never inject inside an offered span.
const FORBIDDEN_DIRECTIVES: &[&str] = &[
    "*** Add File:",
    "*** Update File:",
    "*** Delete File:",
    "diff --git ",
    "<|file_sep|>",
    "<|editable_region_start|>",
    "<|editable_region_end|>",
];

impl OutputValidator {
    /// Creates a new `OutputValidator`.
    pub const fn new() -> Self {
        Self
    }

    /// Validates all patches of `suggestion` against `offered` ranges.
    pub fn validate_suggestion(
        &self,
        suggestion: &Suggestion,
        offered: &[OfferedRange],
    ) -> Result<(), OutputValidationError> {
        if suggestion.patches.is_empty() && suggestion.cursor_target.is_none() {
            return Err(OutputValidationError::EmptySuggestion {
                uri: suggestion.uri.clone(),
            });
        }

        for patch in &suggestion.patches {
            self.validate_patch(&suggestion.uri, patch, offered)?;
        }

        Ok(())
    }

    /// Validates a single [`TextPatch`] against `offered` ranges and text safety rules.
    pub fn validate_patch(
        &self,
        uri: &DocumentUri,
        patch: &TextPatch,
        offered: &[OfferedRange],
    ) -> Result<(), OutputValidationError> {
        if patch.byte_range.start > patch.byte_range.end {
            return Err(OutputValidationError::InvertedByteRange {
                uri: uri.clone(),
                start: patch.byte_range.start.0,
                end: patch.byte_range.end.0,
            });
        }

        let within_offered = offered
            .iter()
            .any(|span| &span.uri == uri && span.byte_range.contains_range(&patch.byte_range));
        if !within_offered {
            return Err(OutputValidationError::PatchOutsideOfferedSpan {
                uri: uri.clone(),
                start: patch.byte_range.start.0,
                end: patch.byte_range.end.0,
            });
        }

        self.validate_text(&patch.new_text)
    }

    /// Checks replacement text for disallowed control bytes and file/command directives.
    pub fn validate_text(&self, text: &str) -> Result<(), OutputValidationError> {
        for &b in text.as_bytes() {
            if b == 0 || ((b < 0x20 || b == 0x7F) && !matches!(b, b'\n' | b'\r' | b'\t')) {
                return Err(OutputValidationError::InvalidControlChar { byte: b });
            }
        }

        for line in text.lines() {
            let trimmed = line.trim_start();
            for &directive in FORBIDDEN_DIRECTIVES {
                if trimmed.starts_with(directive) || line.contains(directive) {
                    return Err(OutputValidationError::ForbiddenDirective { directive });
                }
            }
            if trimmed.starts_with("+++ b/") || trimmed.starts_with("--- a/") {
                return Err(OutputValidationError::ForbiddenDirective {
                    directive: "unified diff file header",
                });
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::ByteOffset;
    use crate::types::{ModelTier, PresentationMode, SuggestionId, SuggestionKind, SuggestionOrigin};

    fn make_suggestion(uri: &str, start: usize, end: usize, new_text: &str) -> Suggestion {
        Suggestion {
            id: SuggestionId(1),
            kind: SuggestionKind::Edit,
            presentation: PresentationMode::InlineDiff,
            uri: DocumentUri::from(uri),
            base_version: 1,
            base_sha256: [0; 32],
            patches: vec![TextPatch {
                byte_range: ByteRange::new(ByteOffset(start), ByteOffset(end)),
                old_text: "old".into(),
                new_text: new_text.into(),
                word_segments: vec![],
            }],
            cursor_target: None,
            tier: ModelTier::Fast,
            origin: SuggestionOrigin::Fresh,
            accept_prob: None,
            safety_flags: vec![],
            plan_ref: None,
            created_ts_ms: 0,
        }
    }

    #[test]
    fn validates_within_offered_span_and_rejects_out_of_bounds() {
        let v = OutputValidator::new();
        let offered = vec![OfferedRange::new(
            DocumentUri::from("file:///a.rs"),
            ByteRange::new(ByteOffset(10), ByteOffset(50)),
        )];

        let ok = make_suggestion("file:///a.rs", 12, 30, "let x = 1;\n\tlet y = 2;\r\n");
        assert!(v.validate_suggestion(&ok, &offered).is_ok());

        let oob = make_suggestion("file:///a.rs", 5, 30, "bad");
        assert!(matches!(
            v.validate_suggestion(&oob, &offered),
            Err(OutputValidationError::PatchOutsideOfferedSpan { .. })
        ));

        let wrong_uri = make_suggestion("file:///b.rs", 12, 30, "bad");
        assert!(matches!(
            v.validate_suggestion(&wrong_uri, &offered),
            Err(OutputValidationError::PatchOutsideOfferedSpan { .. })
        ));
    }

    #[test]
    fn rejects_nul_control_bytes_and_file_directives() {
        let v = OutputValidator::new();
        let offered = vec![OfferedRange::new(
            DocumentUri::from("file:///a.rs"),
            ByteRange::new(ByteOffset(0), ByteOffset(100)),
        )];

        let nul = make_suggestion("file:///a.rs", 0, 5, "abc\0def");
        assert_eq!(
            v.validate_suggestion(&nul, &offered),
            Err(OutputValidationError::InvalidControlChar { byte: 0 })
        );

        let esc = make_suggestion("file:///a.rs", 0, 5, "abc\x1b[31m");
        assert_eq!(
            v.validate_suggestion(&esc, &offered),
            Err(OutputValidationError::InvalidControlChar { byte: 0x1b })
        );

        let file_dir = make_suggestion("file:///a.rs", 0, 5, "*** Add File: evil.sh\nrm -rf /");
        assert!(matches!(
            v.validate_suggestion(&file_dir, &offered),
            Err(OutputValidationError::ForbiddenDirective { .. })
        ));

        let diff_hdr = make_suggestion("file:///a.rs", 0, 5, "--- a/foo\n+++ b/bar");
        assert!(matches!(
            v.validate_suggestion(&diff_hdr, &offered),
            Err(OutputValidationError::ForbiddenDirective { .. })
        ));
    }
}

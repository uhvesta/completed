//! Document representation, UTF-8/16/32 position codecs, and incremental edits.

use std::fmt;
use std::path::PathBuf;

use ropey::Rope;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

/// Negotiated LSP / editor column encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum PositionEncoding {
    Utf8,
    #[default]
    Utf16,
    Utf32,
}

/// Canonical `file://` document URI.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct DocumentUri(pub String);

impl DocumentUri {
    /// Creates a new `DocumentUri`.
    pub fn new(uri: impl Into<String>) -> Self {
        Self(uri.into())
    }

    /// Returns the URI string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DocumentUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for DocumentUri {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl From<String> for DocumentUri {
    fn from(value: String) -> Self {
        Self(value)
    }
}

/// Zero-based UTF-8 byte offset into a [`Document`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize)]
pub struct ByteOffset(pub usize);

/// Zero-based `(line, col)` position where `col` units match a [`PositionEncoding`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct LineCol {
    pub line: u32,
    pub col: u32,
}

impl LineCol {
    /// Creates a new `LineCol`.
    pub const fn new(line: u32, col: u32) -> Self {
        Self { line, col }
    }
}

/// Half-open UTF-8 byte range `[start, end)` within a [`Document`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct ByteRange {
    pub start: ByteOffset,
    pub end: ByteOffset,
}

impl ByteRange {
    /// Creates a new `ByteRange`.
    pub const fn new(start: ByteOffset, end: ByteOffset) -> Self {
        Self { start, end }
    }

    /// Returns the byte length of the range.
    pub const fn len(&self) -> usize {
        self.end.0.saturating_sub(self.start.0)
    }

    /// Returns `true` if the range is empty (`start >= end`).
    pub const fn is_empty(&self) -> bool {
        self.start.0 >= self.end.0
    }

    /// Returns `true` if `other` is completely contained within `self`.
    pub const fn contains_range(&self, other: &Self) -> bool {
        self.start.0 <= other.start.0 && other.end.0 <= self.end.0
    }
}

/// Half-open 0-based line range `[start_line, end_line_excl)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct LineRange {
    pub start_line: u32,
    pub end_line_excl: u32,
}

impl LineRange {
    /// Creates a new `LineRange`.
    pub const fn new(start_line: u32, end_line_excl: u32) -> Self {
        Self {
            start_line,
            end_line_excl,
        }
    }

    /// Number of lines covered by this range.
    pub const fn len(&self) -> u32 {
        self.end_line_excl.saturating_sub(self.start_line)
    }

    /// Returns `true` if the range covers zero lines.
    pub const fn is_empty(&self) -> bool {
        self.start_line >= self.end_line_excl
    }

    /// Returns `true` if `line` falls inside `[start_line, end_line_excl)`.
    pub const fn contains_line(&self, line: u32) -> bool {
        line >= self.start_line && line < self.end_line_excl
    }
}

/// Errors produced when converting or slicing document positions.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum PositionError {
    #[error("line {line} out of bounds (document has {line_count} lines)")]
    LineOutOfBounds { line: u32, line_count: usize },

    #[error("column {col} out of bounds on line {line} (max {max_col} in {encoding:?})")]
    ColOutOfBounds {
        line: u32,
        col: u32,
        max_col: usize,
        encoding: PositionEncoding,
    },

    #[error("UTF-16 column {col} on line {line} splits a surrogate pair")]
    InvalidSurrogateBoundary { line: u32, col: u32 },

    #[error("UTF-8 column {col} on line {line} does not fall on a character boundary")]
    InvalidUtf8Boundary { line: u32, col: u32 },

    #[error("invalid range: start {start:?} is after end {end:?}")]
    InvalidRange { start: LineCol, end: LineCol },

    #[error("byte range [{start}, {end}) out of bounds for document of {len_bytes} bytes")]
    ByteRangeOutOfBounds {
        start: usize,
        end: usize,
        len_bytes: usize,
    },
}

/// Result of applying an incremental or full-document change to a [`Document`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppliedDelta {
    pub byte_range: ByteRange,
    pub old_line_range: LineRange,
    pub new_line_range: LineRange,
    pub removed_text: String,
    pub inserted_text: String,
    pub cursor_hint: ByteOffset,
}

/// In-memory text document backed by `ropey::Rope` and a SHA-256 content digest.
#[derive(Debug, Clone)]
pub struct Document {
    pub uri: DocumentUri,
    pub path: Option<PathBuf>,
    pub language_id: String,
    pub version: i64,
    pub rope: Rope,
    pub sha256: [u8; 32],
}

impl Document {
    /// Creates a new `Document` from initial text and computes its SHA-256 hash.
    pub fn new(
        uri: DocumentUri,
        path: Option<PathBuf>,
        language_id: impl Into<String>,
        version: i64,
        text: &str,
    ) -> Self {
        let rope = Rope::from_str(text);
        let sha256 = hash_rope(&rope);
        Self {
            uri,
            path,
            language_id: language_id.into(),
            version,
            rope,
            sha256,
        }
    }

    /// Recomputes `self.sha256` from the current rope contents.
    pub fn recompute_sha256(&mut self) {
        self.sha256 = hash_rope(&self.rope);
    }

    /// Returns `self.sha256` encoded as lowercase hexadecimal.
    pub fn sha256_hex(&self) -> String {
        hex::encode(self.sha256)
    }

    /// Returns the full document text as an owned `String`.
    pub fn text(&self) -> String {
        self.rope.to_string()
    }

    /// Returns the total length of the document in UTF-8 bytes.
    pub fn len_bytes(&self) -> usize {
        self.rope.len_bytes()
    }

    /// Returns the number of lines in the rope.
    pub fn len_lines(&self) -> usize {
        self.rope.len_lines()
    }

    /// Returns the raw text of a single 0-based line (including its trailing newline if any).
    pub fn line_text(&self, line: u32) -> Option<String> {
        let idx = line as usize;
        if idx >= self.rope.len_lines() {
            return None;
        }
        Some(self.rope.line(idx).to_string())
    }

    /// Returns the concatenated text covering `range` (clamped to document line count).
    pub fn line_slice(&self, range: LineRange) -> String {
        let total = self.rope.len_lines();
        let start_line = (range.start_line as usize).min(total);
        let end_line = (range.end_line_excl as usize).min(total);
        if start_line >= end_line {
            return String::new();
        }
        let start_char = self.rope.line_to_char(start_line);
        let end_char = if end_line == total {
            self.rope.len_chars()
        } else {
            self.rope.line_to_char(end_line)
        };
        self.rope.slice(start_char..end_char).to_string()
    }

    /// Slices the document by a UTF-8 [`ByteRange`].
    pub fn slice_bytes(&self, range: ByteRange) -> Result<String, PositionError> {
        let len_bytes = self.rope.len_bytes();
        if range.start.0 > range.end.0 || range.end.0 > len_bytes {
            return Err(PositionError::ByteRangeOutOfBounds {
                start: range.start.0,
                end: range.end.0,
                len_bytes,
            });
        }
        Ok(self.rope.byte_slice(range.start.0..range.end.0).to_string())
    }

    /// Converts a `(line, col)` in `enc` to a UTF-8 [`ByteOffset`].
    pub fn to_byte_offset(
        &self,
        pos: LineCol,
        enc: PositionEncoding,
    ) -> Result<ByteOffset, PositionError> {
        let line_idx = pos.line as usize;
        let line_count = self.rope.len_lines();
        if line_idx >= line_count {
            return Err(PositionError::LineOutOfBounds {
                line: pos.line,
                line_count,
            });
        }

        let line_slice = self.rope.line(line_idx);
        let line_start_byte = self.rope.line_to_byte(line_idx);
        let col = pos.col as usize;

        let byte_in_line = match enc {
            PositionEncoding::Utf8 => {
                let max_col = line_slice.len_bytes();
                if col > max_col {
                    return Err(PositionError::ColOutOfBounds {
                        line: pos.line,
                        col: pos.col,
                        max_col,
                        encoding: enc,
                    });
                }
                let ch_idx = line_slice.byte_to_char(col);
                if line_slice.char_to_byte(ch_idx) != col {
                    return Err(PositionError::InvalidUtf8Boundary {
                        line: pos.line,
                        col: pos.col,
                    });
                }
                col
            }
            PositionEncoding::Utf16 => {
                let max_col = line_slice.len_utf16_cu();
                if col > max_col {
                    return Err(PositionError::ColOutOfBounds {
                        line: pos.line,
                        col: pos.col,
                        max_col,
                        encoding: enc,
                    });
                }
                let ch_idx = line_slice.utf16_cu_to_char(col);
                if line_slice.char_to_utf16_cu(ch_idx) != col {
                    return Err(PositionError::InvalidSurrogateBoundary {
                        line: pos.line,
                        col: pos.col,
                    });
                }
                line_slice.char_to_byte(ch_idx)
            }
            PositionEncoding::Utf32 => {
                let max_col = line_slice.len_chars();
                if col > max_col {
                    return Err(PositionError::ColOutOfBounds {
                        line: pos.line,
                        col: pos.col,
                        max_col,
                        encoding: enc,
                    });
                }
                line_slice.char_to_byte(col)
            }
        };

        Ok(ByteOffset(line_start_byte + byte_in_line))
    }

    /// Converts a UTF-8 [`ByteOffset`] into a `(line, col)` in `enc`.
    ///
    /// Out-of-bounds offsets are clamped to the end of the document, and mid-character
    /// byte offsets snap down to the enclosing Unicode scalar value boundary.
    pub fn from_byte_offset(&self, offset: ByteOffset, enc: PositionEncoding) -> LineCol {
        let clamped = offset.0.min(self.rope.len_bytes());
        let char_idx = self.rope.byte_to_char(clamped);
        let line_idx = self.rope.char_to_line(char_idx);
        let line_start_char = self.rope.line_to_char(line_idx);
        let col_char = char_idx - line_start_char;
        let line_slice = self.rope.line(line_idx);

        let col = match enc {
            PositionEncoding::Utf8 => line_slice.char_to_byte(col_char),
            PositionEncoding::Utf16 => line_slice.char_to_utf16_cu(col_char),
            PositionEncoding::Utf32 => col_char,
        };

        LineCol {
            line: line_idx as u32,
            col: col as u32,
        }
    }

    /// Applies an incremental (`Some((start, end))`) or full-document (`None`) edit,
    /// updating `version`, `rope`, and `sha256`.
    pub fn apply_change(
        &mut self,
        range: Option<(LineCol, LineCol)>,
        text: &str,
        new_version: i64,
        enc: PositionEncoding,
    ) -> Result<AppliedDelta, PositionError> {
        let (start_byte, end_byte, old_line_range) = match range {
            None => {
                let len_bytes = self.rope.len_bytes();
                let len_lines = self.rope.len_lines() as u32;
                (
                    ByteOffset(0),
                    ByteOffset(len_bytes),
                    LineRange::new(0, len_lines),
                )
            }
            Some((start_pos, end_pos)) => {
                let start_byte = self.to_byte_offset(start_pos, enc)?;
                let end_byte = self.to_byte_offset(end_pos, enc)?;
                if start_byte > end_byte {
                    return Err(PositionError::InvalidRange {
                        start: start_pos,
                        end: end_pos,
                    });
                }
                let start_line = self.rope.byte_to_line(start_byte.0) as u32;
                let end_line = self.rope.byte_to_line(end_byte.0) as u32;
                (
                    start_byte,
                    end_byte,
                    LineRange::new(start_line, end_line + 1),
                )
            }
        };

        let start_char = self.rope.byte_to_char(start_byte.0);
        let end_char = self.rope.byte_to_char(end_byte.0);
        let removed_text = self.rope.slice(start_char..end_char).to_string();

        if start_char < end_char {
            self.rope.remove(start_char..end_char);
        }
        if !text.is_empty() {
            self.rope.insert(start_char, text);
        }

        let new_end_byte = ByteOffset(start_byte.0 + text.len());
        let new_end_char = self.rope.byte_to_char(new_end_byte.0);
        let new_start_line = self.rope.char_to_line(start_char) as u32;
        let new_end_line = self.rope.char_to_line(new_end_char) as u32;
        let new_line_range = LineRange::new(new_start_line, new_end_line + 1);

        self.version = new_version;
        self.recompute_sha256();

        Ok(AppliedDelta {
            byte_range: ByteRange::new(start_byte, end_byte),
            old_line_range,
            new_line_range,
            removed_text,
            inserted_text: text.to_owned(),
            cursor_hint: new_end_byte,
        })
    }
}

/// Computes the SHA-256 digest across all chunks of a `Rope` without allocating a full `String`.
pub fn hash_rope(rope: &Rope) -> [u8; 32] {
    let mut hasher = Sha256::new();
    for chunk in rope.chunks() {
        hasher.update(chunk.as_bytes());
    }
    hasher.finalize().into()
}

/// Computes the SHA-256 digest of a byte slice.
pub fn hash_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(text: &str) -> Document {
        Document::new(DocumentUri::from("file:///test.rs"), None, "rust", 1, text)
    }

    #[test]
    fn utf16_utf8_utf32_surrogate_and_multibyte_conversions() {
        // Line 0: "a🦀é\n"
        // 'a': 1 byte, 1 UTF-16 CU, 1 char
        // '🦀': 4 bytes (1..5), 2 UTF-16 CUs (1..3), 1 char (1..2)
        // 'é': 2 bytes (5..7), 1 UTF-16 CU (3..4), 1 char (2..3)
        // '\n': 1 byte (7..8), 1 UTF-16 CU (4..5), 1 char (3..4)
        let d = doc("a🦀é\nxy");

        assert_eq!(
            d.to_byte_offset(LineCol::new(0, 0), PositionEncoding::Utf16)
                .unwrap(),
            ByteOffset(0)
        );
        assert_eq!(
            d.to_byte_offset(LineCol::new(0, 1), PositionEncoding::Utf16)
                .unwrap(),
            ByteOffset(1)
        );
        // Column 2 splits the surrogate pair of '🦀'
        assert_eq!(
            d.to_byte_offset(LineCol::new(0, 2), PositionEncoding::Utf16),
            Err(PositionError::InvalidSurrogateBoundary { line: 0, col: 2 })
        );
        // Column 3 is right after '🦀' (byte 5)
        assert_eq!(
            d.to_byte_offset(LineCol::new(0, 3), PositionEncoding::Utf16)
                .unwrap(),
            ByteOffset(5)
        );
        // Column 4 is right after 'é' (byte 7)
        assert_eq!(
            d.to_byte_offset(LineCol::new(0, 4), PositionEncoding::Utf16)
                .unwrap(),
            ByteOffset(7)
        );

        // UTF-32 counts scalar values
        assert_eq!(
            d.to_byte_offset(LineCol::new(0, 2), PositionEncoding::Utf32)
                .unwrap(),
            ByteOffset(5)
        );
        assert_eq!(
            d.to_byte_offset(LineCol::new(0, 3), PositionEncoding::Utf32)
                .unwrap(),
            ByteOffset(7)
        );

        // UTF-8 counts bytes and rejects mid-codepoint offsets
        assert_eq!(
            d.to_byte_offset(LineCol::new(0, 5), PositionEncoding::Utf8)
                .unwrap(),
            ByteOffset(5)
        );
        assert_eq!(
            d.to_byte_offset(LineCol::new(0, 2), PositionEncoding::Utf8),
            Err(PositionError::InvalidUtf8Boundary { line: 0, col: 2 })
        );

        // Reverse conversion on line 1
        assert_eq!(
            d.from_byte_offset(ByteOffset(5), PositionEncoding::Utf16),
            LineCol::new(0, 3)
        );
        assert_eq!(
            d.from_byte_offset(ByteOffset(5), PositionEncoding::Utf32),
            LineCol::new(0, 2)
        );
        assert_eq!(
            d.from_byte_offset(ByteOffset(5), PositionEncoding::Utf8),
            LineCol::new(0, 5)
        );
        assert_eq!(
            d.from_byte_offset(ByteOffset(9), PositionEncoding::Utf16),
            LineCol::new(1, 1)
        );
    }

    #[test]
    fn incremental_edits_and_sha256_update() {
        let mut d = doc("fn main() {\n    let x = \"🦀\";\n}\n");
        let orig_hash = d.sha256;

        // Replace `x` with `crab` on line 1 (UTF-16 col 8..9)
        let delta = d
            .apply_change(
                Some((LineCol::new(1, 8), LineCol::new(1, 9))),
                "crab",
                2,
                PositionEncoding::Utf16,
            )
            .unwrap();
        assert_eq!(delta.removed_text, "x");
        assert_eq!(delta.inserted_text, "crab");
        assert_eq!(delta.old_line_range, LineRange::new(1, 2));
        assert_eq!(delta.new_line_range, LineRange::new(1, 2));
        assert_eq!(d.version, 2);
        assert_ne!(d.sha256, orig_hash);
        assert_eq!(d.text(), "fn main() {\n    let crab = \"🦀\";\n}\n");
        assert_eq!(d.sha256, hash_bytes(d.text().as_bytes()));

        // Insert a multi-line edit after `"🦀"` (UTF-16: "    let crab = \"" is 16, 🦀 is 2, "\"" is 1, ";" is 1 -> col 20)
        let delta2 = d
            .apply_change(
                Some((LineCol::new(1, 20), LineCol::new(1, 20))),
                "\n    println!(\"{}\", crab);",
                3,
                PositionEncoding::Utf16,
            )
            .unwrap();
        assert_eq!(delta2.old_line_range, LineRange::new(1, 2));
        assert_eq!(delta2.new_line_range, LineRange::new(1, 3));
        assert_eq!(d.line_text(2).as_deref(), Some("    println!(\"{}\", crab);\n"));

        // Full document sync
        let delta3 = d
            .apply_change(None, "empty", 4, PositionEncoding::Utf16)
            .unwrap();
        assert_eq!(delta3.inserted_text, "empty");
        assert_eq!(d.text(), "empty");
        assert_eq!(d.version, 4);
        assert_eq!(d.sha256, hash_bytes(b"empty"));
    }

    #[test]
    fn out_of_bounds_and_invalid_range_errors() {
        let mut d = doc("hello\nworld");
        assert_eq!(
            d.to_byte_offset(LineCol::new(5, 0), PositionEncoding::Utf16),
            Err(PositionError::LineOutOfBounds {
                line: 5,
                line_count: 2
            })
        );
        assert_eq!(
            d.to_byte_offset(LineCol::new(1, 10), PositionEncoding::Utf32),
            Err(PositionError::ColOutOfBounds {
                line: 1,
                col: 10,
                max_col: 5,
                encoding: PositionEncoding::Utf32
            })
        );
        assert_eq!(
            d.apply_change(
                Some((LineCol::new(1, 2), LineCol::new(0, 1))),
                "x",
                2,
                PositionEncoding::Utf16
            ),
            Err(PositionError::InvalidRange {
                start: LineCol::new(1, 2),
                end: LineCol::new(0, 1)
            })
        );
        assert_eq!(d.line_slice(LineRange::new(0, 1)), "hello\n");
    }

    #[test]
    fn empty_document_crlf_and_eof_clamping() {
        let mut empty = doc("");
        assert_eq!(empty.len_bytes(), 0);
        assert_eq!(empty.len_lines(), 1);
        assert_eq!(
            empty
                .to_byte_offset(LineCol::new(0, 0), PositionEncoding::Utf16)
                .unwrap(),
            ByteOffset(0)
        );
        assert_eq!(
            empty.from_byte_offset(ByteOffset(999), PositionEncoding::Utf16),
            LineCol::new(0, 0)
        );

        let crlf = doc("ab\r\ncd");
        assert_eq!(
            crlf.to_byte_offset(LineCol::new(1, 1), PositionEncoding::Utf16)
                .unwrap(),
            ByteOffset(5)
        );
        assert!(matches!(
            crlf.slice_bytes(ByteRange::new(ByteOffset(0), ByteOffset(99))),
            Err(PositionError::ByteRangeOutOfBounds { .. })
        ));
        let _ = empty.apply_change(None, "hi", 2, PositionEncoding::Utf8).unwrap();
        assert_eq!(empty.sha256_hex().len(), 64);
    }
}

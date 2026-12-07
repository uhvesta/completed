//! Document store, cursor/editor context tracking, LRU recent files,
//! undo/redo & external edit classification, and unopened cross-file SHA-256 disk reads.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

use tabd_core::{
    hash_bytes, AppliedDelta, ByteOffset, ByteRange, DiagnosticItem, Document, DocumentUri,
    EditSource, IgnorePolicy, IgnoreReason, LineCol, LineRange, PositionEncoding, PositionError,
    Suggestion, SuggestionId,
};
use thiserror::Error;

/// Canonical read-only view of open documents and editor state for engine subsystems.
pub trait DocumentStore: Send + Sync {
    fn get(&self, uri: &DocumentUri) -> Option<&Document>;
    fn cursor(&self, uri: &DocumentUri) -> Option<ByteOffset>;
    fn multi_cursor_count(&self, uri: &DocumentUri) -> usize;
    fn is_completion_menu_open(&self, uri: &DocumentUri) -> bool;
    fn diagnostics_near(&self, uri: &DocumentUri, lines: LineRange) -> Vec<DiagnosticItem>;
    fn recent_files(&self) -> Vec<DocumentUri>;
}

/// Errors produced by [`SessionState`] operations and disk reads.
#[derive(Debug, Error)]
pub enum SessionError {
    #[error("document not open: {0}")]
    DocumentNotOpen(DocumentUri),

    #[error("position error: {0}")]
    Position(#[from] PositionError),

    #[error("invalid edit classification '{0}'")]
    InvalidClassification(String),

    #[error("file ignored by policy ({reason:?}): {path}")]
    IgnoredFile { path: String, reason: IgnoreReason },

    #[error("failed to read file {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("file {path} is not valid UTF-8: {source}")]
    Utf8 {
        path: String,
        #[source]
        source: std::string::FromUtf8Error,
    },
}

/// Per-document editor metadata tracked alongside the `Document` rope.
#[derive(Debug, Clone)]
pub struct DocumentMeta {
    pub cursor: Option<ByteOffset>,
    pub selection: Option<ByteRange>,
    pub visible_range: Option<LineRange>,
    pub multi_cursor_count: usize,
    pub completion_menu_open: bool,
    pub focused: bool,
    pub mode: Option<String>,
    pub diagnostics: Vec<DiagnosticItem>,
}

impl Default for DocumentMeta {
    fn default() -> Self {
        Self {
            cursor: None,
            selection: None,
            visible_range: None,
            multi_cursor_count: 1,
            completion_menu_open: false,
            focused: true,
            mode: None,
            diagnostics: Vec::new(),
        }
    }
}

/// Pending edit classification hint sent ahead of or for a specific document version.
#[derive(Debug, Clone)]
struct PendingClassification {
    version: Option<i64>,
    source: EditSource,
}

/// Snapshot of an accepted suggestion used to detect `Outcome::UndoneAfterAccept`.
#[derive(Debug, Clone)]
pub struct AcceptedEditRecord {
    pub suggestion_id: SuggestionId,
    pub uri: DocumentUri,
    pub pre_accept_sha256: [u8; 32],
    pub post_accept_sha256: [u8; 32],
    pub touched_lines: LineRange,
    pub ts_ms: u64,
}

/// Result of applying a document change in [`SessionState`].
#[derive(Debug, Clone)]
pub struct SessionChangeResult {
    pub doc_before: Document,
    pub delta: AppliedDelta,
    pub source: EditSource,
    pub undone_suggestion_id: Option<SuggestionId>,
}

/// Unopened file read result containing UTF-8 text and SHA-256 digest.
#[derive(Debug, Clone)]
pub struct DiskFileSnapshot {
    pub uri: DocumentUri,
    pub path: PathBuf,
    pub text: String,
    pub sha256: [u8; 32],
}

/// Central mutable editor session state implementing [`DocumentStore`].
#[derive(Debug)]
pub struct SessionState {
    docs: HashMap<DocumentUri, Document>,
    meta: HashMap<DocumentUri, DocumentMeta>,
    active_uri: Option<DocumentUri>,
    position_encoding: PositionEncoding,
    recent_ring: VecDeque<DocumentUri>,
    recent_limit: usize,
    pending_classifications: HashMap<DocumentUri, VecDeque<PendingClassification>>,
    accepted_history: VecDeque<AcceptedEditRecord>,
}

impl Default for SessionState {
    fn default() -> Self {
        Self::new(PositionEncoding::Utf16, 16)
    }
}

impl SessionState {
    /// Creates a new `SessionState` with the negotiated `position_encoding` and `recent_limit`.
    pub fn new(position_encoding: PositionEncoding, recent_limit: usize) -> Self {
        Self {
            docs: HashMap::new(),
            meta: HashMap::new(),
            active_uri: None,
            position_encoding,
            recent_ring: VecDeque::new(),
            recent_limit: recent_limit.max(1),
            pending_classifications: HashMap::new(),
            accepted_history: VecDeque::new(),
        }
    }

    pub fn position_encoding(&self) -> PositionEncoding {
        self.position_encoding
    }

    pub fn set_position_encoding(&mut self, enc: PositionEncoding) {
        self.position_encoding = enc;
    }

    pub fn active_uri(&self) -> Option<&DocumentUri> {
        self.active_uri.as_ref()
    }

    pub fn active_document(&self) -> Option<&Document> {
        self.active_uri.as_ref().and_then(|u| self.docs.get(u))
    }

    pub fn meta(&self, uri: &DocumentUri) -> Option<&DocumentMeta> {
        self.meta.get(uri)
    }

    pub fn open_uris(&self) -> Vec<DocumentUri> {
        self.docs.keys().cloned().collect()
    }

    pub fn all_diagnostics(&self) -> Vec<DiagnosticItem> {
        self.meta
            .values()
            .flat_map(|m| m.diagnostics.iter().cloned())
            .collect()
    }

    /// Opens or replaces a document in the session and promotes it in the recent-files LRU.
    pub fn open_document(
        &mut self,
        uri: DocumentUri,
        path: Option<PathBuf>,
        language_id: impl Into<String>,
        version: i64,
        text: &str,
    ) -> &Document {
        let resolved_path = path.or_else(|| uri_to_path(&uri));
        let doc = Document::new(uri.clone(), resolved_path, language_id, version, text);
        self.docs.insert(uri.clone(), doc);
        self.meta.entry(uri.clone()).or_default();
        self.active_uri = Some(uri.clone());
        self.touch_recent(&uri);
        self.docs.get(&uri).expect("document just inserted")
    }

    /// Closes a document and removes its transient metadata.
    pub fn close_document(&mut self, uri: &DocumentUri) -> bool {
        let removed = self.docs.remove(uri).is_some();
        self.meta.remove(uri);
        self.pending_classifications.remove(uri);
        if self.active_uri.as_ref() == Some(uri) {
            self.active_uri = self.recent_ring.iter().find(|u| self.docs.contains_key(*u)).cloned();
        }
        removed
    }

    /// Queues an undo/redo or external edit classification for `uri`.
    pub fn classify_next_edit(
        &mut self,
        uri: DocumentUri,
        version: Option<i64>,
        classification: &str,
    ) -> Result<EditSource, SessionError> {
        let source = match classification.trim().to_ascii_lowercase().as_str() {
            "undo" | "redo" | "undoredo" | "undo_redo" => EditSource::UndoRedo,
            "external" => EditSource::External,
            other => return Err(SessionError::InvalidClassification(other.to_owned())),
        };
        self.pending_classifications
            .entry(uri)
            .or_default()
            .push_back(PendingClassification { version, source });
        Ok(source)
    }

    /// Records an accepted suggestion so a subsequent `UndoRedo` reverting it can emit `UndoneAfterAccept`.
    pub fn record_accepted_suggestion(
        &mut self,
        suggestion: &Suggestion,
        pre_accept_sha256: [u8; 32],
        post_accept_sha256: [u8; 32],
        touched_lines: LineRange,
        ts_ms: u64,
    ) {
        if self.accepted_history.len() >= 32 {
            self.accepted_history.pop_front();
        }
        self.accepted_history.push_back(AcceptedEditRecord {
            suggestion_id: suggestion.id,
            uri: suggestion.uri.clone(),
            pre_accept_sha256,
            post_accept_sha256,
            touched_lines,
            ts_ms,
        });
    }

    /// Applies an incremental or full-text change to an open document.
    pub fn apply_change(
        &mut self,
        uri: &DocumentUri,
        range: Option<(LineCol, LineCol)>,
        text: &str,
        new_version: i64,
        source_override: Option<EditSource>,
    ) -> Result<SessionChangeResult, SessionError> {
        let enc = self.position_encoding;
        let doc = self
            .docs
            .get_mut(uri)
            .ok_or_else(|| SessionError::DocumentNotOpen(uri.clone()))?;
        let doc_before = doc.clone();
        let delta = doc.apply_change(range, text, new_version, enc)?;
        let post_sha = doc.sha256;

        let source = if let Some(s) = source_override {
            s
        } else {
            self.pop_classification(uri, new_version)
                .unwrap_or(EditSource::User)
        };

        // Update cursor hint if no explicit cursor update has arrived yet for this edit.
        let meta = self.meta.entry(uri.clone()).or_default();
        meta.cursor = Some(delta.cursor_hint);

        let undone_suggestion_id = if source == EditSource::UndoRedo {
            self.detect_undone_accept(uri, &doc_before.sha256, &post_sha, delta.old_line_range)
        } else {
            None
        };

        self.active_uri = Some(uri.clone());
        self.touch_recent(uri);

        Ok(SessionChangeResult {
            doc_before,
            delta,
            source,
            undone_suggestion_id,
        })
    }

    /// Updates cursor, selection, visible range, multi-cursor count, completion menu, focus, and mode.
    #[allow(clippy::too_many_arguments)]
    pub fn update_context(
        &mut self,
        uri: &DocumentUri,
        cursor: Option<LineCol>,
        selection: Option<(LineCol, LineCol)>,
        visible_range: Option<(LineCol, LineCol)>,
        multi_cursor_count: usize,
        completion_menu_open: bool,
        focused: bool,
        mode: Option<String>,
    ) -> Result<(), SessionError> {
        let enc = self.position_encoding;
        let doc = self
            .docs
            .get(uri)
            .ok_or_else(|| SessionError::DocumentNotOpen(uri.clone()))?;

        let cursor_byte = match cursor {
            Some(pos) => Some(doc.to_byte_offset(pos, enc)?),
            None => None,
        };
        let sel_bytes = match selection {
            Some((s, e)) => {
                let sb = doc.to_byte_offset(s, enc)?;
                let eb = doc.to_byte_offset(e, enc)?;
                Some(ByteRange::new(sb.min(eb), sb.max(eb)))
            }
            None => None,
        };
        let vis_lines = visible_range.map(|(s, e)| {
            let start = s.line.min(e.line);
            let end_excl = s.line.max(e.line).saturating_add(1);
            LineRange::new(start, end_excl)
        });

        let meta = self.meta.entry(uri.clone()).or_default();
        if cursor_byte.is_some() {
            meta.cursor = cursor_byte;
        }
        meta.selection = sel_bytes;
        if vis_lines.is_some() {
            meta.visible_range = vis_lines;
        }
        meta.multi_cursor_count = multi_cursor_count.max(1);
        meta.completion_menu_open = completion_menu_open;
        meta.focused = focused;
        if mode.is_some() {
            meta.mode = mode;
        }

        if focused {
            self.active_uri = Some(uri.clone());
            self.touch_recent(uri);
        }

        Ok(())
    }

    /// Replaces diagnostics for `uri`.
    pub fn set_diagnostics(&mut self, uri: &DocumentUri, diagnostics: Vec<DiagnosticItem>) {
        let meta = self.meta.entry(uri.clone()).or_default();
        meta.diagnostics = diagnostics;
    }

    /// Returns the line (0-based) of the current cursor in `uri`.
    pub fn cursor_line(&self, uri: &DocumentUri) -> Option<u32> {
        let doc = self.docs.get(uri)?;
        let offset = self.meta.get(uri)?.cursor?;
        let clamped = offset.0.min(doc.len_bytes());
        Some(doc.rope.byte_to_line(clamped) as u32)
    }

    /// Returns the current selection byte range for `uri`, if non-empty.
    pub fn selection(&self, uri: &DocumentUri) -> Option<ByteRange> {
        self.meta.get(uri)?.selection.filter(|r| !r.is_empty())
    }

    /// Returns the visible line range for `uri`, if known.
    pub fn visible_range(&self, uri: &DocumentUri) -> Option<LineRange> {
        self.meta.get(uri)?.visible_range
    }

    /// Returns whether `uri` is focused.
    pub fn is_focused(&self, uri: &DocumentUri) -> bool {
        self.meta.get(uri).map(|m| m.focused).unwrap_or(false)
    }

    /// Reads an unopened file from disk with [`IgnorePolicy`] checks and computes its SHA-256 hash.
    pub fn read_unopened_file(
        &self,
        path: &Path,
        ignore: &IgnorePolicy,
    ) -> Result<DiskFileSnapshot, SessionError> {
        if let Some(reason) = ignore.is_path_ignored(path) {
            return Err(SessionError::IgnoredFile {
                path: path.display().to_string(),
                reason,
            });
        }
        let meta = fs::metadata(path).map_err(|source| SessionError::Io {
            path: path.display().to_string(),
            source,
        })?;
        if meta.len() > ignore.max_file_bytes() as u64 {
            return Err(SessionError::IgnoredFile {
                path: path.display().to_string(),
                reason: IgnoreReason::Oversized {
                    size_bytes: meta.len(),
                    max_bytes: ignore.max_file_bytes(),
                },
            });
        }
        let bytes = fs::read(path).map_err(|source| SessionError::Io {
            path: path.display().to_string(),
            source,
        })?;
        if let Some(reason) = ignore.is_content_ignored(&bytes) {
            return Err(SessionError::IgnoredFile {
                path: path.display().to_string(),
                reason,
            });
        }
        let sha256 = hash_bytes(&bytes);
        let text = String::from_utf8(bytes).map_err(|source| SessionError::Utf8 {
            path: path.display().to_string(),
            source,
        })?;
        Ok(DiskFileSnapshot {
            uri: path_to_uri(path),
            path: path.to_path_buf(),
            text,
            sha256,
        })
    }

    /// Reads an unopened file by `DocumentUri`, resolving its filesystem path.
    pub fn read_unopened_uri(
        &self,
        uri: &DocumentUri,
        ignore: &IgnorePolicy,
    ) -> Result<DiskFileSnapshot, SessionError> {
        let path = uri_to_path(uri).ok_or_else(|| SessionError::Io {
            path: uri.as_str().to_owned(),
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "cannot resolve file:// URI to local path",
            ),
        })?;
        let mut snap = self.read_unopened_file(&path, ignore)?;
        snap.uri = uri.clone();
        Ok(snap)
    }

    fn touch_recent(&mut self, uri: &DocumentUri) {
        self.recent_ring.retain(|u| u != uri);
        self.recent_ring.push_front(uri.clone());
        while self.recent_ring.len() > self.recent_limit {
            self.recent_ring.pop_back();
        }
    }

    pub fn pop_classification(&mut self, uri: &DocumentUri, version: i64) -> Option<EditSource> {
        let queue = self.pending_classifications.get_mut(uri)?;
        if let Some(pos) = queue
            .iter()
            .position(|c| c.version.is_none() || c.version == Some(version))
        {
            queue.remove(pos).map(|c| c.source)
        } else {
            None
        }
    }

    fn detect_undone_accept(
        &mut self,
        uri: &DocumentUri,
        before_sha: &[u8; 32],
        after_sha: &[u8; 32],
        touched: LineRange,
    ) -> Option<SuggestionId> {
        let idx = self.accepted_history.iter().rposition(|rec| {
            &rec.uri == uri
                && ((&rec.post_accept_sha256 == before_sha && &rec.pre_accept_sha256 == after_sha)
                    || (&rec.pre_accept_sha256 == after_sha)
                    || (rec.touched_lines.start_line < touched.end_line_excl
                        && touched.start_line < rec.touched_lines.end_line_excl))
        })?;
        self.accepted_history.remove(idx).map(|r| r.suggestion_id)
    }
}

impl DocumentStore for SessionState {
    fn get(&self, uri: &DocumentUri) -> Option<&Document> {
        self.docs.get(uri)
    }

    fn cursor(&self, uri: &DocumentUri) -> Option<ByteOffset> {
        self.meta.get(uri)?.cursor
    }

    fn multi_cursor_count(&self, uri: &DocumentUri) -> usize {
        self.meta
            .get(uri)
            .map(|m| m.multi_cursor_count)
            .unwrap_or(1)
    }

    fn is_completion_menu_open(&self, uri: &DocumentUri) -> bool {
        self.meta
            .get(uri)
            .map(|m| m.completion_menu_open)
            .unwrap_or(false)
    }

    fn diagnostics_near(&self, uri: &DocumentUri, lines: LineRange) -> Vec<DiagnosticItem> {
        let Some(meta) = self.meta.get(uri) else {
            return Vec::new();
        };
        meta.diagnostics
            .iter()
            .filter(|d| {
                d.line_range.start_line < lines.end_line_excl
                    && lines.start_line < d.line_range.end_line_excl
            })
            .cloned()
            .collect()
    }

    fn recent_files(&self) -> Vec<DocumentUri> {
        self.recent_ring.iter().cloned().collect()
    }
}

/// Converts a `file://` URI (or raw path string) into a local [`PathBuf`].
pub fn uri_to_path(uri: &DocumentUri) -> Option<PathBuf> {
    let raw = uri.as_str();
    if let Some(rest) = raw.strip_prefix("file://") {
        // Handle file:///abs/path as well as file://localhost/abs/path
        let path_part = rest.strip_prefix("localhost").unwrap_or(rest);
        if path_part.is_empty() {
            return None;
        }
        Some(PathBuf::from(percent_decode(path_part)))
    } else if raw.contains("://") {
        None
    } else {
        Some(PathBuf::from(raw))
    }
}

/// Converts a filesystem path into a canonical `file://` [`DocumentUri`].
pub fn path_to_uri(path: &Path) -> DocumentUri {
    let norm = path.to_string_lossy().replace('\\', "/");
    if norm.starts_with('/') {
        DocumentUri::new(format!("file://{norm}"))
    } else {
        DocumentUri::new(format!("file:///{norm}"))
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

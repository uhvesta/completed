//! Algorithm 2: Pure-Rust BM25 chunk index, retrieval gate, cache-pinned context
//! engine, and line-boundary deterministic priority packer.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

use ignore::WalkBuilder;
use tabd_core::{
    ContextConfig, DiagnosticItem, Document, DocumentUri, IgnorePolicy, LineRange,
};

use crate::coalescer::{estimate_tokens, EditCoalescer};
use crate::scope::ScopeResolver;
use crate::session::{path_to_uri, uri_to_path, DocumentStore, SessionState};

const CHUNK_LINES: usize = 30;
const CHUNK_STRIDE: usize = 25;
const BM25_K1: f32 = 1.5;
const BM25_B: f32 = 0.75;
const CACHE_PIN_IDLE_MS: u64 = 10_000;

/// Single indexed chunk of code stored in [`Bm25Index`].
#[derive(Debug, Clone)]
pub struct CodeChunk {
    pub uri: DocumentUri,
    pub path_display: String,
    pub line_range: LineRange,
    pub text: String,
    term_freqs: HashMap<String, usize>,
    len: usize,
}

/// BM25 search hit returned from [`Bm25Index::query`].
#[derive(Debug, Clone)]
pub struct RankedChunk {
    pub uri: DocumentUri,
    pub path_display: String,
    pub line_range: LineRange,
    pub text: String,
    pub score: f32,
}

/// Pure-Rust in-memory Okapi BM25 index over code chunks with incremental single-file updates.
#[derive(Debug, Default)]
pub struct Bm25Index {
    chunks: Vec<CodeChunk>,
    by_uri: HashMap<DocumentUri, Vec<usize>>,
    doc_freq: HashMap<String, usize>,
    total_chunk_len: usize,
}

impl Bm25Index {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn chunk_count(&self) -> usize {
        self.chunks.len()
    }

    /// Indexes all non-ignored files under `workspace_root` using `ignore::WalkBuilder`
    /// and [`IgnorePolicy`].
    pub fn build_from_workspace(workspace_root: &Path, ignore: &IgnorePolicy) -> Self {
        let mut index = Self::new();
        let walker = WalkBuilder::new(workspace_root)
            .hidden(false)
            .git_ignore(true)
            .git_global(true)
            .git_exclude(true)
            .build();

        for entry in walker.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            if ignore.is_path_ignored(path).is_some() {
                continue;
            }
            let Ok(meta) = fs::metadata(path) else {
                continue;
            };
            if meta.len() > ignore.max_file_bytes() as u64 {
                continue;
            }
            let Ok(bytes) = fs::read(path) else {
                continue;
            };
            if ignore.is_content_ignored(&bytes).is_some() {
                continue;
            }
            if let Ok(text) = String::from_utf8(bytes) {
                let uri = path_to_uri(path);
                index.update_file_unchecked(&uri, &text);
            }
        }
        index
    }

    /// Incrementally removes or updates `uri` in the index after verifying `IgnorePolicy`.
    pub fn update_file(&mut self, uri: &DocumentUri, text: &str, ignore: &IgnorePolicy) {
        if let Some(path) = uri_to_path(uri) {
            if ignore.is_path_ignored(&path).is_some() {
                self.remove_file(uri);
                return;
            }
        }
        if ignore.is_content_ignored(text.as_bytes()).is_some() {
            self.remove_file(uri);
            return;
        }
        self.update_file_unchecked(uri, text);
    }

    fn update_file_unchecked(&mut self, uri: &DocumentUri, text: &str) {
        self.remove_file(uri);

        let lines: Vec<&str> = text.split_inclusive('\n').collect();
        if lines.is_empty() {
            return;
        }
        let path_display = uri_to_path(uri)
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| uri.as_str().to_owned());

        let mut start = 0usize;
        while start < lines.len() {
            let end = (start + CHUNK_LINES).min(lines.len());
            let chunk_text: String = lines[start..end].concat();
            let tokens = tokenize_code(&chunk_text);
            if !tokens.is_empty() {
                let mut term_freqs: HashMap<String, usize> = HashMap::new();
                for tok in &tokens {
                    *term_freqs.entry(tok.clone()).or_insert(0) += 1;
                }
                for term in term_freqs.keys() {
                    *self.doc_freq.entry(term.clone()).or_insert(0) += 1;
                }
                let len = tokens.len();
                self.total_chunk_len += len;
                let idx = self.chunks.len();
                self.chunks.push(CodeChunk {
                    uri: uri.clone(),
                    path_display: path_display.clone(),
                    line_range: LineRange::new(start as u32, end as u32),
                    text: chunk_text,
                    term_freqs,
                    len,
                });
                self.by_uri.entry(uri.clone()).or_default().push(idx);
            }
            if end == lines.len() {
                break;
            }
            start += CHUNK_STRIDE;
        }
    }

    /// Removes all chunks belonging to `uri` from the index.
    pub fn remove_file(&mut self, uri: &DocumentUri) {
        let Some(indices) = self.by_uri.remove(uri) else {
            return;
        };
        if indices.is_empty() {
            return;
        }
        let remove_set: HashSet<usize> = indices.into_iter().collect();
        let mut new_chunks = Vec::with_capacity(self.chunks.len().saturating_sub(remove_set.len()));
        self.by_uri.clear();
        self.doc_freq.clear();
        self.total_chunk_len = 0;

        for (i, chunk) in self.chunks.drain(..).enumerate() {
            if remove_set.contains(&i) {
                continue;
            }
            for term in chunk.term_freqs.keys() {
                *self.doc_freq.entry(term.clone()).or_insert(0) += 1;
            }
            self.total_chunk_len += chunk.len;
            let new_idx = new_chunks.len();
            self.by_uri.entry(chunk.uri.clone()).or_default().push(new_idx);
            new_chunks.push(chunk);
        }
        self.chunks = new_chunks;
    }

    /// Queries the index with Okapi BM25, optionally excluding `exclude_uri`.
    pub fn query(
        &self,
        query_text: &str,
        limit: usize,
        exclude_uri: Option<&DocumentUri>,
    ) -> Vec<RankedChunk> {
        let query_terms: Vec<String> = tokenize_code(query_text);
        if query_terms.is_empty() || self.chunks.is_empty() || limit == 0 {
            return Vec::new();
        }
        let n = self.chunks.len() as f32;
        let avg_dl = (self.total_chunk_len as f32 / n).max(1.0);

        let mut unique_q: Vec<String> = Vec::new();
        let mut seen_q = HashSet::new();
        for t in query_terms {
            if seen_q.insert(t.clone()) {
                unique_q.push(t);
            }
        }

        let mut scored: Vec<RankedChunk> = Vec::new();
        for chunk in &self.chunks {
            if exclude_uri == Some(&chunk.uri) {
                continue;
            }
            let dl = chunk.len as f32;
            let mut score = 0.0f32;
            for q in &unique_q {
                let Some(&tf_raw) = chunk.term_freqs.get(q) else {
                    continue;
                };
                let tf = tf_raw as f32;
                let df = *self.doc_freq.get(q).unwrap_or(&0) as f32;
                let idf = ((n - df + 0.5) / (df + 0.5) + 1.0).ln().max(0.0);
                let denom = tf + BM25_K1 * (1.0 - BM25_B + BM25_B * (dl / avg_dl));
                score += idf * ((tf * (BM25_K1 + 1.0)) / denom);
            }
            if score > 0.0 {
                scored.push(RankedChunk {
                    uri: chunk.uri.clone(),
                    path_display: chunk.path_display.clone(),
                    line_range: chunk.line_range,
                    text: chunk.text.clone(),
                    score,
                });
            }
        }

        scored.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.uri.cmp(&b.uri))
                .then_with(|| a.line_range.start_line.cmp(&b.line_range.start_line))
        });
        scored.truncate(limit);
        scored
    }

    /// Finds chunks across the index that contain any of `identifiers`.
    pub fn chunks_for_identifiers(
        &self,
        identifiers: &[String],
        limit: usize,
        exclude_uri: Option<&DocumentUri>,
    ) -> Vec<RankedChunk> {
        let query = identifiers.join(" ");
        self.query(&query, limit, exclude_uri)
    }
}

/// Assembled context bundle returned by [`ContextEngine::assemble`].
#[derive(Debug, Clone)]
pub struct AssembledContext {
    pub uri: DocumentUri,
    pub editable_line_range: LineRange,
    pub editable_window_text: String,
    pub surrounding_prefix: String,
    pub surrounding_suffix: String,
    pub edit_history_text: String,
    pub diagnostics: Vec<DiagnosticItem>,
    pub retrieved_chunks: Vec<RankedChunk>,
    pub used_workspace_index: bool,
    pub retrieval_refreshed: bool,
}

#[derive(Debug, Clone)]
struct PinnedRetrieval {
    uri: DocumentUri,
    chunks: Vec<RankedChunk>,
    used_workspace_index: bool,
}

/// Priority-ordered, line-boundary-packed context assembler with retrieval gating & cache pinning.
pub struct ContextEngine {
    recent_index: Bm25Index,
    workspace_index: Option<Bm25Index>,
    pinned: Option<PinnedRetrieval>,
    last_edit_ms: u64,
}

impl Default for ContextEngine {
    fn default() -> Self {
        Self::new(None)
    }
}

impl ContextEngine {
    pub fn new(workspace_index: Option<Bm25Index>) -> Self {
        Self {
            recent_index: Bm25Index::new(),
            workspace_index,
            pinned: None,
            last_edit_ms: 0,
        }
    }

    pub fn set_workspace_index(&mut self, index: Option<Bm25Index>) {
        self.workspace_index = index;
    }

    pub fn workspace_index(&self) -> Option<&Bm25Index> {
        self.workspace_index.as_ref()
    }

    pub fn recent_index(&self) -> &Bm25Index {
        &self.recent_index
    }

    /// Updates the in-memory BM25 index for an open/edited document (filtered by `IgnorePolicy`).
    pub fn on_document_updated(
        &mut self,
        uri: &DocumentUri,
        text: &str,
        ignore: &IgnorePolicy,
        now_ms: u64,
        is_edit: bool,
    ) {
        self.recent_index.update_file(uri, text, ignore);
        if let Some(ws) = &mut self.workspace_index {
            ws.update_file(uri, text, ignore);
        }
        if is_edit {
            self.last_edit_ms = now_ms;
        }
    }

    /// Forces invalidation of pinned retrieval (e.g., on explicit workspace reload).
    pub fn invalidate_pinned(&mut self) {
        self.pinned = None;
    }

    /// Assembles context sections in strict priority order:
    /// 1. Current file window around cursor (snapped via `ScopeResolver`)
    /// 2. Edit history (within `history_max_tokens`)
    /// 3. Diagnostics within `±20` lines of cursor or touched by last closed edit
    /// 4. BM25 chunks from recently-viewed/edited ring (filtered through `IgnorePolicy`)
    /// 5. Whole-workspace BM25 index (gated: skipped when all non-keyword identifiers in
    ///    `[cursor_line - 20, cursor_line + 20]` already appear in sections 1-4)
    ///
    /// Cache pinning: retrieved chunks (steps 4-5) update ONLY on active file change or
    /// when `now_ms - last_edit_ms > 10_000` (or when no pinned retrieval exists yet).
    #[allow(clippy::too_many_arguments)]
    pub fn assemble(
        &mut self,
        uri: &DocumentUri,
        session: &SessionState,
        coalescer: &EditCoalescer,
        scope: &dyn ScopeResolver,
        ignore: &IgnorePolicy,
        cfg: &ContextConfig,
        now_ms: u64,
    ) -> Option<AssembledContext> {
        let doc = session.get(uri)?;
        let total_lines = doc.len_lines() as u32;
        let cursor_line = session.cursor_line(uri).unwrap_or(0);

        // 1. Current file window around cursor + surrounding file context packed at line boundaries.
        let editable_line_range =
            scope.snap_window(doc, cursor_line, cfg.window_lines_above, cfg.window_lines_below);
        let editable_window_text = doc.line_slice(editable_line_range);

        let surround_above_start = editable_line_range.start_line.saturating_sub(40);
        let surrounding_prefix = trim_to_token_budget_from_end(
            &doc.line_slice(LineRange::new(surround_above_start, editable_line_range.start_line)),
            600,
        );
        let surround_below_end = (editable_line_range.end_line_excl + 40).min(total_lines);
        let surrounding_suffix = trim_to_token_budget_from_start(
            &doc.line_slice(LineRange::new(
                editable_line_range.end_line_excl,
                surround_below_end,
            )),
            400,
        );

        // 2. Closed edit history (within budget).
        let edit_history_text = coalescer.render_history_unified_diffs(cfg.history_max_tokens);

        // 3. Diagnostics near cursor (±20 lines) OR on lines touched by last closed edit.
        let radius = cfg.diagnostic_lines_radius as u32;
        let diag_near_range = LineRange::new(
            cursor_line.saturating_sub(radius),
            (cursor_line + radius + 1).min(total_lines.max(1)),
        );
        let mut diagnostics = session.diagnostics_near(uri, diag_near_range);
        if let Some(last_ev) = coalescer.last_closed() {
            let last_diags = session.diagnostics_near(&last_ev.uri, last_ev.line_span);
            for d in last_diags {
                if !diagnostics.contains(&d) {
                    diagnostics.push(d);
                }
            }
        }

        // Cache pinning check: update steps 4-5 ONLY on active file change or > 10s idle.
        let needs_refresh = match &self.pinned {
            None => true,
            Some(p) => {
                &p.uri != uri
                    || now_ms.saturating_sub(self.last_edit_ms) > CACHE_PIN_IDLE_MS
            }
        };

        let (retrieved_chunks, used_workspace_index, retrieval_refreshed) = if needs_refresh {
            let (chunks, used_ws) = self.compute_retrieval(
                uri,
                doc,
                cursor_line,
                session,
                ignore,
                cfg,
                &surrounding_prefix,
                &editable_window_text,
                &surrounding_suffix,
                &edit_history_text,
                &diagnostics,
            );
            self.pinned = Some(PinnedRetrieval {
                uri: uri.clone(),
                chunks: chunks.clone(),
                used_workspace_index: used_ws,
            });
            (chunks, used_ws, true)
        } else {
            let p = self.pinned.as_ref().expect("pinned exists");
            (p.chunks.clone(), p.used_workspace_index, false)
        };

        Some(AssembledContext {
            uri: uri.clone(),
            editable_line_range,
            editable_window_text,
            surrounding_prefix,
            surrounding_suffix,
            edit_history_text,
            diagnostics,
            retrieved_chunks,
            used_workspace_index,
            retrieval_refreshed,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn compute_retrieval(
        &mut self,
        uri: &DocumentUri,
        doc: &Document,
        cursor_line: u32,
        session: &SessionState,
        ignore: &IgnorePolicy,
        cfg: &ContextConfig,
        surrounding_prefix: &str,
        editable_window_text: &str,
        surrounding_suffix: &str,
        edit_history_text: &str,
        diagnostics: &[DiagnosticItem],
    ) -> (Vec<RankedChunk>, bool) {
        if cfg.retrieval_max_tokens == 0 {
            return (Vec::new(), false);
        }

        // Ensure recent open files are indexed & respect IgnorePolicy.
        let recent_uris = session.recent_files();
        for recent_uri in &recent_uris {
            if recent_uri == uri {
                continue;
            }
            if let Some(recent_doc) = session.get(recent_uri) {
                let text = recent_doc.text();
                self.recent_index.update_file(recent_uri, &text, ignore);
            }
        }

        let total = doc.len_lines() as u32;
        let query_range = LineRange::new(
            cursor_line.saturating_sub(20),
            (cursor_line + 21).min(total.max(1)),
        );
        let query_window = doc.line_slice(query_range);
        let needed_ids = extract_non_keyword_identifiers(&query_window);

        let recent_set: HashSet<DocumentUri> = recent_uris.iter().cloned().collect();

        // Step 4: BM25 chunks from recently-viewed/edited ring.
        let raw_recent = self.recent_index.query(&query_window, 12, Some(uri));
        let mut selected: Vec<RankedChunk> = Vec::new();
        let mut used_tokens = 0usize;

        for mut chunk in raw_recent {
            if !recent_set.is_empty() && !recent_set.contains(&chunk.uri) {
                continue;
            }
            if let Some(p) = uri_to_path(&chunk.uri) {
                if ignore.is_path_ignored(&p).is_some() {
                    continue;
                }
            }
            if ignore.is_content_ignored(chunk.text.as_bytes()).is_some() {
                continue;
            }
            chunk.text = trim_to_token_budget_from_start(
                &chunk.text,
                cfg.retrieval_max_tokens.saturating_sub(used_tokens),
            );
            let tok = estimate_tokens(&chunk.text);
            if tok == 0 || used_tokens + tok > cfg.retrieval_max_tokens {
                continue;
            }
            used_tokens += tok;
            selected.push(chunk);
        }

        // Retrieval gate for Step 5 (whole-workspace BM25 index):
        // Skip Step 5 whenever every non-keyword identifier in [cursor_line - 20, cursor_line + 20]
        // already appears in sections 1-4.
        let mut known_corpus = String::new();
        known_corpus.push_str(surrounding_prefix);
        known_corpus.push('\n');
        known_corpus.push_str(editable_window_text);
        known_corpus.push('\n');
        known_corpus.push_str(surrounding_suffix);
        known_corpus.push('\n');
        known_corpus.push_str(edit_history_text);
        for d in diagnostics {
            known_corpus.push('\n');
            known_corpus.push_str(&d.message);
        }
        for c in &selected {
            known_corpus.push('\n');
            known_corpus.push_str(&c.text);
        }

        // Note: `editable_window_text` is part of the same file; identifiers defined outside
        // the current window or not yet present in sections 1-4 (excluding the 20-line query
        // window itself? Wait: the spec says: "Extract identifiers in `[cursor_line - 20, cursor_line + 20]`.
        // Skip step 5 whenever every non-keyword identifier already appears in sections 1–4."
        // Wait: if an identifier appears ONLY once in `[cursor_line - 20, cursor_line + 20]` (at the call
        // site being edited) vs also defined/present in sections 1-4!
        // Let's check: if we check whether identifiers in `[cursor_line - 20, cursor_line + 20]`
        // appear in the surrounding sections (1-4 outside the single cursor line, OR >= 2 times across
        // sections 1-4 / outside editable window), wait: let's re-read Section 3.1 carefully!).
        // Section 3.1 says:
        // "Retrieval gate: Extract identifiers in [cursor_line - 20, cursor_line + 20]. Skip step 5 whenever every non-keyword identifier already appears in sections 1–4."
        // Wait: `[cursor_line - 20, cursor_line + 20]` IS mostly inside section 1 (`editable_window` + `surrounding`)!
        // If `known_corpus` included `query_window` verbatim, EVERY identifier in `query_window` would trivially appear in `known_corpus` and step 5 would ALWAYS be skipped!
        // Why does the retrieval gate exist? Because if an identifier is used in `[cursor_line - 20, cursor_line + 20]` (e.g. `compute_tax(...)`), we check if its definition / other occurrences already exist in sections 1-4 (i.e. in surrounding file outside the cursor line, OR in edit history, OR in diagnostics, OR in step 4 recent-ring BM25 chunks, OR defined in section 1 as `fn id` / `let id` / `struct id` / `import id` / appearing >= 2 times in sections 1-4)!
        // Wait: if an identifier appears in `surrounding_prefix` / `surrounding_suffix` / `edit_history` / `diagnostics` / `recent_chunks` / or is declared locally (`let x`, `fn f`, param), then we already have its definition/context in sections 1-4! If it appears ONLY on/near the cursor call without appearing in sections 1-4 outside its call-site or in step 4 recent chunks, we need step 5 (workspace BM25)!
        let mut outside_or_resolved: HashSet<String> = HashSet::new();
        for tok in extract_non_keyword_identifiers(surrounding_prefix)
            .into_iter()
            .chain(extract_non_keyword_identifiers(surrounding_suffix))
            .chain(extract_non_keyword_identifiers(edit_history_text))
        {
            outside_or_resolved.insert(tok);
        }
        for d in diagnostics {
            for tok in extract_non_keyword_identifiers(&d.message) {
                outside_or_resolved.insert(tok);
            }
        }
        for c in &selected {
            for tok in extract_non_keyword_identifiers(&c.text) {
                outside_or_resolved.insert(tok);
            }
        }
        // Also count identifiers appearing >= 2 times in `editable_window_text` (e.g. defined & used locally).
        let mut local_counts: HashMap<String, usize> = HashMap::new();
        for tok in tokenize_code(editable_window_text) {
            *local_counts.entry(tok).or_insert(0) += 1;
        }
        for (tok, cnt) in local_counts {
            if cnt >= 2 {
                outside_or_resolved.insert(tok);
            }
        }

        let missing_ids: Vec<String> = needed_ids
            .into_iter()
            .filter(|id| !outside_or_resolved.contains(id))
            .collect();

        if missing_ids.is_empty() || !cfg.workspace_index_enabled {
            return (selected, false);
        }

        let Some(ws_index) = &self.workspace_index else {
            return (selected, false);
        };

        let ws_hits = ws_index.chunks_for_identifiers(&missing_ids, 8, Some(uri));
        let mut used_ws = false;
        let seen_keys: HashSet<(DocumentUri, u32)> = selected
            .iter()
            .map(|c| (c.uri.clone(), c.line_range.start_line))
            .collect();

        for mut chunk in ws_hits {
            if seen_keys.contains(&(chunk.uri.clone(), chunk.line_range.start_line)) {
                continue;
            }
            if let Some(p) = uri_to_path(&chunk.uri) {
                if ignore.is_path_ignored(&p).is_some() {
                    continue;
                }
            }
            if ignore.is_content_ignored(chunk.text.as_bytes()).is_some() {
                continue;
            }
            let remaining = cfg.retrieval_max_tokens.saturating_sub(used_tokens);
            if remaining == 0 {
                break;
            }
            chunk.text = trim_to_token_budget_from_start(&chunk.text, remaining);
            let tok = estimate_tokens(&chunk.text);
            if tok == 0 || used_tokens + tok > cfg.retrieval_max_tokens {
                continue;
            }
            used_tokens += tok;
            selected.push(chunk);
            used_ws = true;
        }

        (selected, used_ws)
    }
}

/// Trims `text` to at most `token_budget` tokens keeping complete lines from the start.
pub fn trim_to_token_budget_from_start(text: &str, token_budget: usize) -> String {
    if text.is_empty() || token_budget == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0usize;
    for line in text.split_inclusive('\n') {
        let t = estimate_tokens(line);
        if used + t > token_budget {
            break;
        }
        used += t;
        out.push_str(line);
    }
    out
}

/// Trims `text` to at most `token_budget` tokens keeping complete lines from the end.
pub fn trim_to_token_budget_from_end(text: &str, token_budget: usize) -> String {
    if text.is_empty() || token_budget == 0 {
        return String::new();
    }
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut kept = Vec::new();
    let mut used = 0usize;
    for line in lines.into_iter().rev() {
        let t = estimate_tokens(line);
        if used + t > token_budget {
            break;
        }
        used += t;
        kept.push(line);
    }
    kept.reverse();
    kept.concat()
}

/// Tokenizes code into identifier/word tokens (`[A-Za-z_][A-Za-z0-9_]*`).
pub fn tokenize_code(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            cur.push(ch);
        } else if !cur.is_empty() {
            if cur.chars().next().is_some_and(|c| !c.is_ascii_digit()) {
                out.push(std::mem::take(&mut cur));
            } else {
                cur.clear();
            }
        }
    }
    if !cur.is_empty() && cur.chars().next().is_some_and(|c| !c.is_ascii_digit()) {
        out.push(cur);
    }
    out
}

/// Extracts unique non-keyword identifiers from `text` in deterministic order.
pub fn extract_non_keyword_identifiers(text: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for tok in tokenize_code(text) {
        if is_keyword(&tok) || tok.len() < 2 {
            continue;
        }
        if seen.insert(tok.clone()) {
            out.push(tok);
        }
    }
    out
}

fn is_keyword(tok: &str) -> bool {
    matches!(
        tok,
        "fn" | "let"
            | "mut"
            | "pub"
            | "crate"
            | "super"
            | "self"
            | "Self"
            | "struct"
            | "enum"
            | "impl"
            | "trait"
            | "type"
            | "where"
            | "for"
            | "while"
            | "loop"
            | "if"
            | "else"
            | "match"
            | "return"
            | "break"
            | "continue"
            | "use"
            | "mod"
            | "const"
            | "static"
            | "async"
            | "await"
            | "move"
            | "ref"
            | "as"
            | "in"
            | "true"
            | "false"
            | "None"
            | "Some"
            | "Ok"
            | "Err"
            | "Option"
            | "Result"
            | "Vec"
            | "String"
            | "str"
            | "usize"
            | "isize"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "i8"
            | "i16"
            | "i32"
            | "i64"
            | "f32"
            | "f64"
            | "bool"
            | "def"
            | "class"
            | "import"
            | "from"
            | "pass"
            | "with"
            | "yield"
            | "lambda"
            | "None_"
            | "True"
            | "False"
            | "function"
            | "var"
            | "export"
            | "default"
            | "interface"
            | "implements"
            | "extends"
            | "func"
            | "package"
            | "chan"
            | "go"
            | "defer"
            | "select"
            | "case"
            | "switch"
            | "try"
            | "catch"
            | "finally"
            | "throw"
            | "new"
            | "this"
            | "null"
            | "undefined"
            | "void"
            | "int"
            | "float"
            | "char"
    )
}

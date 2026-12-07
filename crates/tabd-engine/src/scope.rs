//! Pure-Rust syntax-snapping and function/header boundary resolver (`< 50 us`, zero C deps).

use std::sync::OnceLock;

use regex::Regex;
use tabd_core::{Document, LineRange};

/// Resolved enclosing function or method declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionScope {
    pub name: Option<String>,
    pub header_line: u32,
    pub range: LineRange,
}

/// Resolves block/statement window snapping, enclosing function ranges,
/// and function header edits for propagation planning.
pub trait ScopeResolver: Send + Sync {
    /// Snaps `[cursor_line - raw_above, cursor_line + raw_below + 1)` to clean
    /// block/statement boundaries without exceeding reasonable local bounds.
    fn snap_window(
        &self,
        doc: &Document,
        cursor_line: u32,
        raw_above: usize,
        raw_below: usize,
    ) -> LineRange;

    /// Finds the enclosing function or method containing `cursor_line`.
    fn enclosing_function(&self, doc: &Document, cursor_line: u32) -> Option<FunctionScope>;

    /// Returns the declared function/method symbol name if `line_span` touches a declaration header.
    fn detect_function_header_edit(&self, doc: &Document, line_span: LineRange) -> Option<String>;
}

/// Pure-Rust indentation + delimiter/header analyzer (`< 50 us`).
#[derive(Debug, Default, Clone, Copy)]
pub struct IndentBraceScopeResolver;

impl IndentBraceScopeResolver {
    pub const fn new() -> Self {
        Self
    }
}

impl ScopeResolver for IndentBraceScopeResolver {
    fn snap_window(
        &self,
        doc: &Document,
        cursor_line: u32,
        raw_above: usize,
        raw_below: usize,
    ) -> LineRange {
        let total_lines = doc.len_lines();
        if total_lines == 0 {
            return LineRange::new(0, 0);
        }
        let cursor = (cursor_line as usize).min(total_lines - 1);
        let mut start = cursor.saturating_sub(raw_above);
        let mut end_excl = (cursor + raw_below + 1).min(total_lines);

        // Snap start upward (up to 4 lines) if we landed inside a multi-line continuation
        // or immediately below an opening block header / attribute / decorator.
        let mut steps_up = 0usize;
        while start > 0 && steps_up < 4 {
            let prev = doc.line_text((start - 1) as u32).unwrap_or_default();
            let curr = doc.line_text(start as u32).unwrap_or_default();
            let prev_trim = prev.trim();
            let curr_trim = curr.trim();

            let prev_is_header_or_attr = prev_trim.ends_with('{')
                || prev_trim.ends_with(':')
                || prev_trim.starts_with("#[")
                || prev_trim.starts_with('@')
                || prev_trim.ends_with('(')
                || prev_trim.ends_with(',');

            let curr_is_continuation = !curr_trim.is_empty()
                && (curr_trim.starts_with('.')
                    || curr_trim.starts_with(')')
                    || curr_trim.starts_with(']')
                    || curr_trim.starts_with("where "));

            if (prev_is_header_or_attr && extract_fn_name(&prev).is_some())
                || curr_is_continuation
                || (prev_trim.starts_with("#[") || prev_trim.starts_with('@'))
            {
                start -= 1;
                steps_up += 1;
            } else {
                break;
            }
        }

        // Balance open delimiters inside [start, end_excl) by extending end_excl up to 6 lines
        // until open parens/brackets or short inner statements settle on a boundary.
        let mut paren_depth: i32 = 0;
        let mut bracket_depth: i32 = 0;
        for line_idx in start..end_excl {
            let line = doc.line_text(line_idx as u32).unwrap_or_default();
            let (dp, dbr, _) = count_delimiters(&line);
            paren_depth += dp;
            bracket_depth += dbr;
        }

        let mut steps_down = 0usize;
        while end_excl < total_lines && steps_down < 6 {
            if paren_depth > 0 || bracket_depth > 0 {
                let line = doc.line_text(end_excl as u32).unwrap_or_default();
                let (dp, dbr, _) = count_delimiters(&line);
                paren_depth += dp;
                bracket_depth += dbr;
                end_excl += 1;
                steps_down += 1;
                continue;
            }
            let last = doc.line_text((end_excl - 1) as u32).unwrap_or_default();
            let next = doc.line_text(end_excl as u32).unwrap_or_default();
            let last_trim = last.trim();
            let next_trim = next.trim();
            // If the window ends on a comma/operator or right before a closing brace on the next line,
            // include the closing brace cleanly.
            if last_trim.ends_with(',')
                || last_trim.ends_with('\\')
                || next_trim == "}"
                || next_trim == "};"
                || next_trim == ")"
                || next_trim == ");"
            {
                end_excl += 1;
                steps_down += 1;
            } else {
                break;
            }
        }

        start = start.min(cursor);
        end_excl = end_excl.max(cursor + 1).min(total_lines);
        LineRange::new(start as u32, end_excl as u32)
    }

    fn enclosing_function(&self, doc: &Document, cursor_line: u32) -> Option<FunctionScope> {
        let total = doc.len_lines();
        if total == 0 {
            return None;
        }
        let cursor = (cursor_line as usize).min(total - 1);
        let is_indent_lang = is_indent_language(&doc.language_id);

        if is_indent_lang {
            return find_enclosing_python_fn(doc, cursor, total);
        }

        // Walk upward tracking brace nesting so we skip inner sibling functions that are closed.
        let mut brace_balance: i32 = 0;
        for idx in (0..=cursor).rev() {
            let line = doc.line_text(idx as u32)?;
            let (_, _, db) = count_delimiters(&line);
            if let Some(name) = extract_fn_name(&line) {
                // Find the end of this function's body starting at `idx`.
                if let Some(end_excl) = find_brace_block_end(doc, idx, total) {
                    if cursor >= idx && cursor < end_excl {
                        return Some(FunctionScope {
                            name: Some(name),
                            header_line: idx as u32,
                            range: LineRange::new(idx as u32, end_excl as u32),
                        });
                    }
                }
            }
            brace_balance -= db;
            let _ = brace_balance;
        }

        None
    }

    fn detect_function_header_edit(&self, doc: &Document, line_span: LineRange) -> Option<String> {
        let total = doc.len_lines();
        if total == 0 {
            return None;
        }
        let start = (line_span.start_line as usize).min(total - 1);
        let end_excl = (line_span.end_line_excl as usize).min(total).max(start + 1);

        for idx in start..end_excl {
            if let Some(line) = doc.line_text(idx as u32) {
                if let Some(name) = extract_fn_name(&line) {
                    return Some(name);
                }
            }
        }

        // Check up to 4 lines above `start` in case the edit touched a multi-line signature
        // parameter or return type before the opening `{` or `:`.
        let lookback_start = start.saturating_sub(4);
        for idx in (lookback_start..start).rev() {
            let line = doc.line_text(idx as u32)?;
            if line.contains('{') && idx < start {
                // Previous block already opened before `start` unless `{` is on `start` itself.
                if !line.trim_end().ends_with('{') || idx + 1 < start {
                    break;
                }
            }
            if let Some(name) = extract_fn_name(&line) {
                // Ensure no closing brace/semicolon terminated the declaration before `start`.
                let between = doc.line_slice(LineRange::new(idx as u32, start as u32));
                if !between.contains('{') && !between.contains(';') {
                    return Some(name);
                }
                break;
            }
        }

        None
    }
}

fn is_indent_language(language_id: &str) -> bool {
    matches!(
        language_id.trim().to_ascii_lowercase().as_str(),
        "python" | "py" | "nim" | "coffeescript"
    )
}

fn leading_indent(line: &str) -> usize {
    line.chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .map(|c| if c == '\t' { 4 } else { 1 })
        .sum()
}

fn find_enclosing_python_fn(doc: &Document, cursor: usize, total: usize) -> Option<FunctionScope> {
    let cursor_line_str = doc.line_text(cursor as u32)?;
    let cursor_non_empty = !cursor_line_str.trim().is_empty();
    let cursor_indent = leading_indent(&cursor_line_str);

    for idx in (0..=cursor).rev() {
        let line = doc.line_text(idx as u32)?;
        if let Some(name) = extract_python_def_name(&line) {
            let header_indent = leading_indent(&line);
            if idx == cursor || !cursor_non_empty || cursor_indent > header_indent {
                // Scan forward to find end of indented block.
                let mut end_excl = idx + 1;
                let mut last_body_line = idx;
                while end_excl < total {
                    let body_line = doc.line_text(end_excl as u32).unwrap_or_default();
                    let trimmed = body_line.trim();
                    if trimmed.is_empty() || trimmed.starts_with('#') {
                        end_excl += 1;
                        continue;
                    }
                    if leading_indent(&body_line) <= header_indent {
                        break;
                    }
                    last_body_line = end_excl;
                    end_excl += 1;
                }
                let block_end = last_body_line + 1;
                if cursor < block_end || idx == cursor {
                    return Some(FunctionScope {
                        name: Some(name),
                        header_line: idx as u32,
                        range: LineRange::new(idx as u32, block_end.max(cursor + 1) as u32),
                    });
                }
            }
        }
    }
    None
}

fn find_brace_block_end(doc: &Document, header_line: usize, total: usize) -> Option<usize> {
    let mut depth: i32 = 0;
    let mut saw_open = false;

    for idx in header_line..total {
        let line = doc.line_text(idx as u32)?;
        let delta_brace = count_delimiters_with_seen(&line, &mut saw_open, &mut depth);
        let _ = delta_brace;
        if saw_open && depth <= 0 {
            return Some(idx + 1);
        }
        // Signature declaration without body (e.g. trait signature `;`)
        if !saw_open && idx > header_line && line.trim_end().ends_with(';') {
            return None;
        }
        if !saw_open && idx == header_line && line.trim_end().ends_with(';') {
            return None;
        }
    }

    if saw_open {
        Some(total)
    } else {
        None
    }
}

fn count_delimiters(line: &str) -> (i32, i32, i32) {
    let mut dummy_seen = false;
    let mut dummy_depth = 0;
    let mut parens = 0i32;
    let mut brackets = 0i32;
    let mut braces = 0i32;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if (in_single || in_double) && ch == '\\' {
            escaped = true;
            i += 1;
            continue;
        }
        if !in_single && !in_double && ch == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
            break;
        }
        if !in_single && !in_double && ch == '#' && line.trim_start().starts_with('#') {
            // Note: Rust attributes start with `#[` so only break if `# ` or Python comment
            if i + 1 >= chars.len() || chars[i + 1] != '[' {
                break;
            }
        }
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '(' if !in_single && !in_double => parens += 1,
            ')' if !in_single && !in_double => parens -= 1,
            '[' if !in_single && !in_double => brackets += 1,
            ']' if !in_single && !in_double => brackets -= 1,
            '{' if !in_single && !in_double => {
                braces += 1;
                dummy_seen = true;
                dummy_depth += 1;
            }
            '}' if !in_single && !in_double => {
                braces -= 1;
                dummy_depth -= 1;
            }
            _ => {}
        }
        i += 1;
    }
    let _ = (dummy_seen, dummy_depth);
    (parens, brackets, braces)
}

fn count_delimiters_with_seen(line: &str, saw_open: &mut bool, depth: &mut i32) -> i32 {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut delta = 0i32;
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if (in_single || in_double) && ch == '\\' {
            escaped = true;
            i += 1;
            continue;
        }
        if !in_single && !in_double && ch == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
            break;
        }
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '{' if !in_single && !in_double => {
                *saw_open = true;
                *depth += 1;
                delta += 1;
            }
            '}' if !in_single && !in_double => {
                *depth -= 1;
                delta -= 1;
            }
            _ => {}
        }
        i += 1;
    }
    delta
}

fn fn_regexes() -> &'static [Regex] {
    static RES: OnceLock<Vec<Regex>> = OnceLock::new();
    RES.get_or_init(|| {
        vec![
            // Rust: pub(...) async unsafe const extern "..." fn name
            Regex::new(
                r#"^\s*(?:pub(?:\s*\([^)]*\))?\s+)?(?:default\s+)?(?:const\s+)?(?:async\s+)?(?:unsafe\s+)?(?:extern\s+(?:"[^"]*"\s+)?)?fn\s+([A-Za-z_][A-Za-z0-9_]*)\b"#,
            )
            .expect("rust fn regex"),
            // Python: async def name(
            Regex::new(r"^\s*(?:async\s+)?def\s+([A-Za-z_][A-Za-z0-9_]*)\s*\(")
                .expect("python def regex"),
            // Go: func (recv) name( or func name(
            Regex::new(r"^\s*func\s+(?:\([^)]*\)\s*)?([A-Za-z_][A-Za-z0-9_]*)\s*(?:\[[^\]]*\])?\s*\(")
                .expect("go func regex"),
            // JS/TS: export async function* name(
            Regex::new(
                r"^\s*(?:export\s+(?:default\s+)?)?(?:async\s+)?function\s*\*?\s*([A-Za-z_$][A-Za-z0-9_$]*)\s*(?:<[^>]*>)?\s*\(",
            )
            .expect("js function regex"),
            // Method declaration with `{` on same line (TS/Java/C#/C++)
            Regex::new(
                r"^\s*(?:(?:public|private|protected|static|async|override|virtual|inline|final|abstract)\s+)*([A-Za-z_][A-Za-z0-9_]*)\s*\([^;]*\)\s*(?::\s*[^\{=;]+)?\s*\{",
            )
            .expect("method regex"),
        ]
    })
}

fn extract_python_def_name(line: &str) -> Option<String> {
    let re = &fn_regexes()[1];
    re.captures(line).map(|c| c[1].to_owned())
}

/// Extracts the function or method name if `line` looks like a function declaration header.
pub fn extract_fn_name(line: &str) -> Option<String> {
    let trimmed = line.trim_start();
    if trimmed.starts_with("//") || trimmed.starts_with('#') || trimmed.starts_with("/*") {
        return None;
    }
    // Reject control-flow keywords like `if (...) {`, `for (...) {`, `while (...) {`, `match ...`
    for kw in ["if ", "if(", "else", "for ", "for(", "while ", "while(", "switch ", "catch ", "match "] {
        if trimmed.starts_with(kw) {
            return None;
        }
    }
    for re in fn_regexes() {
        if let Some(caps) = re.captures(line) {
            let name = &caps[1];
            if !matches!(name, "if" | "for" | "while" | "switch" | "catch" | "return") {
                return Some(name.to_owned());
            }
        }
    }
    None
}

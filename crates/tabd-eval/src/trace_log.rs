//! Local-only JSONL trace log with `0600` Unix permissions, `IgnorePolicy` filtering,
//! `SecretGuard` redaction, 30-day retention auto-purge, and directory trace reader.

use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use tabd_core::{
    Config, DefaultSecretGuard, DocumentUri, IgnorePolicy, SecretGuard, TraceEventKind,
    TraceRecord, TraceSink, DEFAULT_MAX_FILE_BYTES,
};
use tabd_engine::uri_to_path;

use crate::error::EvalError;

/// Default trace retention period in days.
pub const DEFAULT_TRACE_RETENTION_DAYS: u32 = 30;

/// Summary returned by [`purge_traces`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurgeReport {
    pub files_deleted: usize,
    pub bytes_freed: u64,
    pub dirs_removed: usize,
}

/// Returns the default trace directory (`$XDG_DATA_HOME/tabd/traces` or local data dir fallback).
pub fn default_trace_dir() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(xdg).join("tabd").join("traces");
    }
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("tabd")
        .join("traces")
}

/// Thread-safe local JSONL [`TraceSink`] writing daily per-workspace files with `0600` permissions.
pub struct JsonlTraceLog {
    trace_dir: PathBuf,
    enabled: bool,
    ignore: IgnorePolicy,
    secret_guard: Arc<dyn SecretGuard>,
    write_lock: Mutex<()>,
}

impl JsonlTraceLog {
    /// Constructs a new [`JsonlTraceLog`].
    pub fn new(
        trace_dir: PathBuf,
        enabled: bool,
        ignore: IgnorePolicy,
        secret_guard: Arc<dyn SecretGuard>,
    ) -> Self {
        Self {
            trace_dir,
            enabled,
            ignore,
            secret_guard,
            write_lock: Mutex::new(()),
        }
    }

    /// Constructs a [`JsonlTraceLog`] from [`Config`] and an optional `workspace_root`.
    pub fn from_config(config: &Config, workspace_root: Option<&Path>) -> Result<Self, EvalError> {
        let trace_dir = config.trace.dir.clone().unwrap_or_else(default_trace_dir);
        let ignore = IgnorePolicy::new(
            workspace_root,
            &config.security.extra_ignore_globs,
            config.security.max_file_bytes,
        )?;
        Ok(Self::new(
            trace_dir,
            config.trace.enabled,
            ignore,
            Arc::new(DefaultSecretGuard::new()),
        ))
    }

    /// Constructs a permissive [`JsonlTraceLog`] with default ignore & secret rules for tests/tools.
    pub fn with_defaults(trace_dir: PathBuf, enabled: bool) -> Result<Self, EvalError> {
        let ignore = IgnorePolicy::new(None, &[], DEFAULT_MAX_FILE_BYTES)?;
        Ok(Self::new(
            trace_dir,
            enabled,
            ignore,
            Arc::new(DefaultSecretGuard::new()),
        ))
    }

    pub fn trace_dir(&self) -> &Path {
        &self.trace_dir
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Runs retention purge on `self.trace_dir` using `retention_days` (default 30 days).
    pub fn purge_expired(&self, retention_days: u32) -> Result<PurgeReport, EvalError> {
        purge_traces(&self.trace_dir, Some(retention_days), false)
    }

    fn is_record_ignored(&self, rec: &TraceRecord) -> bool {
        if let Some(uri) = record_uri(&rec.kind) {
            if let Some(path) = uri_to_path(uri) {
                if self.ignore.is_path_ignored(&path).is_some() {
                    return true;
                }
            }
        }
        false
    }

    fn redact_record(&self, mut rec: TraceRecord) -> TraceRecord {
        match &mut rec.kind {
            TraceEventKind::DocChange { delta, .. } => {
                delta.removed_text = self.secret_guard.redact_for_trace(&delta.removed_text);
                delta.inserted_text = self.secret_guard.redact_for_trace(&delta.inserted_text);
            }
            TraceEventKind::Diagnostic { diagnostics, .. } => {
                for d in diagnostics {
                    d.message = self.secret_guard.redact_for_trace(&d.message);
                }
            }
            TraceEventKind::Request {
                prompt_redacted, ..
            } => {
                if let Some(p) = prompt_redacted {
                    *p = self.secret_guard.redact_for_trace(p);
                }
            }
            TraceEventKind::SuggestionShown { suggestion, .. } => {
                for patch in &mut suggestion.patches {
                    patch.old_text = self.secret_guard.redact_for_trace(&patch.old_text);
                    patch.new_text = self.secret_guard.redact_for_trace(&patch.new_text);
                    for seg in &mut patch.word_segments {
                        *seg = self.secret_guard.redact_for_trace(seg);
                    }
                }
                for flag in &mut suggestion.safety_flags {
                    match flag {
                        tabd_core::SafetyFlag::AddedUrl(s)
                        | tabd_core::SafetyFlag::ShellCommand(s)
                        | tabd_core::SafetyFlag::DependencyChange(s) => {
                            *s = self.secret_guard.redact_for_trace(s);
                        }
                    }
                }
            }
            TraceEventKind::PlanEvent { detail, .. } => {
                if let Some(d) = detail {
                    *d = self.secret_guard.redact_for_trace(d);
                }
            }
            TraceEventKind::DocOpen { .. }
            | TraceEventKind::CursorMove { .. }
            | TraceEventKind::Outcome(_)
            | TraceEventKind::RetainedCheck { .. }
            | TraceEventKind::QuotaUsage { .. } => {}
        }
        rec
    }

    fn daily_file_path(&self, rec: &TraceRecord) -> PathBuf {
        let ws = sanitize_workspace_hash(&rec.workspace_hash);
        let date_str = date_utc_from_ts_ms(rec.ts_ms).format("%Y-%m-%d").to_string();
        self.trace_dir.join(ws).join(format!("{date_str}.jsonl"))
    }
}

impl TraceSink for JsonlTraceLog {
    fn record(&self, rec: TraceRecord) {
        if !self.enabled {
            return;
        }
        if self.is_record_ignored(&rec) {
            return;
        }
        let redacted = self.redact_record(rec);
        let Ok(line) = serde_json::to_string(&redacted) else {
            tracing::warn!("failed to serialize TraceRecord to JSON");
            return;
        };
        let path = self.daily_file_path(&redacted);

        let _guard = self.write_lock.lock().expect("trace write lock poisoned");
        if let Err(err) = append_secure_line(&path, &line) {
            tracing::warn!(path = %path.display(), error = %err, "failed to write trace record");
        }
    }
}

/// Purges trace `.jsonl` files under `trace_dir`.
///
/// - When `all` is `true`, deletes all `.jsonl` files and empty subdirectories.
/// - When `all` is `false`, deletes files older than `older_than_days.unwrap_or(30)` days.
pub fn purge_traces(
    trace_dir: &Path,
    older_than_days: Option<u32>,
    all: bool,
) -> Result<PurgeReport, EvalError> {
    let mut report = PurgeReport::default();
    if !trace_dir.exists() {
        return Ok(report);
    }

    let retention_days = older_than_days.unwrap_or(DEFAULT_TRACE_RETENTION_DAYS);
    let today_utc = Utc::now().date_naive();
    let now_sys = SystemTime::now();

    let mut jsonl_files = Vec::new();
    let mut subdirs = Vec::new();
    collect_files_and_dirs(trace_dir, &mut jsonl_files, &mut subdirs)?;

    for file_path in jsonl_files {
        let meta = fs::metadata(&file_path)
            .map_err(|e| EvalError::io(file_path.display().to_string(), e))?;
        let should_delete = if all {
            true
        } else {
            is_trace_file_expired(&file_path, &meta, retention_days, today_utc, now_sys)
        };
        if should_delete {
            let size = meta.len();
            fs::remove_file(&file_path)
                .map_err(|e| EvalError::io(file_path.display().to_string(), e))?;
            report.files_deleted += 1;
            report.bytes_freed += size;
        }
    }

    // Remove empty subdirectories deepest-first (never removing `trace_dir` itself).
    subdirs.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    for dir in subdirs {
        if dir == trace_dir {
            continue;
        }
        if fs::read_dir(&dir)
            .map(|mut it| it.next().is_none())
            .unwrap_or(false)
            && fs::remove_dir(&dir).is_ok()
        {
            report.dirs_removed += 1;
        }
    }

    Ok(report)
}

/// Reads [`TraceRecord`] entries from a single `.jsonl` file or recursively from all `.jsonl`
/// files inside a directory.
pub fn read_traces(path: &Path) -> Result<Vec<TraceRecord>, EvalError> {
    let meta = fs::metadata(path).map_err(|e| EvalError::io(path.display().to_string(), e))?;
    if meta.is_file() {
        return read_jsonl_file(path);
    }
    if !meta.is_dir() {
        return Err(EvalError::InvalidData(format!(
            "trace path '{}' is neither a file nor a directory",
            path.display()
        )));
    }

    let mut files = Vec::new();
    let mut dirs = Vec::new();
    collect_files_and_dirs(path, &mut files, &mut dirs)?;
    files.sort();

    let mut all_records = Vec::new();
    for file in files {
        let mut recs = read_jsonl_file(&file)?;
        all_records.append(&mut recs);
    }
    all_records.sort_by_key(|r| r.ts_ms);
    Ok(all_records)
}

fn read_jsonl_file(path: &Path) -> Result<Vec<TraceRecord>, EvalError> {
    let file =
        fs::File::open(path).map_err(|e| EvalError::io(path.display().to_string(), e))?;
    let reader = BufReader::new(file);
    let mut records = Vec::new();
    for (idx, line_res) in reader.lines().enumerate() {
        let line = line_res.map_err(|e| EvalError::io(path.display().to_string(), e))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let rec: TraceRecord = serde_json::from_str(trimmed).map_err(|err| {
            EvalError::InvalidData(format!(
                "invalid trace JSON at {}:{}: {err}",
                path.display(),
                idx + 1
            ))
        })?;
        records.push(rec);
    }
    Ok(records)
}

fn collect_files_and_dirs(
    dir: &Path,
    jsonl_files: &mut Vec<PathBuf>,
    subdirs: &mut Vec<PathBuf>,
) -> Result<(), EvalError> {
    let entries = fs::read_dir(dir).map_err(|e| EvalError::io(dir.display().to_string(), e))?;
    for entry_res in entries {
        let entry = entry_res.map_err(|e| EvalError::io(dir.display().to_string(), e))?;
        let p = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|e| EvalError::io(p.display().to_string(), e))?;
        if file_type.is_dir() {
            subdirs.push(p.clone());
            collect_files_and_dirs(&p, jsonl_files, subdirs)?;
        } else if file_type.is_file() && p.extension().and_then(|e| e.to_str()) == Some("jsonl") {
            jsonl_files.push(p);
        }
    }
    Ok(())
}

fn is_trace_file_expired(
    path: &Path,
    meta: &fs::Metadata,
    retention_days: u32,
    today_utc: NaiveDate,
    now_sys: SystemTime,
) -> bool {
    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
        if let Ok(file_date) = NaiveDate::parse_from_str(stem, "%Y-%m-%d") {
            let age_days = (today_utc - file_date).num_days();
            return age_days > i64::from(retention_days);
        }
    }
    let cutoff = Duration::from_secs(u64::from(retention_days) * 86_400);
    meta.modified()
        .ok()
        .and_then(|mtime| now_sys.duration_since(mtime).ok())
        .is_some_and(|age| age > cutoff)
}

fn record_uri(kind: &TraceEventKind) -> Option<&DocumentUri> {
    match kind {
        TraceEventKind::DocOpen { uri, .. }
        | TraceEventKind::DocChange { uri, .. }
        | TraceEventKind::CursorMove { uri, .. }
        | TraceEventKind::Diagnostic { uri, .. }
        | TraceEventKind::RetainedCheck { uri, .. } => Some(uri),
        TraceEventKind::SuggestionShown { suggestion, .. } => Some(&suggestion.uri),
        TraceEventKind::Request { .. }
        | TraceEventKind::Outcome(_)
        | TraceEventKind::PlanEvent { .. }
        | TraceEventKind::QuotaUsage { .. } => None,
    }
}

fn sanitize_workspace_hash(raw: &str) -> String {
    let sanitized: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() {
        "default".to_owned()
    } else {
        sanitized
    }
}

fn date_utc_from_ts_ms(ts_ms: u64) -> NaiveDate {
    let millis = i64::try_from(ts_ms).unwrap_or(i64::MAX);
    DateTime::<Utc>::from_timestamp_millis(millis)
        .unwrap_or_else(Utc::now)
        .date_naive()
}

fn append_secure_line(path: &Path, line: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }

    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }

    let mut file = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }

    writeln!(file, "{line}")?;
    file.flush()?;
    Ok(())
}

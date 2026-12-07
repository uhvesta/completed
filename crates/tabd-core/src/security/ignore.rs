//! Ignore & generated-file policy combining `.gitignore`/`.ignore`/`.tabdignore`,
//! hardcoded sensitive patterns, size limits, lockfiles, and generated/minified heuristics.

use std::fs;
use std::path::{Path, PathBuf};

use globset::{Glob, GlobSet, GlobSetBuilder};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use thiserror::Error;

/// Default maximum file size allowed into context, BM25 index, plans, and traces (512 KiB).
pub const DEFAULT_MAX_FILE_BYTES: usize = 512 * 1024;

/// Maximum characters allowed on a single line before treating a file as minified.
pub const MAX_UNMINIFIED_LINE_CHARS: usize = 2000;

/// Hardcoded sensitive filename / path globs that are always excluded.
const SENSITIVE_PATTERNS: &[&str] = &[
    ".env*",
    "*.pem",
    "*.key",
    "*.p12",
    "*.pfx",
    "*credentials*",
    "*secret*",
    "id_rsa*",
    "id_ed25519*",
    ".npmrc",
    ".pypirc",
    ".netrc",
    "kubeconfig",
    ".aws/credentials",
];

/// Generated dependency lockfiles excluded from context, indexing, plans, and traces.
const LOCKFILE_NAMES: &[&str] = &[
    "Cargo.lock",
    "package-lock.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "poetry.lock",
    "Pipfile.lock",
    "Gemfile.lock",
    "composer.lock",
    "go.sum",
    "flake.lock",
    "bun.lockb",
    "bun.lock",
];

/// Reason a file or buffer was excluded by [`IgnorePolicy`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IgnoreReason {
    SensitivePattern,
    GitOrTabdIgnore,
    ExtraIgnoreGlob,
    Lockfile,
    Oversized { size_bytes: u64, max_bytes: usize },
    BinaryContent,
    GeneratedHeader,
    MinifiedLine,
}

/// Errors constructing an [`IgnorePolicy`].
#[derive(Debug, Error)]
pub enum IgnorePolicyError {
    #[error("invalid ignore glob pattern '{pattern}': {source}")]
    InvalidGlob {
        pattern: String,
        #[source]
        source: globset::Error,
    },
    #[error("failed to load ignore rules: {0}")]
    IgnoreFile(String),
}

/// Security boundary enforcing file exclusion across context, BM25, plans, and trace logs.
#[derive(Debug, Clone)]
pub struct IgnorePolicy {
    workspace_root: Option<PathBuf>,
    sensitive_set: GlobSet,
    extra_set: GlobSet,
    gitignore: Option<Gitignore>,
    global_gitignore: Option<Gitignore>,
    max_file_bytes: usize,
}

impl IgnorePolicy {
    /// Builds an [`IgnorePolicy`] for an optional `workspace_root`, user `extra_globs`, and `max_file_bytes`.
    pub fn new(
        workspace_root: Option<&Path>,
        extra_globs: &[String],
        max_file_bytes: usize,
    ) -> Result<Self, IgnorePolicyError> {
        let sensitive_set = build_glob_set(SENSITIVE_PATTERNS.iter().copied())?;
        let extra_set = build_glob_set(extra_globs.iter().map(String::as_str))?;

        let gitignore = if let Some(root) = workspace_root {
            let mut builder = GitignoreBuilder::new(root);
            for name in [".gitignore", ".ignore", ".tabdignore"] {
                let candidate = root.join(name);
                if candidate.is_file() {
                    if let Some(err) = builder.add(&candidate) {
                        return Err(IgnorePolicyError::IgnoreFile(err.to_string()));
                    }
                }
            }
            Some(
                builder
                    .build()
                    .map_err(|e| IgnorePolicyError::IgnoreFile(e.to_string()))?,
            )
        } else {
            None
        };

        let (global_gi, _err) = Gitignore::global();
        let global_gitignore = if global_gi.is_empty() {
            None
        } else {
            Some(global_gi)
        };

        Ok(Self {
            workspace_root: workspace_root.map(Path::to_path_buf),
            sensitive_set,
            extra_set,
            gitignore,
            global_gitignore,
            max_file_bytes,
        })
    }

    /// Returns the configured maximum allowed file size in bytes.
    pub const fn max_file_bytes(&self) -> usize {
        self.max_file_bytes
    }

    /// Checks whether `path` alone is excluded by sensitive patterns, lockfiles, extra globs,
    /// or `.gitignore` / `.ignore` / `.tabdignore`.
    pub fn is_path_ignored(&self, path: &Path) -> Option<IgnoreReason> {
        let file_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default();

        if LOCKFILE_NAMES.contains(&file_name) {
            return Some(IgnoreReason::Lockfile);
        }

        let normalized = normalize_slashes(path);
        let rel_normalized = self
            .workspace_root
            .as_ref()
            .and_then(|root| path.strip_prefix(root).ok())
            .map(normalize_slashes);

        if matches_glob_targets(
            &self.sensitive_set,
            file_name,
            &normalized,
            rel_normalized.as_deref(),
        ) {
            return Some(IgnoreReason::SensitivePattern);
        }

        if matches_glob_targets(
            &self.extra_set,
            file_name,
            &normalized,
            rel_normalized.as_deref(),
        ) {
            return Some(IgnoreReason::ExtraIgnoreGlob);
        }

        let check_path = match &self.workspace_root {
            Some(root) if path.is_relative() => root.join(path),
            _ => path.to_path_buf(),
        };
        let is_dir = check_path.is_dir();

        if let Some(gi) = &self.gitignore {
            if matches_gitignore(gi, &check_path, is_dir) {
                return Some(IgnoreReason::GitOrTabdIgnore);
            }
        }

        if let Some(gi) = &self.global_gitignore {
            let candidate = rel_normalized
                .as_deref()
                .map(Path::new)
                .unwrap_or(&check_path);
            if matches_gitignore(gi, candidate, is_dir) {
                return Some(IgnoreReason::GitOrTabdIgnore);
            }
        }

        None
    }

    /// Checks whether raw file `content` should be excluded (oversized, binary NUL,
    /// generated header, or minified line > 2000 chars).
    pub fn is_content_ignored(&self, content: &[u8]) -> Option<IgnoreReason> {
        if content.len() > self.max_file_bytes {
            return Some(IgnoreReason::Oversized {
                size_bytes: content.len() as u64,
                max_bytes: self.max_file_bytes,
            });
        }

        if content.contains(&0) {
            return Some(IgnoreReason::BinaryContent);
        }

        let text = String::from_utf8_lossy(content);
        for (idx, raw_line) in text.split('\n').enumerate() {
            let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
            if idx < 15 {
                let upper = line.to_ascii_uppercase();
                if upper.contains("DO NOT EDIT") || line.contains("@generated") {
                    return Some(IgnoreReason::GeneratedHeader);
                }
            }
            if line.len() > MAX_UNMINIFIED_LINE_CHARS
                && line.chars().count() > MAX_UNMINIFIED_LINE_CHARS
            {
                return Some(IgnoreReason::MinifiedLine);
            }
        }

        None
    }

    /// Checks both path-based rules and in-memory content rules.
    pub fn check_path_and_content(&self, path: &Path, content: &[u8]) -> Option<IgnoreReason> {
        self.is_path_ignored(path)
            .or_else(|| self.is_content_ignored(content))
    }

    /// Checks path rules, on-disk file size metadata, and file contents if needed.
    pub fn check_file_on_disk(&self, path: &Path) -> Option<IgnoreReason> {
        if let Some(reason) = self.is_path_ignored(path) {
            return Some(reason);
        }
        let meta = match fs::metadata(path) {
            Ok(m) => m,
            Err(_) => return None,
        };
        if meta.len() > self.max_file_bytes as u64 {
            return Some(IgnoreReason::Oversized {
                size_bytes: meta.len(),
                max_bytes: self.max_file_bytes,
            });
        }
        match fs::read(path) {
            Ok(bytes) => self.is_content_ignored(&bytes),
            Err(_) => None,
        }
    }
}

fn build_glob_set<'a>(patterns: impl Iterator<Item = &'a str>) -> Result<GlobSet, IgnorePolicyError> {
    let mut builder = GlobSetBuilder::new();
    for raw in patterns {
        let pat = raw.trim();
        if pat.is_empty() {
            continue;
        }
        let glob = Glob::new(pat).map_err(|source| IgnorePolicyError::InvalidGlob {
            pattern: pat.to_owned(),
            source,
        })?;
        builder.add(glob);

        if !pat.starts_with("**/") {
            let nested = format!("**/{}", pat.trim_start_matches("./"));
            let nested_glob =
                Glob::new(&nested).map_err(|source| IgnorePolicyError::InvalidGlob {
                    pattern: nested,
                    source,
                })?;
            builder.add(nested_glob);
        }
    }
    builder
        .build()
        .map_err(|source| IgnorePolicyError::InvalidGlob {
            pattern: "<globset>".to_owned(),
            source,
        })
}

fn normalize_slashes(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn matches_gitignore(gi: &Gitignore, path: &Path, is_dir: bool) -> bool {
    let root = gi.path();
    if root.as_os_str().is_empty() {
        // Global gitignore has an empty root and expects relative paths (not `/` paths).
        let rel = if path.is_absolute() {
            path.file_name().map(Path::new).unwrap_or(path)
        } else {
            path
        };
        if rel.is_absolute() {
            return false;
        }
        return gi.matched_path_or_any_parents(rel, is_dir).is_ignore();
    }
    if !path.starts_with(root) {
        return false;
    }
    gi.matched_path_or_any_parents(path, is_dir).is_ignore()
}

fn matches_glob_targets(
    set: &GlobSet,
    file_name: &str,
    full_path: &str,
    rel_path: Option<&str>,
) -> bool {
    if !file_name.is_empty() && set.is_match(file_name) {
        return true;
    }
    if set.is_match(full_path) {
        return true;
    }
    if let Some(rel) = rel_path {
        if set.is_match(rel) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TestTempDir(PathBuf);

    impl TestTempDir {
        fn new(prefix: &str) -> Self {
            let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "tabd_{prefix}_{}_{}",
                std::process::id(),
                seq
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn sensitive_patterns_and_lockfiles_are_ignored() {
        let policy = IgnorePolicy::new(None, &[], DEFAULT_MAX_FILE_BYTES).unwrap();

        let sensitive_paths = [
            ".env",
            "deploy/.env.production",
            "certs/server.pem",
            "certs/private.key",
            "certs/bundle.p12",
            "certs/cert.pfx",
            "config/aws_credentials.json",
            "src/my_secret_config.toml",
            "/home/user/.ssh/id_rsa",
            "/home/user/.ssh/id_ed25519.pub",
            ".npmrc",
            ".pypirc",
            ".netrc",
            "infra/kubeconfig",
            "/home/user/.aws/credentials",
        ];

        for p in sensitive_paths {
            assert_eq!(
                policy.is_path_ignored(Path::new(p)),
                Some(IgnoreReason::SensitivePattern),
                "expected sensitive ignore for {p}"
            );
        }

        assert_eq!(
            policy.is_path_ignored(Path::new("Cargo.lock")),
            Some(IgnoreReason::Lockfile)
        );
        assert_eq!(
            policy.is_path_ignored(Path::new("web/package-lock.json")),
            Some(IgnoreReason::Lockfile)
        );
        assert_eq!(policy.is_path_ignored(Path::new("src/main.rs")), None);
    }

    #[test]
    fn gitignore_tabdignore_and_extra_globs_work() {
        let tmp = TestTempDir::new("ignore_rules");
        fs::write(tmp.0.join(".gitignore"), "target/\n*.log\n").unwrap();
        fs::write(tmp.0.join(".tabdignore"), "private_notes/\n").unwrap();

        let policy = IgnorePolicy::new(
            Some(&tmp.0),
            &["*.generated.ts".to_owned()],
            DEFAULT_MAX_FILE_BYTES,
        )
        .unwrap();

        assert_eq!(
            policy.is_path_ignored(&tmp.0.join("app.log")),
            Some(IgnoreReason::GitOrTabdIgnore)
        );
        assert_eq!(
            policy.is_path_ignored(&tmp.0.join("private_notes/todo.md")),
            Some(IgnoreReason::GitOrTabdIgnore)
        );
        assert_eq!(
            policy.is_path_ignored(&tmp.0.join("src/schema.generated.ts")),
            Some(IgnoreReason::ExtraIgnoreGlob)
        );
        assert_eq!(policy.is_path_ignored(&tmp.0.join("src/lib.rs")), None);
    }

    #[test]
    fn generated_headers_oversized_binary_and_minified_content_ignored() {
        let policy = IgnorePolicy::new(None, &[], 1024).unwrap();

        assert_eq!(
            policy.is_content_ignored(b"// Code generated by protoc. DO NOT EDIT.\npackage pb;"),
            Some(IgnoreReason::GeneratedHeader)
        );
        assert_eq!(
            policy.is_content_ignored(b"/* @generated */\nexport const x = 1;"),
            Some(IgnoreReason::GeneratedHeader)
        );
        assert_eq!(
            policy.is_content_ignored(b"ELF\x00\x01\x02"),
            Some(IgnoreReason::BinaryContent)
        );

        let oversized = vec![b'a'; 1025];
        assert_eq!(
            policy.is_content_ignored(&oversized),
            Some(IgnoreReason::Oversized {
                size_bytes: 1025,
                max_bytes: 1024
            })
        );

        let policy_large = IgnorePolicy::new(None, &[], DEFAULT_MAX_FILE_BYTES).unwrap();
        let minified = "a".repeat(2001);
        assert_eq!(
            policy_large.is_content_ignored(minified.as_bytes()),
            Some(IgnoreReason::MinifiedLine)
        );

        assert_eq!(
            policy_large.is_content_ignored(b"fn hello() {\n    println!(\"hi\");\n}\n"),
            None
        );
    }
}

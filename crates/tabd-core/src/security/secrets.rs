//! Secret scanning for outgoing prompts and trace redaction.

use regex::{Regex, RegexSet};
use thiserror::Error;

/// Error returned when [`SecretGuard::scan_outgoing`] detects credential material.
///
/// Intentionally stores only the rule identifier(s) and **never** the matched secret text.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[error("outgoing payload blocked by secret guard (matched rules: {rules:?})")]
pub struct SecretBlockedError {
    pub rules: Vec<String>,
}

/// Security boundary guarding outgoing backend prompts and on-disk trace records.
pub trait SecretGuard: Send + Sync {
    /// Verifies `text` contains no detectable secrets before sending to any backend.
    fn scan_outgoing(&self, text: &str) -> Result<(), SecretBlockedError>;

    /// Scrubs all detected secret spans in `text` to `<REDACTED:RULE>` prior to trace persistence.
    fn redact_for_trace(&self, text: &str) -> String;
}

struct SecretRule {
    name: &'static str,
    scan_pattern: &'static str,
    redact_regex: Regex,
}

/// Default regex-based [`SecretGuard`] using a single-pass `RegexSet` for fast outgoing scans.
pub struct DefaultSecretGuard {
    scan_set: RegexSet,
    rules: Vec<SecretRule>,
}

impl Default for DefaultSecretGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl DefaultSecretGuard {
    /// Compiles the built-in secret detection and redaction rules.
    pub fn new() -> Self {
        // Order matters for redaction: more specific patterns (e.g. ANTHROPIC_KEY)
        // must precede broader ones (e.g. OPENAI_KEY).
        let specs: &[(&str, &str, &str)] = &[
            (
                "PEM_PRIVATE_KEY",
                r"-----BEGIN (?:RSA |EC |DSA |OPENSSH |PGP |ENCRYPTED )?PRIVATE KEY-----",
                r"(?s)-----BEGIN (?:RSA |EC |DSA |OPENSSH |PGP |ENCRYPTED )?PRIVATE KEY-----.*?(?:-----END (?:RSA |EC |DSA |OPENSSH |PGP |ENCRYPTED )?PRIVATE KEY-----|$)",
            ),
            (
                "AWS_ACCESS_KEY",
                r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b",
                r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b",
            ),
            (
                "ANTHROPIC_KEY",
                r"\bsk-ant-(?:api\d{2}-)?[A-Za-z0-9_-]{20,}\b",
                r"\bsk-ant-(?:api\d{2}-)?[A-Za-z0-9_-]{20,}\b",
            ),
            (
                "OPENAI_KEY",
                r"\bsk-(?:proj-|svcacct-|admin-)?[A-Za-z0-9_-]{20,}\b",
                r"\bsk-(?:proj-|svcacct-|admin-)?[A-Za-z0-9_-]{20,}\b",
            ),
            (
                "GITHUB_TOKEN",
                r"\b(?:(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{30,}|github_pat_[A-Za-z0-9_]{22,})\b",
                r"\b(?:(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{30,}|github_pat_[A-Za-z0-9_]{22,})\b",
            ),
            (
                "GITLAB_TOKEN",
                r"\bglpat-[A-Za-z0-9_-]{20,}\b",
                r"\bglpat-[A-Za-z0-9_-]{20,}\b",
            ),
            (
                "SLACK_TOKEN",
                r"\bxox(?:b|p|a|r|s)-[A-Za-z0-9-]{10,}\b",
                r"\bxox(?:b|p|a|r|s)-[A-Za-z0-9-]{10,}\b",
            ),
            (
                "GOOGLE_API_KEY",
                r"\bAIza[0-9A-Za-z_-]{35}\b",
                r"\bAIza[0-9A-Za-z_-]{35}\b",
            ),
            (
                "JWT",
                r"\beyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\b",
                r"\beyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\b",
            ),
            (
                "CREDENTIALED_URI",
                r#"\b(?:postgres(?:ql)?|mysql|mariadb|mongodb(?:\+srv)?|redis|rediss|amqp|amqps|https?)://[^\s:/@"'`]+:[^\s/@"'`]+@[^\s/"'`]+"#,
                r#"\b(?:postgres(?:ql)?|mysql|mariadb|mongodb(?:\+srv)?|redis|rediss|amqp|amqps|https?)://[^\s:/@"'`]+:[^\s/@"'`]+@[^\s/"'`]+"#,
            ),
            (
                "SECRET_KV_LITERAL",
                r#"(?i)\b(?:api_?key|secret_?key|access_?token|auth_?token|client_?secret|private_?key|password|passwd|db_?pass)\b\s*[:=]\s*["'][^"'\n]{8,}["']"#,
                r#"(?i)\b(?:api_?key|secret_?key|access_?token|auth_?token|client_?secret|private_?key|password|passwd|db_?pass)\b\s*[:=]\s*["'][^"'\n]{8,}["']"#,
            ),
        ];

        let scan_patterns: Vec<&str> = specs.iter().map(|(_, s, _)| *s).collect();
        let scan_set = RegexSet::new(scan_patterns).expect("built-in secret RegexSet must compile");
        let rules = specs
            .iter()
            .map(|(name, scan_pattern, redact_pattern)| SecretRule {
                name,
                scan_pattern,
                redact_regex: Regex::new(redact_pattern).expect("built-in secret regex must compile"),
            })
            .collect();

        Self { scan_set, rules }
    }

    /// Returns the pattern string for a rule (used internally for diagnostics/tests).
    pub fn rule_names(&self) -> Vec<&'static str> {
        self.rules.iter().map(|r| {
            let _ = r.scan_pattern;
            r.name
        }).collect()
    }
}

impl SecretGuard for DefaultSecretGuard {
    fn scan_outgoing(&self, text: &str) -> Result<(), SecretBlockedError> {
        let matches = self.scan_set.matches(text);
        if !matches.matched_any() {
            return Ok(());
        }
        let rules: Vec<String> = matches
            .into_iter()
            .map(|idx| self.rules[idx].name.to_owned())
            .collect();
        tracing::warn!(rules = ?rules, "secret guard blocked outgoing payload");
        Err(SecretBlockedError { rules })
    }

    fn redact_for_trace(&self, text: &str) -> String {
        if !self.scan_set.is_match(text) {
            return text.to_owned();
        }
        let mut out = text.to_owned();
        for rule in &self.rules {
            let replacement = format!("<REDACTED:{}>", rule.name);
            out = rule.redact_regex.replace_all(&out, replacement.as_str()).into_owned();
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_all_major_secret_classes_without_leaking_secret_text() {
        let guard = DefaultSecretGuard::new();

        let cases = [
            (
                "AWS_ACCESS_KEY",
                concat!("let k = \"", "AKIA", "IOSFODNN7EXAMPLE\";"),
            ),
            (
                "OPENAI_KEY",
                concat!("OPENAI_API_KEY=", "sk-proj-", "abcdefghijklmnopqrstuvwxyz1234"),
            ),
            (
                "ANTHROPIC_KEY",
                concat!("ANTHROPIC=", "sk-ant-api03-", "abcdefghijklmnopqrstuvwxyz1234"),
            ),
            (
                "GITHUB_TOKEN",
                concat!("token = ", "ghp_", "1234567890abcdefghijklmnopqrstuvwxyz"),
            ),
            (
                "GITHUB_TOKEN",
                concat!("pat = ", "github_pat_", "11ABCDEFG0123456789_abcdefghijklmnop"),
            ),
            (
                "GITLAB_TOKEN",
                concat!("glpat-", "abcdef1234567890abcdef"),
            ),
            (
                "SLACK_TOKEN",
                concat!("xoxb-", "123456789012-", "1234567890123-", "abcdefghijklmnop"),
            ),
            (
                "GOOGLE_API_KEY",
                concat!("AIza", "SyDaGmWKa4JsXZ-HjGw7ISLn_3namBGew12"),
            ),
            (
                "JWT",
                concat!(
                    "eyJhbGciOiJIUzI1NiJ9.",
                    "eyJzdWIiOiIxMjM0NTY3ODkwIn0.",
                    "dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U"
                ),
            ),
            (
                "CREDENTIALED_URI",
                "DATABASE_URL=postgres://admin:supersecretpass@db.example.com:5432/prod",
            ),
            (
                "PEM_PRIVATE_KEY",
                concat!(
                    "-----BEGIN ",
                    "RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA\n-----END RSA PRIVATE KEY-----"
                ),
            ),
            (
                "SECRET_KV_LITERAL",
                "const password = \"my_super_secret_pw\";",
            ),
        ];

        for (expected_rule, payload) in cases {
            let err = guard
                .scan_outgoing(payload)
                .expect_err(&format!("expected block for {expected_rule}"));
            assert!(
                err.rules.contains(&expected_rule.to_owned()),
                "expected {expected_rule} in {:?} for payload",
                err.rules
            );
            // Error display must never contain the secret text itself
            let msg = err.to_string();
            assert!(!msg.contains(concat!("AKIA", "IOSFODNN7EXAMPLE")));
            assert!(!msg.contains("supersecretpass"));
            assert!(!msg.contains("my_super_secret_pw"));
        }
    }

    #[test]
    fn allows_clean_code_and_redacts_for_trace() {
        let guard = DefaultSecretGuard::new();
        let clean = "fn add(a: i32, b: i32) -> i32 { a + b }\nlet url = \"https://example.com\";";
        assert!(guard.scan_outgoing(clean).is_ok());
        assert_eq!(guard.redact_for_trace(clean), clean);

        let mixed = concat!(
            "connect(\"postgres://user:s3cr3tpw@localhost:5432/app\") // ",
            "sk-ant-api03-",
            "abcdefghijklmnopqrstuvwxyz"
        );
        let redacted = guard.redact_for_trace(mixed);
        assert!(redacted.contains("<REDACTED:CREDENTIALED_URI>"));
        assert!(redacted.contains("<REDACTED:ANTHROPIC_KEY>"));
        assert!(!redacted.contains("s3cr3tpw"));
        assert!(!redacted.contains(concat!("sk-ant-", "api03")));
    }
}

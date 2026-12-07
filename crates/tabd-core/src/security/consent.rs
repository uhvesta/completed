//! Per-workspace hosted-backend egress consent store and `local_only` loopback validation.

use std::fs;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Errors returned by [`ConsentStore`] or `local_only` URL checks.
#[derive(Debug, Error)]
pub enum ConsentError {
    #[error("local_only=true forbids non-loopback backend URL '{url}'")]
    NonLoopbackUrl { url: String },

    #[error("invalid backend URL '{url}'")]
    InvalidUrl { url: String },

    #[error("failed to read/write consent store at {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("failed to serialize/deserialize consent store JSON: {0}")]
    Json(#[from] serde_json::Error),
}

/// Persisted approval record binding a workspace, backend ID, and exact endpoint URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsentRecord {
    pub workspace_hash: String,
    pub backend_id: String,
    pub endpoint: String,
    pub approved_ts_ms: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ConsentFile {
    #[serde(default)]
    records: Vec<ConsentRecord>,
}

/// Validates that `url` targets a loopback address (`127.0.0.0/8`, `::1`, or `localhost`).
pub fn validate_local_only_url(url: &str) -> Result<(), ConsentError> {
    let host = extract_url_host(url).ok_or_else(|| ConsentError::InvalidUrl {
        url: url.to_owned(),
    })?;

    if is_loopback_host(&host) {
        Ok(())
    } else {
        Err(ConsentError::NonLoopbackUrl {
            url: url.to_owned(),
        })
    }
}

/// Returns `true` if `url` parses cleanly and targets a loopback host.
pub fn is_loopback_url(url: &str) -> bool {
    validate_local_only_url(url).is_ok()
}

fn is_loopback_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

fn extract_url_host(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let (_scheme, rest) = trimmed.split_once("://")?;
    if rest.is_empty() {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() {
        return None;
    }
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, hp)| hp)
        .unwrap_or(authority);

    if let Some(after_open) = host_port.strip_prefix('[') {
        let (ipv6, tail) = after_open.split_once(']')?;
        if !tail.is_empty() && !tail.starts_with(':') {
            return None;
        }
        if ipv6.is_empty() {
            return None;
        }
        return Some(ipv6.to_owned());
    }

    let host = match host_port.rsplit_once(':') {
        Some((h, port)) if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => h,
        Some(_) => return None,
        None => host_port,
    };

    if host.is_empty() {
        None
    } else {
        Some(host.to_owned())
    }
}

/// Thread-safe store tracking per-workspace hosted-backend egress approval.
pub struct ConsentStore {
    path: Option<PathBuf>,
    state: Mutex<ConsentFile>,
}

impl ConsentStore {
    /// Creates an ephemeral in-memory `ConsentStore` (useful in tests).
    pub fn in_memory() -> Self {
        Self {
            path: None,
            state: Mutex::new(ConsentFile::default()),
        }
    }

    /// Loads an existing JSON consent file at `path`, or initializes an empty store if missing.
    pub fn load_or_default(path: PathBuf) -> Result<Self, ConsentError> {
        let state = if path.exists() {
            let raw = fs::read_to_string(&path).map_err(|source| ConsentError::Io {
                path: path.display().to_string(),
                source,
            })?;
            if raw.trim().is_empty() {
                ConsentFile::default()
            } else {
                serde_json::from_str(&raw)?
            }
        } else {
            ConsentFile::default()
        };

        Ok(Self {
            path: Some(path),
            state: Mutex::new(state),
        })
    }

    /// Returns `true` iff the exact `(workspace_hash, backend_id, endpoint)` tuple was approved.
    pub fn is_approved(&self, workspace_hash: &str, backend_id: &str, endpoint: &str) -> bool {
        let guard = self.state.lock().expect("consent mutex poisoned");
        guard.records.iter().any(|r| {
            r.workspace_hash == workspace_hash
                && r.backend_id == backend_id
                && r.endpoint == endpoint
        })
    }

    /// Records egress approval for `(workspace_hash, backend_id, endpoint)` and persists to disk.
    pub fn approve(
        &self,
        workspace_hash: impl Into<String>,
        backend_id: impl Into<String>,
        endpoint: impl Into<String>,
        ts_ms: u64,
    ) -> Result<(), ConsentError> {
        let workspace_hash = workspace_hash.into();
        let backend_id = backend_id.into();
        let endpoint = endpoint.into();

        let mut guard = self.state.lock().expect("consent mutex poisoned");
        if let Some(existing) = guard
            .records
            .iter_mut()
            .find(|r| r.workspace_hash == workspace_hash && r.backend_id == backend_id)
        {
            existing.endpoint = endpoint;
            existing.approved_ts_ms = ts_ms;
        } else {
            guard.records.push(ConsentRecord {
                workspace_hash,
                backend_id,
                endpoint,
                approved_ts_ms: ts_ms,
            });
        }
        self.persist_locked(&guard)
    }

    /// Revokes stored approval for `(workspace_hash, backend_id)`. Returns `true` if removed.
    pub fn revoke(&self, workspace_hash: &str, backend_id: &str) -> Result<bool, ConsentError> {
        let mut guard = self.state.lock().expect("consent mutex poisoned");
        let before = guard.records.len();
        guard
            .records
            .retain(|r| !(r.workspace_hash == workspace_hash && r.backend_id == backend_id));
        let changed = guard.records.len() != before;
        if changed {
            self.persist_locked(&guard)?;
        }
        Ok(changed)
    }

    /// Lists all approved backend records for `workspace_hash`.
    pub fn list_for_workspace(&self, workspace_hash: &str) -> Vec<ConsentRecord> {
        let guard = self.state.lock().expect("consent mutex poisoned");
        guard
            .records
            .iter()
            .filter(|r| r.workspace_hash == workspace_hash)
            .cloned()
            .collect()
    }

    fn persist_locked(&self, data: &ConsentFile) -> Result<(), ConsentError> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|source| ConsentError::Io {
                    path: parent.display().to_string(),
                    source,
                })?;
            }
        }
        let json = serde_json::to_string_pretty(data)?;
        fs::write(path, json).map_err(|source| ConsentError::Io {
            path: path.display().to_string(),
            source,
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_only_loopback_validation() {
        assert!(validate_local_only_url("http://127.0.0.1:8080/v1").is_ok());
        assert!(validate_local_only_url("http://localhost:11434").is_ok());
        assert!(validate_local_only_url("http://[::1]:8080/completion").is_ok());
        assert!(validate_local_only_url("https://127.0.0.1/api").is_ok());

        assert!(matches!(
            validate_local_only_url("https://api.openai.com/v1"),
            Err(ConsentError::NonLoopbackUrl { .. })
        ));
        assert!(matches!(
            validate_local_only_url("http://127.0.0.1.evil.com/v1"),
            Err(ConsentError::NonLoopbackUrl { .. })
        ));
        assert!(matches!(
            validate_local_only_url("http://0.0.0.0:8080"),
            Err(ConsentError::NonLoopbackUrl { .. })
        ));
        assert!(matches!(
            validate_local_only_url("http://192.168.1.10:8080"),
            Err(ConsentError::NonLoopbackUrl { .. })
        ));
        assert!(matches!(
            validate_local_only_url("not-a-url"),
            Err(ConsentError::InvalidUrl { .. })
        ));
    }

    #[test]
    fn consent_store_persists_and_checks_exact_endpoint() {
        let dir = std::env::temp_dir().join(format!("tabd_consent_test_{}", std::process::id()));
        let path = dir.join("consent.json");
        let _ = fs::remove_dir_all(&dir);

        {
            let store = ConsentStore::load_or_default(path.clone()).unwrap();
            assert!(!store.is_approved("ws1", "anthropic", "https://api.anthropic.com"));

            store
                .approve("ws1", "anthropic", "https://api.anthropic.com", 12345)
                .unwrap();
            assert!(store.is_approved("ws1", "anthropic", "https://api.anthropic.com"));
            assert!(!store.is_approved("ws1", "anthropic", "https://evil.example.com"));
            assert!(!store.is_approved("ws2", "anthropic", "https://api.anthropic.com"));
        }

        // Reload from disk and verify persistence
        let reloaded = ConsentStore::load_or_default(path.clone()).unwrap();
        assert!(reloaded.is_approved("ws1", "anthropic", "https://api.anthropic.com"));
        assert_eq!(reloaded.list_for_workspace("ws1").len(), 1);
        assert!(reloaded.revoke("ws1", "anthropic").unwrap());
        assert!(!reloaded.is_approved("ws1", "anthropic", "https://api.anthropic.com"));

        let _ = fs::remove_dir_all(&dir);
    }
}

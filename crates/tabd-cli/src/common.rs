//! Shared CLI error types, workspace/config resolution, and output helpers.

use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;
use tabd_backends::{BackendAdapter, BackendError};
use tabd_core::{Config, ConfigError, FilterModelError, IgnorePolicyError};
use tabd_engine::EngineError;
use tabd_eval::EvalError;
use tabd_protocol::{HttpProxyError, IpcError, LspServerError};
use thiserror::Error;

/// Unified error type returned by `tabd` CLI subcommands.
#[derive(Debug, Error)]
pub enum CliError {
    #[error("{0}")]
    Usage(String),

    #[error(transparent)]
    Config(#[from] ConfigError),

    #[error(transparent)]
    Backend(#[from] BackendError),

    #[error(transparent)]
    Engine(#[from] EngineError),

    #[error(transparent)]
    Eval(#[from] EvalError),

    #[error(transparent)]
    Lsp(#[from] LspServerError),

    #[error(transparent)]
    Ipc(#[from] IpcError),

    #[error(transparent)]
    HttpProxy(#[from] HttpProxyError),

    #[error(transparent)]
    FilterModel(#[from] FilterModelError),

    #[error(transparent)]
    IgnorePolicy(#[from] IgnorePolicyError),

    #[error("I/O error at {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("keychain error: {0}")]
    Keychain(String),
}

impl CliError {
    pub fn io(path: impl Into<String>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}

/// Resolves the workspace root directory, canonicalizing when the path exists on disk
/// so `tabd lsp` and `tabd status` agree on the workspace hash even through symlinks.
pub fn resolve_workspace_root(explicit: Option<&Path>) -> Option<PathBuf> {
    let raw = match explicit {
        Some(p) => p.to_path_buf(),
        None => std::env::current_dir().ok()?,
    };
    Some(fs::canonicalize(&raw).unwrap_or(raw))
}

/// Returns candidate user-level config paths in precedence order.
pub fn user_config_candidates() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        paths.push(PathBuf::from(xdg).join("tabd").join("config.toml"));
    }
    if let Some(default_path) = Config::default_path() {
        if !paths.contains(&default_path) {
            paths.push(default_path);
        }
    }
    if let Some(home) = dirs::home_dir() {
        let dot_config = home.join(".config").join("tabd").join("config.toml");
        if !paths.contains(&dot_config) {
            paths.push(dot_config);
        }
    }
    paths
}

/// Preferred target path when writing a new user-level config file (`tabd config init`).
pub fn preferred_user_config_path() -> PathBuf {
    user_config_candidates()
        .into_iter()
        .next()
        .unwrap_or_else(|| PathBuf::from(".tabd.toml"))
}

/// Loads configuration using precedence:
/// `workspace/.tabd.toml` > `--config <path>` > user config (`~/.config/tabd/config.toml`) > `Config::default()`.
pub fn load_lsp_config(
    workspace_root: Option<&Path>,
    explicit_config: Option<&Path>,
) -> Result<(Config, Option<PathBuf>), CliError> {
    if let Some(ws) = workspace_root {
        let ws_cfg = ws.join(".tabd.toml");
        if ws_cfg.is_file() {
            let cfg = Config::load_toml(&ws_cfg)?;
            return Ok((cfg, Some(ws_cfg)));
        }
    }

    if let Some(path) = explicit_config {
        let cfg = Config::load_toml(path)?;
        return Ok((cfg, Some(path.to_path_buf())));
    }

    for candidate in user_config_candidates() {
        if candidate.is_file() {
            let cfg = Config::load_toml(&candidate)?;
            return Ok((cfg, Some(candidate)));
        }
    }

    let cfg = Config::default();
    cfg.validate()?;
    Ok((cfg, None))
}

/// Loads `--config <path>` if provided, otherwise falls back to `Config::default()`.
pub fn load_explicit_or_default_config(
    explicit_config: Option<&Path>,
) -> Result<Config, CliError> {
    if let Some(path) = explicit_config {
        return Ok(Config::load_toml(path)?);
    }
    let cfg = Config::default();
    cfg.validate()?;
    Ok(cfg)
}

/// Enforces `config.local_only` against a constructed [`BackendAdapter`].
pub fn enforce_local_only(
    config: &Config,
    tier: &str,
    adapter: &dyn BackendAdapter,
) -> Result<(), CliError> {
    if config.local_only && !adapter.is_local() {
        return Err(EngineError::LocalOnlyViolation(format!(
            "{tier} backend '{}' ({})",
            adapter.id(),
            adapter.endpoint_summary()
        ))
        .into());
    }
    Ok(())
}

/// Writes `value` as pretty JSON to `path`, creating parent directories if needed.
pub fn write_json_file<T: Serialize>(path: &Path, value: &T) -> Result<(), CliError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|err| CliError::io(parent.display().to_string(), err))?;
        }
    }
    let json = serde_json::to_string_pretty(value)?;
    fs::write(path, json).map_err(|err| CliError::io(path.display().to_string(), err))?;
    Ok(())
}

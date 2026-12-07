//! Shared error type for `tabd-eval`.

use tabd_backends::BackendError;
use tabd_core::{ConfigError, FilterModelError, IgnorePolicyError, PositionError};
use tabd_engine::{EngineError, PromptError, SessionError};
use thiserror::Error;

/// Errors returned across `tabd-eval` trace logging, replay, benchmark, export, and training.
#[derive(Debug, Error)]
pub enum EvalError {
    #[error("I/O error at '{path}': {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("JSON serialization/deserialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("engine error: {0}")]
    Engine(#[from] EngineError),

    #[error("session error: {0}")]
    Session(#[from] SessionError),

    #[error("configuration error: {0}")]
    Config(#[from] ConfigError),

    #[error("prompt builder error: {0}")]
    Prompt(#[from] PromptError),

    #[error("backend error: {0}")]
    Backend(#[from] BackendError),

    #[error("filter model error: {0}")]
    FilterModel(#[from] FilterModelError),

    #[error("ignore policy error: {0}")]
    IgnorePolicy(#[from] IgnorePolicyError),

    #[error("position codec error: {0}")]
    Position(#[from] PositionError),

    #[error("invalid evaluation data: {0}")]
    InvalidData(String),

    #[error("insufficient training samples: got {count}, require at least {min_samples}")]
    InsufficientTrainingData { count: usize, min_samples: usize },
}

impl EvalError {
    pub(crate) fn io(path: impl Into<String>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}

use std::path::PathBuf;
use thiserror::Error;

/// Unified error type for `uagent-core` and driver implementations.
#[derive(Debug, Error)]
pub enum CoreError {
    #[error("configuration error: {0}")]
    Config(String),

    #[error("failed to read config file {path}: {source}")]
    ConfigRead {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("failed to parse TOML config {path}: {source}")]
    ConfigParse {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },

    #[error("unknown provider '{0}'")]
    UnknownProvider(String),

    #[error("provider process failed to start ({command}): {source}")]
    SpawnFailed {
        command: String,
        #[source]
        source: std::io::Error,
    },

    #[error("protocol error from {provider}: {message}")]
    Protocol { provider: String, message: String },

    #[error("provider '{provider}' exited unexpectedly: {detail}")]
    ProcessExited { provider: String, detail: String },

    #[error("unsupported operation for {provider}: {operation}")]
    Unsupported { provider: String, operation: String },

    #[error("session not found: {0}")]
    SessionNotFound(String),

    #[error("storage error: {0}")]
    Storage(#[from] rusqlite::Error),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, CoreError>;

use thiserror::Error;

/// Errors produced by end-to-end encrypted workspace synchronization.
#[derive(Debug, Error)]
pub enum SyncError {
    #[error("crypto error: {0}")]
    Crypto(String),

    #[error("http error: {0}")]
    Http(String),

    #[error("authentication error: {0}")]
    Auth(String),

    #[error("serialization error: {0}")]
    Serialization(String),

    #[error("invalid sync configuration: {0}")]
    InvalidConfig(String),

    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),

    #[error("sync conflict: {0}")]
    Conflict(String),

    #[error("provider error: {0}")]
    Provider(String),
}

impl From<reqwest::Error> for SyncError {
    fn from(err: reqwest::Error) -> Self {
        Self::Http(err.to_string())
    }
}

impl From<serde_json::Error> for SyncError {
    fn from(err: serde_json::Error) -> Self {
        Self::Serialization(err.to_string())
    }
}

use thiserror::Error;

/// Errors returned by SFTP, local filesystem, transfer queue, and remote edit operations.
#[derive(Debug, Error)]
pub enum SftpError {
    #[error("SFTP protocol error: {0}")]
    Protocol(#[from] russh_sftp::client::error::Error),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("file watcher error: {0}")]
    Notify(#[from] notify::Error),

    #[error("transfer cancelled")]
    Cancelled,

    #[error("invalid path: {0}")]
    InvalidPath(String),

    #[error("not found: {0}")]
    NotFound(String),

    #[error("failed to launch external editor: {0}")]
    Open(String),

    #[error("{0}")]
    Other(String),
}

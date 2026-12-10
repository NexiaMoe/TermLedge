use thiserror::Error;

/// Errors returned by vault, cryptographic, keychain, and SSH keygen operations.
#[derive(Debug, Error)]
pub enum VaultError {
    /// Vault has already been initialized with a master password.
    #[error("vault is already initialized")]
    AlreadyInitialized,

    /// Vault has not been initialized yet.
    #[error("vault is not initialized")]
    NotInitialized,

    /// Vault is currently locked and must be unlocked before accessing secrets.
    #[error("vault is locked")]
    Locked,

    /// Master password or raw key failed verification.
    #[error("invalid master password")]
    InvalidPassword,

    /// Master password does not meet minimum length requirements.
    #[error("master password must be at least 4 characters")]
    PasswordTooShort,

    /// Requested secret ID does not exist in the vault.
    #[error("secret not found: {0}")]
    SecretNotFound(String),

    /// Cryptographic operation (KDF, encryption, or decryption) failed.
    #[error("cryptographic error: {0}")]
    Crypto(String),

    /// SQLite database error.
    #[error("database error: {0}")]
    Database(#[from] rusqlite::Error),

    /// OS keychain operation failed.
    #[error("keychain error: {0}")]
    Keychain(String),

    /// SSH key generation or encoding failed.
    #[error("ssh key error: {0}")]
    SshKey(String),

    /// Invalid input parameter.
    #[error("invalid input: {0}")]
    InvalidInput(String),

    /// Filesystem I/O error.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

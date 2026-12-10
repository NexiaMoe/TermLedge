pub mod google_drive;
pub mod rest;
pub mod s3;
pub mod webdav;

use std::time::Duration;

use crate::envelope::EncryptedEnvelope;
use crate::error::SyncError;

pub use google_drive::{
    DEFAULT_GOOGLE_API_BASE_URL, DEFAULT_GOOGLE_AUTH_URL, DEFAULT_GOOGLE_TOKEN_URL,
    GOOGLE_DRIVE_APPDATA_SCOPE, GoogleDriveProvider, OAuthTokens, PkceChallenge,
    build_google_auth_url, drive_file_name, refresh_google_token, run_loopback_pkce_flow,
};
pub use rest::RestProvider;
pub use s3::{S3Provider, SignedS3Headers, sign_s3_request};
pub use webdav::WebDavProvider;

pub(crate) fn build_http_client() -> Result<reqwest::Client, SyncError> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent("TermLedge-Sync/0.1")
        .build()
        .map_err(|e| SyncError::Http(format!("failed to build HTTP client: {e}")))
}

pub(crate) fn validate_http_url(url: &str, field: &str) -> Result<String, SyncError> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err(SyncError::InvalidConfig(format!("{field} cannot be empty")));
    }
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        return Err(SyncError::InvalidConfig(format!(
            "{field} must start with http:// or https://"
        )));
    }
    Ok(trimmed.to_string())
}

/// Enum-dispatched sync backend supporting all TermLedge Phase 4 providers.
pub enum SyncProvider {
    WebDav(WebDavProvider),
    Rest(RestProvider),
    S3(S3Provider),
    GoogleDrive(GoogleDriveProvider),
}

impl SyncProvider {
    /// Pulls the encrypted envelope from the remote provider, returning `Ok(None)` if
    /// no remote object exists yet (e.g. HTTP 404).
    pub async fn pull(&self) -> Result<Option<EncryptedEnvelope>, SyncError> {
        match self {
            Self::WebDav(p) => p.pull().await,
            Self::Rest(p) => p.pull().await,
            Self::S3(p) => p.pull().await,
            Self::GoogleDrive(p) => p.pull().await,
        }
    }

    /// Uploads the encrypted envelope to the remote provider.
    pub async fn push(&self, env: &EncryptedEnvelope) -> Result<(), SyncError> {
        match self {
            Self::WebDav(p) => p.push(env).await,
            Self::Rest(p) => p.push(env).await,
            Self::S3(p) => p.push(env).await,
            Self::GoogleDrive(p) => p.push(env).await,
        }
    }
}

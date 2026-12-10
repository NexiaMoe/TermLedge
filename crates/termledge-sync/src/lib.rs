//! Phase 4: Client-side end-to-end encrypted sync (Google Drive and
//! custom WebDAV/S3/REST endpoints).

pub mod config;
pub mod engine;
pub mod envelope;
pub mod error;
pub mod providers;

pub use config::SyncTargetConfig;
pub use engine::{SyncOutcome, sync_workspace};
pub use envelope::{
    ENVELOPE_VERSION, EncryptedEnvelope, KDF_ARGON2ID, KDF_RAW, SYNC_BUNDLE_VERSION, SyncBundle,
    SyncKeyMaterial, decrypt_bundle, encrypt_bundle, merge_bundles,
};
pub use error::SyncError;
pub use providers::{
    DEFAULT_GOOGLE_API_BASE_URL, DEFAULT_GOOGLE_AUTH_URL, DEFAULT_GOOGLE_TOKEN_URL,
    GOOGLE_DRIVE_APPDATA_SCOPE, GoogleDriveProvider, OAuthTokens, PkceChallenge, RestProvider,
    S3Provider, SignedS3Headers, SyncProvider, WebDavProvider, build_google_auth_url,
    drive_file_name, refresh_google_token, run_loopback_pkce_flow, sign_s3_request,
};

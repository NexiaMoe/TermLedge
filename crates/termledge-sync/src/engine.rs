use chrono::Utc;
use tracing::{debug, info};

use crate::config::SyncTargetConfig;
use crate::envelope::{
    SyncBundle, SyncKeyMaterial, decrypt_bundle, encrypt_bundle, merge_bundles,
};
use crate::error::SyncError;
use crate::providers::{
    GoogleDriveProvider, RestProvider, S3Provider, SyncProvider, WebDavProvider,
};

/// Result of a complete pull → decrypt → merge → encrypt → push workspace sync cycle.
#[derive(Debug, Clone)]
pub struct SyncOutcome {
    pub merged: SyncBundle,
    pub had_remote: bool,
    pub synced_at: i64,
    pub updated_config: SyncTargetConfig,
}

fn build_provider(
    workspace_id: &str,
    config: &SyncTargetConfig,
) -> Result<SyncProvider, SyncError> {
    match config {
        SyncTargetConfig::Off => Err(SyncError::InvalidConfig(
            "sync target is disabled (Off)".into(),
        )),
        SyncTargetConfig::WebDav {
            url,
            username,
            password,
        } => Ok(SyncProvider::WebDav(WebDavProvider::new(
            url.clone(),
            username.clone(),
            password.clone(),
        )?)),
        SyncTargetConfig::Rest { url, bearer_token } => Ok(SyncProvider::Rest(RestProvider::new(
            url.clone(),
            bearer_token.clone(),
        )?)),
        SyncTargetConfig::S3 {
            endpoint,
            bucket,
            region,
            access_key,
            secret_key,
            object_key,
        } => Ok(SyncProvider::S3(S3Provider::new(
            endpoint.clone(),
            bucket.clone(),
            region.clone(),
            access_key.clone(),
            secret_key.clone(),
            object_key.clone(),
        )?)),
        SyncTargetConfig::GoogleDrive {
            client_id,
            access_token,
            refresh_token,
            file_id,
            api_base_url,
            token_endpoint,
        } => Ok(SyncProvider::GoogleDrive(GoogleDriveProvider::new(
            workspace_id.to_string(),
            client_id.clone(),
            access_token.clone(),
            refresh_token.clone(),
            file_id.clone(),
            api_base_url.clone(),
            token_endpoint.clone(),
        )?)),
    }
}

/// Executes a full client-side end-to-end encrypted sync cycle for a workspace:
///
/// 1. Pulls the remote [`crate::EncryptedEnvelope`] (if any exists).
/// 2. Decrypts and merges the remote [`SyncBundle`] with `local` using deterministic LWW + tombstones.
/// 3. Encrypts the merged bundle with a fresh random nonce (and fresh Argon2id salt when using a passphrase).
/// 4. Pushes the new ciphertext envelope back to the remote provider.
pub async fn sync_workspace(
    local: &SyncBundle,
    config: &SyncTargetConfig,
    key: &SyncKeyMaterial,
) -> Result<SyncOutcome, SyncError> {
    let provider = build_provider(&local.workspace_id, config)?;

    debug!(workspace_id = %local.workspace_id, "pulling remote encrypted sync envelope");
    let remote_env = provider.pull().await?;

    let (merged, had_remote) = match remote_env {
        Some(env) => {
            let remote_bundle = decrypt_bundle(&env, key)?;
            let merged = merge_bundles(local, &remote_bundle);
            (merged, true)
        }
        None => (local.clone(), false),
    };

    let synced_at = Utc::now().timestamp();
    let out_env = encrypt_bundle(&merged, key)?;
    provider.push(&out_env).await?;

    let updated_config = match (&provider, config) {
        (
            SyncProvider::GoogleDrive(gdrive),
            SyncTargetConfig::GoogleDrive {
                client_id,
                refresh_token,
                api_base_url,
                token_endpoint,
                ..
            },
        ) => SyncTargetConfig::GoogleDrive {
            client_id: client_id.clone(),
            access_token: gdrive.current_access_token(),
            refresh_token: refresh_token.clone(),
            file_id: gdrive.current_file_id(),
            api_base_url: api_base_url.clone(),
            token_endpoint: token_endpoint.clone(),
        },
        _ => config.clone(),
    };

    info!(
        workspace_id = %local.workspace_id,
        had_remote,
        hosts = merged.hosts.len(),
        tunnels = merged.tunnels.len(),
        snippets = merged.snippets.len(),
        "completed encrypted workspace sync"
    );

    Ok(SyncOutcome {
        merged,
        had_remote,
        synced_at,
        updated_config,
    })
}

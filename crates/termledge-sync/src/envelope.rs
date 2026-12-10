use std::collections::{BTreeMap, HashMap};
use std::fmt;

use aes_gcm::{
    Aes256Gcm, Key, Nonce,
    aead::{Aead, KeyInit},
};
use argon2::{Algorithm, Argon2, Params, Version};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use rand::Rng;
use serde::{Deserialize, Serialize};
use termledge_core::model::{Host, Snippet, TunnelConfig};
use zeroize::Zeroizing;

use crate::error::SyncError;

/// Current schema version for [`SyncBundle`].
pub const SYNC_BUNDLE_VERSION: u32 = 1;

/// Current schema version for [`EncryptedEnvelope`].
pub const ENVELOPE_VERSION: u32 = 1;

/// KDF identifier when the 32-byte key is supplied directly (e.g. derived from the local vault).
pub const KDF_RAW: &str = "raw";

/// KDF identifier when the 32-byte key is derived from a user passphrase via Argon2id.
pub const KDF_ARGON2ID: &str = "argon2id";

const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 12;
const KEY_LEN: usize = 32;

/// Key material used for client-side E2EE of [`SyncBundle`] payloads.
#[derive(Clone)]
pub enum SyncKeyMaterial {
    /// Pre-derived 32-byte symmetric key (e.g., subkey derived from master vault key).
    RawKey(Zeroizing<[u8; KEY_LEN]>),
    /// User-supplied sync passphrase; stretched via Argon2id with a random per-envelope salt.
    Passphrase(Zeroizing<String>),
}

impl SyncKeyMaterial {
    /// Convenience constructor for [`SyncKeyMaterial::RawKey`].
    #[must_use]
    pub fn raw_key(key: [u8; KEY_LEN]) -> Self {
        Self::RawKey(Zeroizing::new(key))
    }

    /// Convenience constructor for [`SyncKeyMaterial::Passphrase`].
    #[must_use]
    pub fn passphrase(passphrase: impl Into<String>) -> Self {
        Self::Passphrase(Zeroizing::new(passphrase.into()))
    }
}

impl fmt::Debug for SyncKeyMaterial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RawKey(_) => f.write_str("SyncKeyMaterial::RawKey([REDACTED])"),
            Self::Passphrase(_) => f.write_str("SyncKeyMaterial::Passphrase([REDACTED])"),
        }
    }
}

/// Plaintext workspace snapshot encrypted inside an [`EncryptedEnvelope`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SyncBundle {
    pub version: u32,
    pub workspace_id: String,
    pub updated_at: i64,
    #[serde(default)]
    pub hosts: Vec<Host>,
    #[serde(default)]
    pub tunnels: Vec<TunnelConfig>,
    #[serde(default)]
    pub snippets: Vec<Snippet>,
    #[serde(default)]
    pub deleted_host_ids: HashMap<String, i64>,
    #[serde(default)]
    pub deleted_tunnel_ids: HashMap<String, i64>,
    #[serde(default)]
    pub deleted_snippet_ids: HashMap<String, i64>,
}

/// Ciphertext envelope stored on untrusted remote sync providers.
///
/// The remote server only ever sees this JSON structure; no hostnames, credentials,
/// snippets, or tunnel configs are exposed in plaintext.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncryptedEnvelope {
    pub version: u32,
    pub kdf: String,
    pub salt_b64: String,
    pub nonce_b64: String,
    pub ciphertext_b64: String,
    pub updated_at: i64,
}

fn derive_argon2id_key(
    passphrase: &str,
    salt: &[u8; SALT_LEN],
) -> Result<Zeroizing<[u8; KEY_LEN]>, SyncError> {
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, Params::DEFAULT);
    let mut key = Zeroizing::new([0u8; KEY_LEN]);
    argon2
        .hash_password_into(passphrase.as_bytes(), salt, key.as_mut())
        .map_err(|e| SyncError::Crypto(format!("argon2id key derivation failed: {e}")))?;
    Ok(key)
}

/// Encrypts `bundle` with AES-256-GCM using a fresh random 12-byte nonce.
///
/// - When `key` is [`SyncKeyMaterial::Passphrase`], derives a 32-byte key using Argon2id
///   with a fresh random 16-byte salt and records `kdf = "argon2id"`.
/// - When `key` is [`SyncKeyMaterial::RawKey`], uses the 32-byte key directly and records
///   `kdf = "raw"`.
pub fn encrypt_bundle(
    bundle: &SyncBundle,
    key: &SyncKeyMaterial,
) -> Result<EncryptedEnvelope, SyncError> {
    let plaintext = Zeroizing::new(serde_json::to_vec(bundle)?);

    let (kdf, salt_b64, aes_key): (String, String, Zeroizing<[u8; KEY_LEN]>) = match key {
        SyncKeyMaterial::RawKey(raw) => (KDF_RAW.to_string(), String::new(), raw.clone()),
        SyncKeyMaterial::Passphrase(pass) => {
            let mut salt = [0u8; SALT_LEN];
            rand::rng().fill_bytes(&mut salt);
            let derived = derive_argon2id_key(pass.as_str(), &salt)?;
            (KDF_ARGON2ID.to_string(), STANDARD.encode(salt), derived)
        }
    };

    let mut nonce_bytes = [0u8; NONCE_LEN];
    rand::rng().fill_bytes(&mut nonce_bytes);

    let cipher_key = Key::<Aes256Gcm>::from(*aes_key);
    let cipher = Aes256Gcm::new(&cipher_key);
    let nonce = Nonce::from(nonce_bytes);

    let ciphertext = cipher
        .encrypt(&nonce, plaintext.as_slice())
        .map_err(|e| SyncError::Crypto(format!("aes-256-gcm encryption failed: {e}")))?;

    Ok(EncryptedEnvelope {
        version: ENVELOPE_VERSION,
        kdf,
        salt_b64,
        nonce_b64: STANDARD.encode(nonce_bytes),
        ciphertext_b64: STANDARD.encode(ciphertext),
        updated_at: bundle.updated_at,
    })
}

/// Authenticates and decrypts `envelope` via AES-256-GCM back into a [`SyncBundle`].
pub fn decrypt_bundle(
    envelope: &EncryptedEnvelope,
    key: &SyncKeyMaterial,
) -> Result<SyncBundle, SyncError> {
    if envelope.version != ENVELOPE_VERSION {
        return Err(SyncError::Crypto(format!(
            "unsupported envelope version: {}",
            envelope.version
        )));
    }

    let aes_key: Zeroizing<[u8; KEY_LEN]> = match (envelope.kdf.as_str(), key) {
        (KDF_RAW, SyncKeyMaterial::RawKey(raw)) => raw.clone(),
        (KDF_ARGON2ID, SyncKeyMaterial::Passphrase(pass)) => {
            let salt_vec = STANDARD
                .decode(&envelope.salt_b64)
                .map_err(|e| SyncError::Crypto(format!("invalid base64 salt: {e}")))?;
            let salt: [u8; SALT_LEN] = salt_vec.try_into().map_err(|_| {
                SyncError::Crypto(format!("expected {SALT_LEN}-byte salt for argon2id"))
            })?;
            derive_argon2id_key(pass.as_str(), &salt)?
        }
        (kdf, _) => {
            return Err(SyncError::Crypto(format!(
                "key material does not match envelope kdf '{kdf}'"
            )));
        }
    };

    let nonce_vec = STANDARD
        .decode(&envelope.nonce_b64)
        .map_err(|e| SyncError::Crypto(format!("invalid base64 nonce: {e}")))?;
    let nonce_bytes: [u8; NONCE_LEN] = nonce_vec
        .try_into()
        .map_err(|_| SyncError::Crypto(format!("expected {NONCE_LEN}-byte aes-gcm nonce")))?;

    let ciphertext = STANDARD
        .decode(&envelope.ciphertext_b64)
        .map_err(|e| SyncError::Crypto(format!("invalid base64 ciphertext: {e}")))?;

    let cipher_key = Key::<Aes256Gcm>::from(*aes_key);
    let cipher = Aes256Gcm::new(&cipher_key);
    let nonce = Nonce::from(nonce_bytes);

    let plaintext = Zeroizing::new(cipher.decrypt(&nonce, ciphertext.as_slice()).map_err(
        |_| SyncError::Crypto("aes-256-gcm authentication failed (wrong key or tampered data)".into()),
    )?);

    let bundle: SyncBundle = serde_json::from_slice(&plaintext)?;
    Ok(bundle)
}

fn union_tombstones(
    local: &HashMap<String, i64>,
    remote: &HashMap<String, i64>,
) -> HashMap<String, i64> {
    let mut merged = local.clone();
    for (id, &ts) in remote {
        merged
            .entry(id.clone())
            .and_modify(|existing| {
                if ts > *existing {
                    *existing = ts;
                }
            })
            .or_insert(ts);
    }
    merged
}

/// Performs a deterministic Last-Write-Wins (LWW) + tombstone merge of `local` and `remote`.
///
/// - Tombstone maps are unioned, preserving the latest deletion timestamp per ID.
/// - Hosts are merged by `id` using `host.updated_at` (with bundle `updated_at` as tie-breaker)
///   and suppressed if a tombstone exists with `deleted_at >= host.updated_at`.
/// - Tunnels and snippets are merged by `id` (preferring the bundle with higher `updated_at`
///   when both define the same ID) and suppressed if present in their tombstone map.
/// - All resulting vectors are ordered deterministically by `id`.
#[must_use]
pub fn merge_bundles(local: &SyncBundle, remote: &SyncBundle) -> SyncBundle {
    let deleted_host_ids = union_tombstones(&local.deleted_host_ids, &remote.deleted_host_ids);
    let deleted_tunnel_ids =
        union_tombstones(&local.deleted_tunnel_ids, &remote.deleted_tunnel_ids);
    let deleted_snippet_ids =
        union_tombstones(&local.deleted_snippet_ids, &remote.deleted_snippet_ids);

    let prefer_remote_on_tie = remote.updated_at > local.updated_at;

    // Hosts: LWW by `host.updated_at`, suppressed if deleted at or after `host.updated_at`.
    let mut hosts_by_id: BTreeMap<String, Host> = BTreeMap::new();
    for host in &local.hosts {
        if deleted_host_ids
            .get(&host.id)
            .is_some_and(|&del_ts| del_ts >= host.updated_at)
        {
            continue;
        }
        hosts_by_id.insert(host.id.clone(), host.clone());
    }
    for host in &remote.hosts {
        if deleted_host_ids
            .get(&host.id)
            .is_some_and(|&del_ts| del_ts >= host.updated_at)
        {
            continue;
        }
        match hosts_by_id.get(&host.id) {
            None => {
                hosts_by_id.insert(host.id.clone(), host.clone());
            }
            Some(existing) => {
                if host.updated_at > existing.updated_at
                    || (host.updated_at == existing.updated_at && prefer_remote_on_tie)
                {
                    hosts_by_id.insert(host.id.clone(), host.clone());
                }
            }
        }
    }

    // Tunnels: merged by ID + tombstones.
    let mut tunnels_by_id: BTreeMap<String, TunnelConfig> = BTreeMap::new();
    for tunnel in &local.tunnels {
        if deleted_tunnel_ids.contains_key(&tunnel.id) {
            continue;
        }
        tunnels_by_id.insert(tunnel.id.clone(), tunnel.clone());
    }
    for tunnel in &remote.tunnels {
        if deleted_tunnel_ids.contains_key(&tunnel.id) {
            continue;
        }
        if !tunnels_by_id.contains_key(&tunnel.id) || prefer_remote_on_tie {
            tunnels_by_id.insert(tunnel.id.clone(), tunnel.clone());
        }
    }

    // Snippets: merged by ID + tombstones.
    let mut snippets_by_id: BTreeMap<String, Snippet> = BTreeMap::new();
    for snippet in &local.snippets {
        if deleted_snippet_ids.contains_key(&snippet.id) {
            continue;
        }
        snippets_by_id.insert(snippet.id.clone(), snippet.clone());
    }
    for snippet in &remote.snippets {
        if deleted_snippet_ids.contains_key(&snippet.id) {
            continue;
        }
        if !snippets_by_id.contains_key(&snippet.id) || prefer_remote_on_tie {
            snippets_by_id.insert(snippet.id.clone(), snippet.clone());
        }
    }

    let workspace_id = if !local.workspace_id.is_empty() {
        local.workspace_id.clone()
    } else {
        remote.workspace_id.clone()
    };

    SyncBundle {
        version: local.version.max(remote.version).max(SYNC_BUNDLE_VERSION),
        workspace_id,
        updated_at: local.updated_at.max(remote.updated_at),
        hosts: hosts_by_id.into_values().collect(),
        tunnels: tunnels_by_id.into_values().collect(),
        snippets: snippets_by_id.into_values().collect(),
        deleted_host_ids,
        deleted_tunnel_ids,
        deleted_snippet_ids,
    }
}

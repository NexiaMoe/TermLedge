use std::fmt;
use std::path::Path;
use std::str::FromStr;
use std::time::{Duration, Instant};

use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::crypto::{self, KEY_LEN, NONCE_LEN, SALT_LEN};
use crate::error::VaultError;

/// Default auto-lock timeout in seconds (15 minutes).
pub const DEFAULT_AUTO_LOCK_SECS: u64 = 15 * 60;

/// Minimum allowed length (in Unicode scalar values) for a master password.
const MIN_MASTER_PASSWORD_LEN: usize = 4;

/// Category of a secret stored inside the encrypted vault.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VaultSecretKind {
    Password,
    SshKey,
    Passphrase,
}

impl VaultSecretKind {
    /// Stable string representation stored in SQLite.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Password => "password",
            Self::SshKey => "ssh_key",
            Self::Passphrase => "passphrase",
        }
    }
}

impl fmt::Display for VaultSecretKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for VaultSecretKind {
    type Err = VaultError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "password" => Ok(Self::Password),
            "ssh_key" => Ok(Self::SshKey),
            "passphrase" => Ok(Self::Passphrase),
            other => Err(VaultError::InvalidInput(format!(
                "unknown vault secret kind: {other}"
            ))),
        }
    }
}

/// Unencrypted metadata describing a secret stored in the vault.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultSecretMeta {
    pub id: String,
    pub label: String,
    pub kind: VaultSecretKind,
    pub created_at: i64,
    pub updated_at: i64,
}

/// SQLite-backed zero-knowledge credential vault protected by Argon2id + AES-256-GCM.
pub struct Vault {
    conn: Connection,
    master_key: Option<Zeroizing<[u8; KEY_LEN]>>,
    last_activity: Instant,
    auto_lock_secs: u64,
}

impl Vault {
    /// Open or create a persistent vault database at `path`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, VaultError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        Self::from_connection(conn)
    }

    /// Open an ephemeral in-memory vault database (useful for testing).
    pub fn open_in_memory() -> Result<Self, VaultError> {
        let conn = Connection::open_in_memory()?;
        Self::from_connection(conn)
    }

    fn from_connection(conn: Connection) -> Result<Self, VaultError> {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS vault_meta (
                id INTEGER PRIMARY KEY CHECK(id = 1),
                salt BLOB NOT NULL,
                verifier_nonce BLOB NOT NULL,
                verifier_ct BLOB NOT NULL
            );
            CREATE TABLE IF NOT EXISTS vault_secrets (
                id TEXT PRIMARY KEY,
                label TEXT NOT NULL,
                kind TEXT NOT NULL,
                nonce BLOB NOT NULL,
                ciphertext BLOB NOT NULL,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
            );",
        )?;

        Ok(Self {
            conn,
            master_key: None,
            last_activity: Instant::now(),
            auto_lock_secs: DEFAULT_AUTO_LOCK_SECS,
        })
    }

    /// Return `true` if the vault has been initialized with a master password.
    pub fn is_initialized(&self) -> Result<bool, VaultError> {
        let exists: Option<i64> = self
            .conn
            .query_row("SELECT id FROM vault_meta WHERE id = 1", [], |row| {
                row.get(0)
            })
            .optional()?;
        Ok(exists.is_some())
    }

    /// Return `true` if the master key is currently loaded in memory.
    #[must_use]
    pub fn is_unlocked(&self) -> bool {
        self.master_key.is_some()
    }

    /// Initialize a new vault with `master_password` and leave it unlocked.
    ///
    /// Fails with [`VaultError::PasswordTooShort`] if the password is shorter than 4 characters,
    /// or [`VaultError::AlreadyInitialized`] if the vault was already created.
    pub fn create(&mut self, master_password: &str) -> Result<(), VaultError> {
        if master_password.chars().count() < MIN_MASTER_PASSWORD_LEN {
            return Err(VaultError::PasswordTooShort);
        }
        if self.is_initialized()? {
            return Err(VaultError::AlreadyInitialized);
        }

        let salt = crypto::generate_salt();
        let key = crypto::derive_key(master_password.as_bytes(), &salt)?;
        let (verifier_ct, verifier_nonce) = crypto::create_verifier(&key)?;

        self.conn.execute(
            "INSERT INTO vault_meta (id, salt, verifier_nonce, verifier_ct) VALUES (1, ?1, ?2, ?3)",
            params![salt.as_slice(), verifier_nonce.as_slice(), verifier_ct.as_slice()],
        )?;

        self.master_key = Some(key);
        self.touch();
        Ok(())
    }

    /// Unlock an initialized vault by verifying `master_password` against the stored sentinel.
    pub fn unlock(&mut self, master_password: &str) -> Result<(), VaultError> {
        let meta = self.load_meta()?;
        let key = crypto::derive_key(master_password.as_bytes(), &meta.salt)?;
        crypto::verify_key(&key, &meta.verifier_nonce, &meta.verifier_ct)?;

        self.master_key = Some(key);
        self.touch();
        Ok(())
    }

    /// Unlock an initialized vault using a raw 32-byte master key (e.g. loaded from OS keychain).
    ///
    /// The key is verified against the stored verifier sentinel before being accepted.
    pub fn unlock_with_raw_key(&mut self, key: [u8; KEY_LEN]) -> Result<(), VaultError> {
        let key = Zeroizing::new(key);
        let meta = self.load_meta()?;
        crypto::verify_key(&key, &meta.verifier_nonce, &meta.verifier_ct)?;

        self.master_key = Some(key);
        self.touch();
        Ok(())
    }

    /// Export a copy of the currently unlocked 32-byte master key (wrapped in [`Zeroizing`]),
    /// or `None` if the vault is locked.
    #[must_use]
    pub fn export_raw_key(&self) -> Option<Zeroizing<[u8; KEY_LEN]>> {
        self.master_key.clone()
    }

    /// Lock the vault, zeroizing and dropping the in-memory master key.
    pub fn lock(&mut self) {
        self.master_key = None;
    }

    /// Configure the inactivity auto-lock duration in minutes (`0` disables auto-lock).
    pub fn set_auto_lock_mins(&mut self, mins: u16) {
        self.auto_lock_secs = u64::from(mins) * 60;
    }

    /// Configure the inactivity auto-lock duration in seconds (`0` disables auto-lock).
    pub fn set_auto_lock_secs(&mut self, secs: u64) {
        self.auto_lock_secs = secs;
    }

    /// Return the configured auto-lock timeout in seconds (`0` means disabled).
    #[must_use]
    pub fn auto_lock_secs(&self) -> u64 {
        self.auto_lock_secs
    }

    /// Record vault activity, resetting the inactivity auto-lock timer.
    pub fn touch(&mut self) {
        self.last_activity = Instant::now();
    }

    /// Lock the vault if it is currently unlocked and the inactivity timeout has elapsed.
    ///
    /// Returns `true` if the vault was locked by this check, `false` otherwise.
    pub fn check_auto_lock(&mut self) -> bool {
        if self.master_key.is_some()
            && self.auto_lock_secs > 0
            && self.last_activity.elapsed() >= Duration::from_secs(self.auto_lock_secs)
        {
            self.lock();
            return true;
        }
        false
    }

    /// Encrypt and insert or update a secret in the vault.
    ///
    /// If `id` is `None`, a new UUID v4 identifier is generated.
    pub fn put_secret(
        &mut self,
        id: Option<&str>,
        label: &str,
        kind: VaultSecretKind,
        plaintext: &[u8],
    ) -> Result<VaultSecretMeta, VaultError> {
        self.check_auto_lock();
        let key = self.master_key.as_ref().ok_or(VaultError::Locked)?;

        let secret_id = match id {
            Some(existing) if !existing.trim().is_empty() => existing.to_string(),
            Some(_) => {
                return Err(VaultError::InvalidInput(
                    "secret id must not be empty".to_string(),
                ));
            }
            None => Uuid::new_v4().to_string(),
        };

        let (ciphertext, nonce) = crypto::encrypt(key, plaintext)?;
        let now = Utc::now().timestamp();

        let existing_created_at: Option<i64> = self
            .conn
            .query_row(
                "SELECT created_at FROM vault_secrets WHERE id = ?1",
                params![&secret_id],
                |row| row.get(0),
            )
            .optional()?;

        let created_at = existing_created_at.unwrap_or(now);

        self.conn.execute(
            "INSERT INTO vault_secrets (id, label, kind, nonce, ciphertext, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(id) DO UPDATE SET
                label = excluded.label,
                kind = excluded.kind,
                nonce = excluded.nonce,
                ciphertext = excluded.ciphertext,
                updated_at = excluded.updated_at",
            params![
                &secret_id,
                label,
                kind.as_str(),
                nonce.as_slice(),
                ciphertext.as_slice(),
                created_at,
                now,
            ],
        )?;

        self.touch();

        Ok(VaultSecretMeta {
            id: secret_id,
            label: label.to_string(),
            kind,
            created_at,
            updated_at: now,
        })
    }

    /// Decrypt and return the plaintext bytes of the secret identified by `id`.
    pub fn get_secret(&mut self, id: &str) -> Result<Zeroizing<Vec<u8>>, VaultError> {
        self.check_auto_lock();
        let key = self.master_key.as_ref().ok_or(VaultError::Locked)?;

        let row: Option<(Vec<u8>, Vec<u8>)> = self
            .conn
            .query_row(
                "SELECT nonce, ciphertext FROM vault_secrets WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;

        let (nonce_vec, ciphertext) =
            row.ok_or_else(|| VaultError::SecretNotFound(id.to_string()))?;

        let nonce: [u8; NONCE_LEN] = nonce_vec.try_into().map_err(|_| {
            VaultError::Crypto("stored secret nonce has invalid length".to_string())
        })?;

        let plaintext = crypto::decrypt(key, &nonce, &ciphertext)?;
        self.touch();
        Ok(plaintext)
    }

    /// List metadata for all secrets stored in the vault without exposing any plaintext.
    pub fn list_secrets(&self) -> Result<Vec<VaultSecretMeta>, VaultError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, label, kind, created_at, updated_at
             FROM vault_secrets
             ORDER BY created_at ASC, label ASC",
        )?;

        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
            ))
        })?;

        let mut secrets = Vec::new();
        for row in rows {
            let (id, label, kind_str, created_at, updated_at) = row?;
            let kind = VaultSecretKind::from_str(&kind_str)?;
            secrets.push(VaultSecretMeta {
                id,
                label,
                kind,
                created_at,
                updated_at,
            });
        }
        Ok(secrets)
    }

    /// Delete the secret identified by `id` from the vault.
    pub fn delete_secret(&mut self, id: &str) -> Result<(), VaultError> {
        self.check_auto_lock();
        if self.master_key.is_none() {
            return Err(VaultError::Locked);
        }

        let affected = self
            .conn
            .execute("DELETE FROM vault_secrets WHERE id = ?1", params![id])?;
        if affected == 0 {
            return Err(VaultError::SecretNotFound(id.to_string()));
        }

        self.touch();
        Ok(())
    }

    fn load_meta(&self) -> Result<VaultMeta, VaultError> {
        let row: Option<(Vec<u8>, Vec<u8>, Vec<u8>)> = self
            .conn
            .query_row(
                "SELECT salt, verifier_nonce, verifier_ct FROM vault_meta WHERE id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;

        let (salt_vec, nonce_vec, verifier_ct) = row.ok_or(VaultError::NotInitialized)?;

        let salt: [u8; SALT_LEN] = salt_vec
            .try_into()
            .map_err(|_| VaultError::Crypto("stored salt has invalid length".to_string()))?;
        let verifier_nonce: [u8; NONCE_LEN] = nonce_vec.try_into().map_err(|_| {
            VaultError::Crypto("stored verifier nonce has invalid length".to_string())
        })?;

        Ok(VaultMeta {
            salt,
            verifier_nonce,
            verifier_ct,
        })
    }
}

struct VaultMeta {
    salt: [u8; SALT_LEN],
    verifier_nonce: [u8; NONCE_LEN],
    verifier_ct: Vec<u8>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn create_unlock_and_reject_wrong_password() {
        let mut vault = Vault::open_in_memory().unwrap();
        assert!(!vault.is_initialized().unwrap());
        assert!(!vault.is_unlocked());

        // Reject empty and short passwords.
        assert!(matches!(vault.create(""), Err(VaultError::PasswordTooShort)));
        assert!(matches!(
            vault.create("abc"),
            Err(VaultError::PasswordTooShort)
        ));
        assert!(!vault.is_initialized().unwrap());

        // Create with valid password.
        vault.create("super-secret-master").unwrap();
        assert!(vault.is_initialized().unwrap());
        assert!(vault.is_unlocked());

        // Creating a second time must fail.
        assert!(matches!(
            vault.create("another-pass"),
            Err(VaultError::AlreadyInitialized)
        ));

        // Lock and try wrong password.
        vault.lock();
        assert!(!vault.is_unlocked());
        assert!(matches!(
            vault.unlock("wrong-password"),
            Err(VaultError::InvalidPassword)
        ));
        assert!(!vault.is_unlocked());

        // Unlock with right password.
        vault.unlock("super-secret-master").unwrap();
        assert!(vault.is_unlocked());
    }

    #[test]
    fn put_list_get_update_delete_and_lock_enforcement() {
        let mut vault = Vault::open_in_memory().unwrap();
        vault.create("vault-pass-123").unwrap();

        let meta1 = vault
            .put_secret(
                None,
                "Production Bastion",
                VaultSecretKind::Password,
                b"p@ssw0rd!",
            )
            .unwrap();
        let meta2 = vault
            .put_secret(
                Some("ssh-key-1"),
                "Deploy Key",
                VaultSecretKind::SshKey,
                b"-----BEGIN OPENSSH PRIVATE KEY-----",
            )
            .unwrap();
        let meta3 = vault
            .put_secret(
                Some("passphrase-1"),
                "Deploy Key Passphrase",
                VaultSecretKind::Passphrase,
                b"key-passphrase",
            )
            .unwrap();

        assert_eq!(meta2.id, "ssh-key-1");
        assert_eq!(meta3.kind, VaultSecretKind::Passphrase);

        let list = vault.list_secrets().unwrap();
        assert_eq!(list.len(), 3);
        assert!(list.iter().any(|m| m.id == meta1.id && m.label == "Production Bastion"));
        assert!(list.iter().any(|m| m.id == "ssh-key-1" && m.kind == VaultSecretKind::SshKey));

        let secret1 = vault.get_secret(&meta1.id).unwrap();
        assert_eq!(secret1.as_slice(), b"p@ssw0rd!");

        // Update existing secret by ID.
        let updated = vault
            .put_secret(
                Some(&meta1.id),
                "Production Bastion (Rotated)",
                VaultSecretKind::Password,
                b"new-p@ssw0rd!",
            )
            .unwrap();
        assert_eq!(updated.id, meta1.id);
        assert_eq!(updated.created_at, meta1.created_at);
        assert_eq!(
            vault.get_secret(&meta1.id).unwrap().as_slice(),
            b"new-p@ssw0rd!"
        );

        // Lock blocks get_secret, put_secret, and delete_secret.
        vault.lock();
        assert!(matches!(
            vault.get_secret(&meta1.id),
            Err(VaultError::Locked)
        ));
        assert!(matches!(
            vault.put_secret(None, "Blocked", VaultSecretKind::Password, b"nope"),
            Err(VaultError::Locked)
        ));
        assert!(matches!(
            vault.delete_secret(&meta1.id),
            Err(VaultError::Locked)
        ));

        // Listing metadata still works while locked (contains no secrets).
        assert_eq!(vault.list_secrets().unwrap().len(), 3);

        // Unlock and delete.
        vault.unlock("vault-pass-123").unwrap();
        vault.delete_secret(&meta1.id).unwrap();
        assert_eq!(vault.list_secrets().unwrap().len(), 2);
        assert!(matches!(
            vault.get_secret(&meta1.id),
            Err(VaultError::SecretNotFound(_))
        ));
        assert!(matches!(
            vault.delete_secret(&meta1.id),
            Err(VaultError::SecretNotFound(_))
        ));
    }

    #[test]
    fn corrupted_ciphertext_fails_gcm_auth() {
        let mut vault = Vault::open_in_memory().unwrap();
        vault.create("integrity-pass").unwrap();

        let meta = vault
            .put_secret(None, "API Token", VaultSecretKind::Password, b"top-secret-token")
            .unwrap();

        // Tamper with a single bit in the stored ciphertext.
        let mut ct: Vec<u8> = vault
            .conn
            .query_row(
                "SELECT ciphertext FROM vault_secrets WHERE id = ?1",
                params![&meta.id],
                |row| row.get(0),
            )
            .unwrap();
        ct[0] ^= 0x01;
        vault
            .conn
            .execute(
                "UPDATE vault_secrets SET ciphertext = ?1 WHERE id = ?2",
                params![ct.as_slice(), &meta.id],
            )
            .unwrap();

        assert!(matches!(
            vault.get_secret(&meta.id),
            Err(VaultError::Crypto(_))
        ));
    }

    #[test]
    fn auto_lock_timer_locks_cleanly() {
        let mut vault = Vault::open_in_memory().unwrap();
        vault.create("timer-pass").unwrap();
        vault.set_auto_lock_mins(5);
        assert_eq!(vault.auto_lock_secs(), 300);
        assert!(!vault.check_auto_lock());
        assert!(vault.is_unlocked());

        // Simulate elapsed inactivity beyond timeout.
        vault.last_activity = Instant::now() - Duration::from_secs(301);
        assert!(vault.check_auto_lock());
        assert!(!vault.is_unlocked());
        // Subsequent check on an already locked vault returns false.
        assert!(!vault.check_auto_lock());

        // Unlock, backdate, and ensure get_secret also respects auto-lock.
        vault.unlock("timer-pass").unwrap();
        let meta = vault
            .put_secret(None, "AutoLockSecret", VaultSecretKind::Password, b"abc")
            .unwrap();
        vault.set_auto_lock_secs(10);
        vault.last_activity = Instant::now() - Duration::from_secs(15);
        assert!(matches!(
            vault.get_secret(&meta.id),
            Err(VaultError::Locked)
        ));
        assert!(!vault.is_unlocked());

        // Disabling auto-lock (0 mins) never auto-locks.
        vault.unlock("timer-pass").unwrap();
        vault.set_auto_lock_mins(0);
        vault.last_activity = Instant::now() - Duration::from_secs(9999);
        assert!(!vault.check_auto_lock());
        assert!(vault.is_unlocked());
    }

    #[test]
    fn raw_key_export_and_unlock_across_reopen() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("vault.db");

        let raw_key = {
            let mut vault = Vault::open(&db_path).unwrap();
            vault.create("persistent-pass").unwrap();
            vault
                .put_secret(
                    Some("host-1"),
                    "Host 1",
                    VaultSecretKind::Password,
                    b"hunter2",
                )
                .unwrap();
            vault.export_raw_key().unwrap()
        };

        let mut reopened = Vault::open(&db_path).unwrap();
        assert!(reopened.is_initialized().unwrap());
        assert!(!reopened.is_unlocked());
        assert!(reopened.export_raw_key().is_none());

        // Wrong raw key must fail verifier check.
        let mut wrong_key = *raw_key;
        wrong_key[0] ^= 0xFF;
        assert!(matches!(
            reopened.unlock_with_raw_key(wrong_key),
            Err(VaultError::InvalidPassword)
        ));

        // Correct raw key unlocks and decrypts existing secret.
        reopened.unlock_with_raw_key(*raw_key).unwrap();
        assert!(reopened.is_unlocked());
        assert_eq!(
            reopened.get_secret("host-1").unwrap().as_slice(),
            b"hunter2"
        );
    }
}

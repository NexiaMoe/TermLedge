use aes_gcm::{
    Aes256Gcm, Key, Nonce,
    aead::{Aead, KeyInit},
};
use argon2::{Algorithm, Argon2, Params, Version};
use rand::Rng;
use zeroize::Zeroizing;

use crate::error::VaultError;

/// Sentinel plaintext encrypted into `vault_meta` to verify the master key on unlock.
pub const VAULT_VERIFIER: &[u8] = b"TERMLEDGE_VAULT_V1";

/// Length of the Argon2id salt in bytes.
pub const SALT_LEN: usize = 16;

/// Length of the AES-256-GCM nonce in bytes.
pub const NONCE_LEN: usize = 12;

/// Length of the derived AES-256 key in bytes.
pub const KEY_LEN: usize = 32;

/// Generate a cryptographically secure random 16-byte salt.
#[must_use]
pub fn generate_salt() -> [u8; SALT_LEN] {
    let mut salt = [0u8; SALT_LEN];
    rand::rng().fill_bytes(&mut salt);
    salt
}

/// Derive a 32-byte encryption key from `password` and `salt` using Argon2id (v19).
///
/// Uses OWASP-recommended default Argon2id parameters (`19 MiB` memory, `2` iterations,
/// `1` lane), which complete in well under 100ms on modern CPUs.
pub fn derive_key(
    password: &[u8],
    salt: &[u8; SALT_LEN],
) -> Result<Zeroizing<[u8; KEY_LEN]>, VaultError> {
    derive_key_with_params(password, salt, Params::DEFAULT)
}

/// Derive a 32-byte encryption key from `password` and `salt` using Argon2id (v19)
/// with custom [`argon2::Params`].
pub fn derive_key_with_params(
    password: &[u8],
    salt: &[u8; SALT_LEN],
    params: Params,
) -> Result<Zeroizing<[u8; KEY_LEN]>, VaultError> {
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut key = Zeroizing::new([0u8; KEY_LEN]);
    argon2
        .hash_password_into(password, salt, key.as_mut())
        .map_err(|e| VaultError::Crypto(format!("argon2id derivation failed: {e}")))?;
    Ok(key)
}

/// Encrypt `plaintext` using AES-256-GCM with a freshly generated random 12-byte nonce.
///
/// Returns `(ciphertext_with_tag, nonce)`.
pub fn encrypt(
    key: &[u8; KEY_LEN],
    plaintext: &[u8],
) -> Result<(Vec<u8>, [u8; NONCE_LEN]), VaultError> {
    let cipher_key = Key::<Aes256Gcm>::from(*key);
    let cipher = Aes256Gcm::new(&cipher_key);

    let mut nonce_bytes = [0u8; NONCE_LEN];
    rand::rng().fill_bytes(&mut nonce_bytes);
    let nonce = Nonce::from(nonce_bytes);

    let ciphertext = cipher
        .encrypt(&nonce, plaintext)
        .map_err(|e| VaultError::Crypto(format!("aes-256-gcm encryption failed: {e}")))?;

    Ok((ciphertext, nonce_bytes))
}

/// Decrypt `ciphertext` using AES-256-GCM with the provided `key` and `nonce`.
///
/// The returned plaintext is wrapped in [`Zeroizing`] so it is wiped from memory on drop.
pub fn decrypt(
    key: &[u8; KEY_LEN],
    nonce: &[u8; NONCE_LEN],
    ciphertext: &[u8],
) -> Result<Zeroizing<Vec<u8>>, VaultError> {
    let cipher_key = Key::<Aes256Gcm>::from(*key);
    let cipher = Aes256Gcm::new(&cipher_key);
    let nonce = Nonce::from(*nonce);

    let plaintext = cipher
        .decrypt(&nonce, ciphertext)
        .map_err(|_| VaultError::Crypto("aes-256-gcm authentication failed".to_string()))?;

    Ok(Zeroizing::new(plaintext))
}

/// Encrypt [`VAULT_VERIFIER`] with `key` to produce a `(ciphertext, nonce)` verifier pair.
pub fn create_verifier(key: &[u8; KEY_LEN]) -> Result<(Vec<u8>, [u8; NONCE_LEN]), VaultError> {
    encrypt(key, VAULT_VERIFIER)
}

/// Verify that `key` decrypts `(nonce, ciphertext)` back to [`VAULT_VERIFIER`].
///
/// Returns [`VaultError::InvalidPassword`] if decryption fails or the sentinel does not match.
pub fn verify_key(
    key: &[u8; KEY_LEN],
    nonce: &[u8; NONCE_LEN],
    ciphertext: &[u8],
) -> Result<(), VaultError> {
    let decrypted = decrypt(key, nonce, ciphertext).map_err(|_| VaultError::InvalidPassword)?;
    if decrypted.as_slice() == VAULT_VERIFIER {
        Ok(())
    } else {
        Err(VaultError::InvalidPassword)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derive_key_deterministic_and_salt_sensitive() {
        let salt1 = [0x11u8; SALT_LEN];
        let salt2 = [0x22u8; SALT_LEN];

        let k1 = derive_key(b"master-password", &salt1).unwrap();
        let k1_again = derive_key(b"master-password", &salt1).unwrap();
        let k2 = derive_key(b"master-password", &salt2).unwrap();
        let k3 = derive_key(b"different-password", &salt1).unwrap();

        assert_eq!(*k1, *k1_again);
        assert_ne!(*k1, *k2);
        assert_ne!(*k1, *k3);
    }

    #[test]
    fn encrypt_decrypt_roundtrip_and_tamper_detection() {
        let key = [0x42u8; KEY_LEN];
        let plaintext = b"sensitive credential payload";

        let (ct1, nonce1) = encrypt(&key, plaintext).unwrap();
        let (ct2, nonce2) = encrypt(&key, plaintext).unwrap();
        assert_ne!(nonce1, nonce2);
        assert_ne!(ct1, ct2);

        let pt = decrypt(&key, &nonce1, &ct1).unwrap();
        assert_eq!(pt.as_slice(), plaintext);

        // Tamper ciphertext.
        let mut bad_ct = ct1.clone();
        bad_ct[0] ^= 0x80;
        assert!(matches!(
            decrypt(&key, &nonce1, &bad_ct),
            Err(VaultError::Crypto(_))
        ));

        // Tamper nonce.
        let mut bad_nonce = nonce1;
        bad_nonce[0] ^= 0x01;
        assert!(matches!(
            decrypt(&key, &bad_nonce, &ct1),
            Err(VaultError::Crypto(_))
        ));

        // Wrong key.
        let wrong_key = [0x43u8; KEY_LEN];
        assert!(matches!(
            decrypt(&wrong_key, &nonce1, &ct1),
            Err(VaultError::Crypto(_))
        ));
    }

    #[test]
    fn verifier_accepts_valid_key_and_rejects_wrong_key() {
        let key = [0xABu8; KEY_LEN];
        let wrong_key = [0xACu8; KEY_LEN];

        let (ct, nonce) = create_verifier(&key).unwrap();
        verify_key(&key, &nonce, &ct).unwrap();
        assert!(matches!(
            verify_key(&wrong_key, &nonce, &ct),
            Err(VaultError::InvalidPassword)
        ));
    }
}

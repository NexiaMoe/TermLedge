use zeroize::Zeroizing;

use crate::crypto::KEY_LEN;
use crate::error::VaultError;

/// Service identifier registered in the OS keychain.
pub const KEYCHAIN_SERVICE: &str = "com.termledge.vault";

/// Account / entry name for the vault master key in the OS keychain.
pub const KEYCHAIN_USER: &str = "master-key";

fn entry() -> Result<keyring::Entry, VaultError> {
    keyring::Entry::new(KEYCHAIN_SERVICE, KEYCHAIN_USER)
        .map_err(|e| VaultError::Keychain(format!("failed to initialize keychain entry: {e}")))
}

/// Encode a 32-byte master key as hex and store it in the OS keychain.
pub fn store_key_hex(key: &[u8; KEY_LEN]) -> Result<(), VaultError> {
    let encoded = Zeroizing::new(hex::encode(key));
    entry()?
        .set_password(&encoded)
        .map_err(|e| VaultError::Keychain(format!("failed to store master key in keychain: {e}")))
}

/// Load and hex-decode the 32-byte master key from the OS keychain.
///
/// Returns `Ok(None)` if no entry is stored in the OS keychain.
pub fn load_key_hex() -> Result<Option<Zeroizing<[u8; KEY_LEN]>>, VaultError> {
    match entry()?.get_password() {
        Ok(secret) => {
            let secret = Zeroizing::new(secret);
            let bytes = Zeroizing::new(
                hex::decode(secret.trim())
                    .map_err(|e| VaultError::Keychain(format!("invalid hex key in keychain: {e}")))?,
            );
            if bytes.len() != KEY_LEN {
                return Err(VaultError::Keychain(format!(
                    "keychain key has invalid length: expected {KEY_LEN} bytes, got {}",
                    bytes.len()
                )));
            }
            let mut key = Zeroizing::new([0u8; KEY_LEN]);
            key.copy_from_slice(&bytes);
            Ok(Some(key))
        }
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(VaultError::Keychain(format!(
            "failed to load master key from keychain: {e}"
        ))),
    }
}

/// Delete the stored master key from the OS keychain.
///
/// Succeeds silently if no entry is currently present.
pub fn delete_key() -> Result<(), VaultError> {
    match entry()?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(VaultError::Keychain(format!(
            "failed to delete master key from keychain: {e}"
        ))),
    }
}

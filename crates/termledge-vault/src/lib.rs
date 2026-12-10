//! Phase 3: Zero-knowledge credential vault (Argon2id + AES-256-GCM),
//! OS keychain integration, and SSH keypair generation.

pub mod crypto;
pub mod error;
pub mod keychain;
pub mod keygen;
pub mod vault;

pub use crypto::{
    KEY_LEN, NONCE_LEN, SALT_LEN, VAULT_VERIFIER, create_verifier, decrypt, derive_key,
    derive_key_with_params, encrypt, generate_salt, verify_key,
};
pub use error::VaultError;
pub use keychain::{
    KEYCHAIN_SERVICE, KEYCHAIN_USER, delete_key, load_key_hex, store_key_hex,
};
pub use keygen::{GeneratedKeypair, KeypairAlgo, generate_ssh_keypair};
pub use vault::{DEFAULT_AUTO_LOCK_SECS, Vault, VaultSecretKind, VaultSecretMeta};

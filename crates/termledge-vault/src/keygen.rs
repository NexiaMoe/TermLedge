use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use ssh_key::{
    Algorithm, HashAlg, LineEnding, PrivateKey,
    private::{KeypairData, RsaKeypair},
};
use zeroize::Zeroizing;

use crate::error::VaultError;

/// Supported SSH keypair algorithms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeypairAlgo {
    /// Ed25519 (recommended modern default).
    Ed25519,
    /// RSA 4096-bit.
    Rsa4096,
    /// RSA 2048-bit (faster generation, useful for compatibility and tests).
    Rsa2048,
}

/// Result of generating an SSH keypair and writing it to disk.
#[derive(Debug, Clone)]
pub struct GeneratedKeypair {
    /// Path to the written OpenSSH private key file.
    pub private_key_path: PathBuf,
    /// Path to the written OpenSSH public key file (`<name>.pub`).
    pub public_key_path: PathBuf,
    /// PEM-encoded OpenSSH private key (zeroized on drop).
    pub private_key_pem: Zeroizing<String>,
    /// OpenSSH single-line public key (e.g. `ssh-ed25519 AAAA... comment`).
    pub public_key_openssh: String,
    /// SHA-256 fingerprint string (e.g. `SHA256:...`).
    pub fingerprint: String,
}

/// Generate a new SSH keypair, optionally encrypt it with `passphrase`, and write both
/// private (`0600` on Unix) and `<name>.pub` files into `output_dir`.
pub fn generate_ssh_keypair(
    algo: KeypairAlgo,
    name: &str,
    comment: &str,
    passphrase: Option<&str>,
    output_dir: &Path,
) -> Result<GeneratedKeypair, VaultError> {
    validate_key_name(name)?;
    std::fs::create_dir_all(output_dir)?;

    let mut rng = rand::rng();
    let mut private_key = match algo {
        KeypairAlgo::Ed25519 => {
            let mut key = PrivateKey::random(&mut rng, Algorithm::Ed25519)
                .map_err(|e| VaultError::SshKey(format!("ed25519 keygen failed: {e}")))?;
            key.set_comment(comment);
            key
        }
        KeypairAlgo::Rsa4096 => {
            let kp = RsaKeypair::random(&mut rng, 4096)
                .map_err(|e| VaultError::SshKey(format!("rsa-4096 keygen failed: {e}")))?;
            PrivateKey::new(KeypairData::from(kp), comment)
                .map_err(|e| VaultError::SshKey(format!("rsa-4096 wrap failed: {e}")))?
        }
        KeypairAlgo::Rsa2048 => {
            let kp = RsaKeypair::random(&mut rng, 2048)
                .map_err(|e| VaultError::SshKey(format!("rsa-2048 keygen failed: {e}")))?;
            PrivateKey::new(KeypairData::from(kp), comment)
                .map_err(|e| VaultError::SshKey(format!("rsa-2048 wrap failed: {e}")))?
        }
    };

    let public_key_openssh = private_key
        .public_key()
        .to_openssh()
        .map_err(|e| VaultError::SshKey(format!("public key encoding failed: {e}")))?;
    let fingerprint = private_key.fingerprint(HashAlg::Sha256).to_string();

    if let Some(pass) = passphrase.filter(|p| !p.is_empty()) {
        private_key = private_key
            .encrypt(&mut rng, pass)
            .map_err(|e| VaultError::SshKey(format!("private key encryption failed: {e}")))?;
    }

    let private_key_pem = private_key
        .to_openssh(LineEnding::LF)
        .map_err(|e| VaultError::SshKey(format!("private key encoding failed: {e}")))?;

    let private_key_path = output_dir.join(name);
    let public_key_path = output_dir.join(format!("{name}.pub"));

    write_private_key_file(&private_key_path, private_key_pem.as_bytes())?;
    std::fs::write(&public_key_path, format!("{public_key_openssh}\n"))?;

    Ok(GeneratedKeypair {
        private_key_path,
        public_key_path,
        private_key_pem,
        public_key_openssh,
        fingerprint,
    })
}

fn validate_key_name(name: &str) -> Result<(), VaultError> {
    if name.trim().is_empty() {
        return Err(VaultError::InvalidInput(
            "keypair name must not be empty".to_string(),
        ));
    }
    let mut components = Path::new(name).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) if !name.contains(['/', '\\']) => Ok(()),
        _ => Err(VaultError::InvalidInput(format!(
            "invalid keypair name: {name}"
        ))),
    }
}

fn write_private_key_file(path: &Path, contents: &[u8]) -> Result<(), VaultError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(contents)?;
        file.sync_all()?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }

    #[cfg(not(unix))]
    {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)?;
        file.write_all(contents)?;
        file.sync_all()?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ssh_key::PublicKey;
    use tempfile::tempdir;

    #[test]
    fn ed25519_keypair_generation_roundtrip_and_permissions() {
        let dir = tempdir().unwrap();
        let generated = generate_ssh_keypair(
            KeypairAlgo::Ed25519,
            "id_termledge_ed25519",
            "ops@termledge.local",
            None,
            dir.path(),
        )
        .unwrap();

        assert!(generated.private_key_path.exists());
        assert!(generated.public_key_path.exists());
        assert!(generated.fingerprint.starts_with("SHA256:"));
        assert!(generated.public_key_openssh.starts_with("ssh-ed25519 "));
        assert!(generated.public_key_openssh.ends_with("ops@termledge.local"));

        // Verify 0600 permissions on Unix.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&generated.private_key_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Round-trip parse private & public keys from disk.
        let disk_priv = std::fs::read_to_string(&generated.private_key_path).unwrap();
        let parsed_priv = PrivateKey::from_openssh(&disk_priv).unwrap();
        assert!(!parsed_priv.is_encrypted());
        assert_eq!(parsed_priv.algorithm(), Algorithm::Ed25519);
        assert_eq!(
            parsed_priv.fingerprint(HashAlg::Sha256).to_string(),
            generated.fingerprint
        );

        let disk_pub = std::fs::read_to_string(&generated.public_key_path).unwrap();
        let parsed_pub = PublicKey::from_openssh(disk_pub.trim()).unwrap();
        assert_eq!(parsed_pub.key_data(), parsed_priv.public_key().key_data());
        assert_eq!(parsed_pub.comment().as_str().unwrap(), "ops@termledge.local");
    }

    #[test]
    fn ed25519_passphrase_protected_keypair_roundtrip() {
        let dir = tempdir().unwrap();
        let generated = generate_ssh_keypair(
            KeypairAlgo::Ed25519,
            "id_encrypted",
            "enc@termledge.local",
            Some("correct-horse-battery-staple"),
            dir.path(),
        )
        .unwrap();

        let disk_priv = std::fs::read_to_string(&generated.private_key_path).unwrap();
        let parsed = PrivateKey::from_openssh(&disk_priv).unwrap();
        assert!(parsed.is_encrypted());

        // Wrong passphrase must fail.
        assert!(parsed.decrypt("wrong-passphrase").is_err());

        // Correct passphrase decrypts cleanly and matches fingerprint/comment.
        let decrypted = parsed.decrypt("correct-horse-battery-staple").unwrap();
        assert!(!decrypted.is_encrypted());
        assert_eq!(decrypted.algorithm(), Algorithm::Ed25519);
        assert_eq!(
            decrypted.fingerprint(HashAlg::Sha256).to_string(),
            generated.fingerprint
        );
        assert_eq!(decrypted.comment().as_str().unwrap(), "enc@termledge.local");
    }

    #[test]
    fn rsa2048_keypair_generation_roundtrip() {
        let dir = tempdir().unwrap();
        let generated = generate_ssh_keypair(
            KeypairAlgo::Rsa2048,
            "id_rsa_test",
            "rsa@termledge.local",
            None,
            dir.path(),
        )
        .unwrap();

        let disk_priv = std::fs::read_to_string(&generated.private_key_path).unwrap();
        let parsed = PrivateKey::from_openssh(&disk_priv).unwrap();
        assert!(!parsed.is_encrypted());
        assert_eq!(
            parsed.fingerprint(HashAlg::Sha256).to_string(),
            generated.fingerprint
        );
        assert!(generated.public_key_openssh.starts_with("ssh-rsa "));
    }

    #[test]
    fn rejects_invalid_keypair_names() {
        let dir = tempdir().unwrap();
        for bad in ["", "   ", "../escape", "sub/dir", "a\\b"] {
            assert!(matches!(
                generate_ssh_keypair(KeypairAlgo::Ed25519, bad, "c", None, dir.path()),
                Err(VaultError::InvalidInput(_))
            ));
        }
    }
}

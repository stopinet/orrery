//! Ed25519 manifest signature verification and streaming SHA-256 digest checks.
//!
//! Uses `ring` (already in the workspace dependency tree via `kube`).

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ring::digest::{Context, SHA256};
use ring::signature::{ED25519, UnparsedPublicKey};

use crate::UpdateError;

/// Optional Ed25519 public key (base64-encoded raw 32-byte key) embedded at build
/// time by CI from `ORRERY_UPDATE_PUBLIC_KEY`.
///
/// Builds compiled without a key still check for updates but refuse to
/// self-install unverified binaries (falling back to notify-only mode).
pub const EMBEDDED_PUBLIC_KEY_B64: Option<&str> = option_env!("ORRERY_UPDATE_PUBLIC_KEY");

/// Decoded 32-byte raw Ed25519 public key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublicKey([u8; 32]);

impl PublicKey {
    /// Decodes a base64-encoded 32-byte raw Ed25519 public key.
    pub fn from_base64(encoded: &str) -> Result<Self, UpdateError> {
        let bytes = STANDARD
            .decode(encoded.trim())
            .map_err(|e| UpdateError::Verification(format!("invalid public key base64: {e}")))?;
        let raw: [u8; 32] = bytes.try_into().map_err(|v: Vec<u8>| {
            UpdateError::Verification(format!(
                "expected 32-byte Ed25519 public key, got {} bytes",
                v.len()
            ))
        })?;
        Ok(Self(raw))
    }

    /// Returns the embedded build-time public key, if one was configured and non-empty.
    pub fn embedded() -> Result<Option<Self>, UpdateError> {
        let Some(raw) = EMBEDDED_PUBLIC_KEY_B64
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Ok(None);
        };
        Self::from_base64(raw).map(Some)
    }

    /// Verifies a base64-encoded 64-byte raw Ed25519 signature over `message`.
    pub fn verify_base64(&self, message: &[u8], signature_b64: &str) -> Result<(), UpdateError> {
        let sig_bytes = STANDARD
            .decode(signature_b64.trim())
            .map_err(|e| UpdateError::Verification(format!("invalid signature base64: {e}")))?;
        if sig_bytes.len() != 64 {
            return Err(UpdateError::Verification(format!(
                "expected 64-byte Ed25519 signature, got {} bytes",
                sig_bytes.len()
            )));
        }
        UnparsedPublicKey::new(&ED25519, &self.0)
            .verify(message, &sig_bytes)
            .map_err(|_| UpdateError::Verification("manifest Ed25519 signature mismatch".into()))
    }
}

/// Incremental SHA-256 hasher for downloaded release artifacts.
pub struct Sha256Hasher(Context);

impl Sha256Hasher {
    pub fn new() -> Self {
        Self(Context::new(&SHA256))
    }

    pub fn update(&mut self, chunk: &[u8]) {
        self.0.update(chunk);
    }

    /// Finishes the digest and verifies it matches `expected_hex`.
    pub fn verify_hex(self, expected_hex: &str) -> Result<(), UpdateError> {
        let expected = hex::decode(expected_hex.trim())
            .map_err(|e| UpdateError::Verification(format!("invalid expected sha256 hex: {e}")))?;
        let actual = self.0.finish();
        if actual.as_ref() != expected.as_slice() {
            return Err(UpdateError::Verification(format!(
                "SHA-256 mismatch: expected {}, got {}",
                expected_hex.trim().to_ascii_lowercase(),
                hex::encode(actual.as_ref()),
            )));
        }
        Ok(())
    }
}

impl Default for Sha256Hasher {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::rand::SystemRandom;
    use ring::signature::{Ed25519KeyPair, KeyPair as _};

    #[test]
    fn ed25519_verification_accepts_valid_and_rejects_tampered() {
        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let kp = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let pub_b64 = STANDARD.encode(kp.public_key().as_ref());
        let pk = PublicKey::from_base64(&pub_b64).unwrap();

        let msg = br#"{"schema":1,"version":"0.2.0"}"#;
        let sig = kp.sign(msg);
        let sig_b64 = STANDARD.encode(sig.as_ref());

        pk.verify_base64(msg, &sig_b64).unwrap();
        assert!(pk.verify_base64(b"tampered", &sig_b64).is_err());
        assert!(pk.verify_base64(msg, "not-valid-base64!!!").is_err());
    }

    #[test]
    fn sha256_streaming_verification() {
        let mut hasher = Sha256Hasher::new();
        hasher.update(b"hello ");
        hasher.update(b"world");
        hasher
            .verify_hex("b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9")
            .unwrap();

        let mut bad = Sha256Hasher::new();
        bad.update(b"hello world");
        assert!(
            bad.verify_hex("0000000000000000000000000000000000000000000000000000000000000000")
                .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn openssl_update_sign_script_interoperates_with_ring() {
        use std::path::PathBuf;
        use std::process::Command;

        let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../scripts/update-sign.sh");
        if !script.is_file() {
            return;
        }
        let has_openssl = Command::new("openssl")
            .arg("version")
            .output()
            .is_ok_and(|o| o.status.success());
        let has_jq = Command::new("jq")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success());
        if !has_openssl || !has_jq {
            return;
        }

        let dir = crate::install::create_staging_dir("sign-interop").unwrap();
        let key_path = dir.join("test-key.pem");
        let dist_dir = dir.join("dist");
        std::fs::create_dir_all(&dist_dir).unwrap();
        std::fs::write(
            dist_dir.join("orrery-0.2.0-linux-x86_64.tar.gz"),
            b"payload",
        )
        .unwrap();

        let status = Command::new(&script)
            .arg("keygen")
            .arg(&key_path)
            .status()
            .unwrap();
        assert!(status.success(), "update-sign.sh keygen failed");

        let pub_out = Command::new(&script)
            .arg("pubkey")
            .arg(&key_path)
            .output()
            .unwrap();
        assert!(pub_out.status.success(), "update-sign.sh pubkey failed");
        let pub_b64 = String::from_utf8(pub_out.stdout).unwrap();
        let pk = PublicKey::from_base64(&pub_b64).unwrap();

        let status = Command::new(&script)
            .args(["manifest", "0.2.0", "stopinet/orrery"])
            .arg(&dist_dir)
            .status()
            .unwrap();
        assert!(status.success(), "update-sign.sh manifest failed");

        let manifest_path = dist_dir.join("latest.json");
        let status = Command::new(&script)
            .arg("sign")
            .arg(&key_path)
            .arg(&manifest_path)
            .status()
            .unwrap();
        assert!(status.success(), "update-sign.sh sign failed");

        let manifest_bytes = std::fs::read(&manifest_path).unwrap();
        let sig_b64 = std::fs::read_to_string(dist_dir.join("latest.json.sig")).unwrap();
        pk.verify_base64(&manifest_bytes, &sig_b64).unwrap();

        let parsed = crate::manifest::ReleaseManifest::parse(&manifest_bytes, false).unwrap();
        assert_eq!(parsed.version, "0.2.0");
        assert!(parsed.targets.contains_key("x86_64-unknown-linux-gnu"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}

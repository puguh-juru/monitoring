use aes_gcm::aead::{Aead, KeyInit, OsRng};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use anyhow::{anyhow, Context};
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use ed25519_dalek::SigningKey;
use hmac::{Hmac, Mac};
use rand::RngCore;
use sha2::{Digest, Sha256};

type HmacSha256 = Hmac<Sha256>;

#[derive(Clone)]
pub struct KeyRing {
    master: [u8; 32],
    pub ota_signing: SigningKey,
    pub ota_public_hex: String,
    pub ota_key_id: String,
}

impl std::fmt::Debug for KeyRing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyRing")
            .field("ota_public_hex", &self.ota_public_hex)
            .field("ota_key_id", &self.ota_key_id)
            .finish_non_exhaustive()
    }
}

impl KeyRing {
    pub fn new(
        master_material: &str,
        ota_seed_hex: Option<&str>,
        ota_key_id: &str,
    ) -> anyhow::Result<Self> {
        let master: [u8; 32] = Sha256::digest(master_material.as_bytes()).into();
        let signing = match ota_seed_hex {
            Some(hex_seed) => power_core::ota::signing_key_from_hex(hex_seed)
                .map_err(|e| anyhow!("invalid OTA_SIGNING_KEY: {e}"))?,
            None => {
                // Deterministic development seed. Firmware dev key must match this.
                power_core::ota::signing_key_from_seed(&[7u8; 32])
            }
        };
        let ota_public_hex = power_core::ota::public_key_hex(&signing);
        Ok(Self {
            master,
            ota_signing: signing,
            ota_public_hex,
            ota_key_id: ota_key_id.to_string(),
        })
    }

    pub fn encrypt_secret(&self, plaintext: &str) -> anyhow::Result<String> {
        if plaintext.is_empty() {
            return Ok(String::new());
        }
        let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&self.master));
        let mut nonce_bytes = [0u8; 12];
        OsRng.fill_bytes(&mut nonce_bytes);
        let nonce = Nonce::from_slice(&nonce_bytes);
        let ct = cipher
            .encrypt(nonce, plaintext.as_bytes())
            .map_err(|_| anyhow!("encryption failed"))?;
        let mut blob = nonce_bytes.to_vec();
        blob.extend_from_slice(&ct);
        Ok(B64.encode(blob))
    }

    pub fn decrypt_secret(&self, encoded: Option<&str>) -> anyhow::Result<String> {
        let Some(encoded) = encoded.filter(|s| !s.is_empty()) else {
            return Ok(String::new());
        };
        let blob = B64.decode(encoded).context("invalid base64 secret")?;
        if blob.len() < 13 {
            anyhow::bail!("encrypted secret is too short");
        }
        let (nonce_bytes, ct) = blob.split_at(12);
        let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&self.master));
        let pt = cipher
            .decrypt(Nonce::from_slice(nonce_bytes), ct)
            .map_err(|_| anyhow!("decryption failed (wrong MASTER_KEY?)"))?;
        String::from_utf8(pt).context("secret is not UTF-8")
    }

    /// Short-lived HMAC token for device artifact downloads (no session cookie).
    pub fn download_token(&self, artifact_id: &str, exp_unix: i64) -> String {
        let mut mac = <HmacSha256 as Mac>::new_from_slice(&self.master).expect("hmac key");
        mac.update(format!("download:{artifact_id}:{exp_unix}").as_bytes());
        hex::encode(mac.finalize().into_bytes())
    }

    pub fn verify_download_token(&self, artifact_id: &str, exp_unix: i64, token_hex: &str) -> bool {
        let Ok(sig) = hex::decode(token_hex) else {
            return false;
        };
        let mut mac = <HmacSha256 as Mac>::new_from_slice(&self.master).expect("hmac key");
        mac.update(format!("download:{artifact_id}:{exp_unix}").as_bytes());
        mac.verify_slice(&sig).is_ok()
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

pub fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    OsRng.fill_bytes(&mut buf);
    hex::encode(buf)
}

pub fn random_uuid() -> uuid::Uuid {
    uuid::Uuid::new_v4()
}

pub fn hash_password(password: &str) -> anyhow::Result<String> {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|e| anyhow!("password hash failed: {e}"))
}

pub fn verify_password(password: &str, hash: &str) -> bool {
    match PasswordHash::new(hash) {
        Ok(parsed) => Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok(),
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_roundtrip_and_failure_on_wrong_key() {
        let k1 = KeyRing::new("master-one", None, "dev-1").unwrap();
        let enc = k1.encrypt_secret("s3cret").unwrap();
        assert_ne!(enc, "s3cret");
        assert_eq!(k1.decrypt_secret(Some(&enc)).unwrap(), "s3cret");
        assert_eq!(k1.decrypt_secret(Some("")).unwrap(), "");
        let k2 = KeyRing::new("master-two", None, "dev-1").unwrap();
        assert!(k2.decrypt_secret(Some(&enc)).is_err());
    }

    #[test]
    fn download_tokens_are_bound_to_artifact_and_expiry() {
        let k = KeyRing::new("master", None, "dev-1").unwrap();
        let t = k.download_token("a1", 1000);
        assert!(k.verify_download_token("a1", 1000, &t));
        assert!(!k.verify_download_token("a2", 1000, &t));
        assert!(!k.verify_download_token("a1", 1001, &t));
        assert!(!k.verify_download_token("a1", 1000, "zz"));
    }

    #[test]
    fn password_hash_verifies() {
        let h = hash_password("admin12345").unwrap();
        assert!(verify_password("admin12345", &h));
        assert!(!verify_password("wrong", &h));
    }

    #[test]
    fn dev_public_key_is_stable() {
        let k = KeyRing::new("x", None, "dev-1").unwrap();
        assert_eq!(
            k.ota_public_hex,
            power_core::ota::public_key_hex(&power_core::ota::signing_key_from_seed(&[7u8; 32]))
        );
    }
}

//! OTA domain: signed manifests, ESP32 image sanity checks, and job states.

use crate::config::DeviceKind;
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const MANIFEST_VERSION: u32 = 1;
pub const ESP_IMAGE_MAGIC: u8 = 0xE9;
pub const ESP_APP_DESC_MAGIC: u32 = 0xABCD_5432;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ManifestError {
    #[error("manifest serialization failed")]
    Serialization,
    #[error("invalid signing key")]
    InvalidKey,
    #[error("invalid signature encoding")]
    InvalidSignature,
    #[error("signature verification failed")]
    BadSignature,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OtaManifest {
    pub manifest_version: u32,
    pub artifact_id: String,
    pub kind: DeviceKind,
    pub version: String,
    pub version_code: u64,
    pub hardware_model: String,
    pub hardware_revision: Option<String>,
    pub anti_rollback: u64,
    pub size: u64,
    pub sha256: String,
    pub key_id: String,
}

impl OtaManifest {
    /// Deterministic bytes signed by the backend and verified on-device.
    /// Field order is fixed by the struct definition; no whitespace is added.
    pub fn canonical_bytes(&self) -> Result<Vec<u8>, ManifestError> {
        serde_json::to_vec(self).map_err(|_| ManifestError::Serialization)
    }

    pub fn sign(&self, key: &SigningKey) -> Result<String, ManifestError> {
        let bytes = self.canonical_bytes()?;
        let sig = key.sign(&bytes);
        Ok(hex::encode(sig.to_bytes()))
    }

    pub fn verify(
        &self,
        signature_hex: &str,
        public_key: &VerifyingKey,
    ) -> Result<(), ManifestError> {
        let bytes = self.canonical_bytes()?;
        let sig_bytes = hex::decode(signature_hex).map_err(|_| ManifestError::InvalidSignature)?;
        let sig_arr: [u8; 64] = sig_bytes
            .try_into()
            .map_err(|_| ManifestError::InvalidSignature)?;
        let sig = Signature::from_bytes(&sig_arr);
        public_key
            .verify(&bytes, &sig)
            .map_err(|_| ManifestError::BadSignature)
    }
}

pub fn signing_key_from_seed(seed: &[u8; 32]) -> SigningKey {
    SigningKey::from_bytes(seed)
}

pub fn signing_key_from_hex(seed_hex: &str) -> Result<SigningKey, ManifestError> {
    let raw = hex::decode(seed_hex.trim()).map_err(|_| ManifestError::InvalidKey)?;
    let arr: [u8; 32] = raw.try_into().map_err(|_| ManifestError::InvalidKey)?;
    Ok(SigningKey::from_bytes(&arr))
}

pub fn public_key_hex(key: &SigningKey) -> String {
    hex::encode(key.verifying_key().to_bytes())
}

pub fn verifying_key_from_hex(pk_hex: &str) -> Result<VerifyingKey, ManifestError> {
    let raw = hex::decode(pk_hex.trim()).map_err(|_| ManifestError::InvalidKey)?;
    let arr: [u8; 32] = raw.try_into().map_err(|_| ManifestError::InvalidKey)?;
    VerifyingKey::from_bytes(&arr).map_err(|_| ManifestError::InvalidKey)
}

/// Information parsed from an ESP-IDF application image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EspImageInfo {
    pub chip_id: u16,
    pub chip_model: &'static str,
    pub app_version: String,
    pub project_name: String,
    pub segment_count: u8,
}

fn chip_model(chip_id: u16) -> Option<&'static str> {
    Some(match chip_id {
        0 => "esp32",
        2 => "esp32-s2",
        5 => "esp32-c3",
        9 => "esp32-s3",
        12 => "esp32-c2",
        13 => "esp32-c6",
        16 => "esp32-h2",
        18 => "esp32-p4",
        _ => return None,
    })
}

/// Hardware model → expected chip id. Only models we can validate are accepted.
pub fn chip_id_for_model(model: &str) -> Option<u16> {
    Some(match model.to_ascii_lowercase().as_str() {
        "esp32" | "esp32-eth01" => 0,
        "esp32-s2" => 2,
        "esp32-c3" => 5,
        "esp32-s3" => 9,
        "esp32-c2" => 12,
        "esp32-c6" => 13,
        "esp32-h2" => 16,
        "esp32-p4" => 18,
        _ => return None,
    })
}

fn c_string(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).trim().to_string()
}

/// Validate the parts of an ESP-IDF app image that matter before signing:
/// image magic, chip id, embedded app descriptor version/project. This does
/// not replace `esptool image_info`; it is the backend gate before release.
pub fn validate_esp_image(bytes: &[u8], hardware_model: &str) -> Result<EspImageInfo, String> {
    if bytes.len() < 32 + 256 {
        return Err("file is too small to be an ESP32 application image".into());
    }
    if bytes[0] != ESP_IMAGE_MAGIC {
        return Err(format!(
            "bad ESP image magic 0x{:02X} (expected 0xE9)",
            bytes[0]
        ));
    }
    let segment_count = bytes[1];
    if segment_count == 0 || segment_count > 16 {
        return Err(format!(
            "implausible ESP image segment count {segment_count}"
        ));
    }
    let chip_id = u16::from_le_bytes([bytes[12], bytes[13]]);
    let Some(model) = chip_model(chip_id) else {
        return Err(format!("unsupported ESP chip id {chip_id}"));
    };
    let Some(expected_chip) = chip_id_for_model(hardware_model) else {
        return Err(format!("unknown hardware model '{hardware_model}'"));
    };
    if chip_id != expected_chip {
        return Err(format!(
            "image is for {model} (chip id {chip_id}) but selected hardware is {hardware_model} (chip id {expected_chip})"
        ));
    }

    // Image header (24 bytes) + first segment header (8 bytes) = 32.
    // The first segment of an ESP-IDF app carries esp_app_desc_t.
    let desc_magic = u32::from_le_bytes([bytes[32], bytes[33], bytes[34], bytes[35]]);
    if desc_magic != ESP_APP_DESC_MAGIC {
        return Err(format!(
            "missing ESP app descriptor magic (found 0x{desc_magic:08X}); only ESP-IDF app images are accepted"
        ));
    }
    let app_version = c_string(&bytes[48..80]);
    let project_name = c_string(&bytes[80..112]);
    if app_version.is_empty() {
        return Err("embedded app version is empty".into());
    }
    if project_name.is_empty() {
        return Err("embedded project name is empty".into());
    }

    Ok(EspImageInfo {
        chip_id,
        chip_model: model,
        app_version,
        project_name,
        segment_count,
    })
}

/// Build a minimal byte buffer that passes `validate_esp_image`. Used by tests
/// and by the local test stack to create mock OTA artifacts.
pub fn mock_esp_image(
    chip_id: u16,
    app_version: &str,
    project_name: &str,
    filler: usize,
) -> Vec<u8> {
    let mut b = vec![0u8; 32 + 256 + filler];
    b[0] = ESP_IMAGE_MAGIC;
    b[1] = 1;
    b[12..14].copy_from_slice(&chip_id.to_le_bytes());
    b[32..36].copy_from_slice(&ESP_APP_DESC_MAGIC.to_le_bytes());
    let put = |dst: &mut [u8], s: &str| {
        let src = s.as_bytes();
        let n = src.len().min(dst.len().saturating_sub(1));
        dst[..n].copy_from_slice(&src[..n]);
    };
    put(&mut b[48..80], app_version);
    put(&mut b[80..112], project_name);
    b
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OtaState {
    Queued,
    Offered,
    Downloading,
    Transferring,
    Verifying,
    Rebooting,
    Trial,
    Healthy,
    RollingBack,
    RolledBack,
    Failed,
    Canceled,
    Expired,
}

impl OtaState {
    pub fn as_str(self) -> &'static str {
        match self {
            OtaState::Queued => "queued",
            OtaState::Offered => "offered",
            OtaState::Downloading => "downloading",
            OtaState::Transferring => "transferring",
            OtaState::Verifying => "verifying",
            OtaState::Rebooting => "rebooting",
            OtaState::Trial => "trial",
            OtaState::Healthy => "healthy",
            OtaState::RollingBack => "rolling_back",
            OtaState::RolledBack => "rolled_back",
            OtaState::Failed => "failed",
            OtaState::Canceled => "canceled",
            OtaState::Expired => "expired",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "queued" => OtaState::Queued,
            "offered" => OtaState::Offered,
            "downloading" => OtaState::Downloading,
            "transferring" => OtaState::Transferring,
            "verifying" => OtaState::Verifying,
            "rebooting" => OtaState::Rebooting,
            "trial" => OtaState::Trial,
            "healthy" => OtaState::Healthy,
            "rolling_back" => OtaState::RollingBack,
            "rolled_back" => OtaState::RolledBack,
            "failed" => OtaState::Failed,
            "canceled" => OtaState::Canceled,
            "expired" => OtaState::Expired,
            _ => return None,
        })
    }

    pub fn label(self) -> &'static str {
        match self {
            OtaState::Queued => "Menunggu",
            OtaState::Offered => "Ditawarkan",
            OtaState::Downloading => "Mengunduh",
            OtaState::Transferring => "Transfer",
            OtaState::Verifying => "Verifikasi",
            OtaState::Rebooting => "Reboot",
            OtaState::Trial => "Trial Boot",
            OtaState::Healthy => "Berhasil",
            OtaState::RollingBack => "Rollback",
            OtaState::RolledBack => "Dikembalikan",
            OtaState::Failed => "Gagal",
            OtaState::Canceled => "Dibatalkan",
            OtaState::Expired => "Kedaluwarsa",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            OtaState::Healthy
                | OtaState::RolledBack
                | OtaState::Failed
                | OtaState::Canceled
                | OtaState::Expired
        )
    }

    pub fn is_success(self) -> bool {
        self == OtaState::Healthy
    }

    pub fn badge_class(self) -> &'static str {
        match self {
            OtaState::Healthy => "ok",
            OtaState::Failed | OtaState::RolledBack => "danger",
            OtaState::Canceled | OtaState::Expired => "muted",
            OtaState::RollingBack => "warn",
            _ => "info",
        }
    }
}

/// Allowed state transitions enforced by the backend and simulator.
pub fn can_transition(from: OtaState, to: OtaState) -> bool {
    use OtaState::*;
    if from == to {
        return true;
    }
    // Rollback can begin from any pre-trial or trial state if firmware reports it.
    if to == RollingBack {
        return matches!(from, Verifying | Rebooting | Trial | Healthy);
    }
    match from {
        Queued => matches!(to, Offered | Canceled | Expired | Failed),
        Offered => matches!(to, Downloading | Queued | Failed | Canceled | Expired),
        Downloading => matches!(to, Transferring | Queued | Failed | Canceled),
        Transferring => matches!(to, Verifying | Queued | Failed | Canceled),
        Verifying => matches!(to, Rebooting | RolledBack | Failed),
        Rebooting => matches!(to, Trial | RolledBack | Failed),
        Trial => matches!(to, Healthy | RolledBack | Failed),
        RollingBack => matches!(to, RolledBack | Failed),
        Healthy | RolledBack | Failed | Canceled | Expired => false,
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
#[error("invalid OTA transition from {from:?} to {to:?}")]
pub struct TransitionError {
    pub from: OtaState,
    pub to: OtaState,
}

pub fn transition(from: OtaState, to: OtaState) -> Result<OtaState, TransitionError> {
    if can_transition(from, to) {
        Ok(to)
    } else {
        Err(TransitionError { from, to })
    }
}

/// Why a queued job may be deferred without failing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeferralReason {
    DeviceAsleep,
    BatteryLow,
    OutsideWindow,
    PreemptedByAlert,
    Busy,
    Offline,
}

impl DeferralReason {
    pub fn as_str(self) -> &'static str {
        match self {
            DeferralReason::DeviceAsleep => "device_asleep",
            DeferralReason::BatteryLow => "battery_low",
            DeferralReason::OutsideWindow => "outside_window",
            DeferralReason::PreemptedByAlert => "preempted_by_alert",
            DeferralReason::Busy => "gateway_busy",
            DeferralReason::Offline => "gateway_offline",
        }
    }
}

/// Whether an alert node should accept an OTA offer. Pure policy mirrored in firmware.
pub fn alert_node_accepts_ota(
    battery_percent: f64,
    battery_min_percent: f64,
    ota_enabled: bool,
    within_window: bool,
    power_event_pending: bool,
) -> bool {
    ota_enabled && within_window && !power_event_pending && battery_percent >= battery_min_percent
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest() -> OtaManifest {
        OtaManifest {
            manifest_version: MANIFEST_VERSION,
            artifact_id: "a1".into(),
            kind: DeviceKind::NodePanel,
            version: "2.1.0".into(),
            version_code: 20100,
            hardware_model: "esp32".into(),
            hardware_revision: None,
            anti_rollback: 20100,
            size: 1024,
            sha256: "ab".repeat(32),
            key_id: "dev-1".into(),
        }
    }

    #[test]
    fn manifest_sign_verify_roundtrip_and_tamper_rejection() {
        let key = signing_key_from_seed(&[7u8; 32]);
        let m = manifest();
        let sig = m.sign(&key).unwrap();
        m.verify(&sig, &key.verifying_key()).unwrap();

        let mut tampered = m.clone();
        tampered.version_code += 1;
        assert_eq!(
            tampered.verify(&sig, &key.verifying_key()),
            Err(ManifestError::BadSignature)
        );

        let other = signing_key_from_seed(&[8u8; 32]);
        assert_eq!(
            m.verify(&sig, &other.verifying_key()),
            Err(ManifestError::BadSignature)
        );
        assert_eq!(
            m.verify("zz", &key.verifying_key()),
            Err(ManifestError::InvalidSignature)
        );
    }

    #[test]
    fn canonical_bytes_are_deterministic_and_field_ordered() {
        let bytes = manifest().canonical_bytes().unwrap();
        let text = String::from_utf8(bytes).unwrap();
        assert!(text
            .starts_with("{\"manifest_version\":1,\"artifact_id\":\"a1\",\"kind\":\"node-panel\""));
        assert_eq!(
            text,
            String::from_utf8(manifest().canonical_bytes().unwrap()).unwrap()
        );
    }

    #[test]
    fn valid_and_invalid_esp_images() {
        let img = mock_esp_image(0, "2.1.0", "panel-node", 512);
        let info = validate_esp_image(&img, "esp32").unwrap();
        assert_eq!(info.chip_model, "esp32");
        assert_eq!(info.app_version, "2.1.0");
        assert_eq!(info.project_name, "panel-node");
        assert!(validate_esp_image(&img, "esp32-s3")
            .unwrap_err()
            .contains("esp32-s3"));

        let mut bad_magic = img.clone();
        bad_magic[0] = 0;
        assert!(validate_esp_image(&bad_magic, "esp32")
            .unwrap_err()
            .contains("magic"));

        let mut bad_desc = img.clone();
        bad_desc[32] = 0;
        assert!(validate_esp_image(&bad_desc, "esp32")
            .unwrap_err()
            .contains("descriptor"));

        assert!(validate_esp_image(&img[..100], "esp32").is_err());
    }

    #[test]
    fn ota_state_machine_accepts_happy_path_and_rejects_shortcuts() {
        use OtaState::*;
        let path = [
            Queued,
            Offered,
            Downloading,
            Transferring,
            Verifying,
            Rebooting,
            Trial,
            Healthy,
        ];
        for pair in path.windows(2) {
            assert!(
                can_transition(pair[0], pair[1]),
                "{:?}->{:?}",
                pair[0],
                pair[1]
            );
        }
        assert!(can_transition(Transferring, Queued)); // preempted by alert
        assert!(can_transition(Trial, RollingBack));
        assert!(can_transition(RollingBack, RolledBack));
        assert!(!can_transition(Queued, Rebooting));
        assert!(!can_transition(Healthy, Failed));
        assert!(transition(Queued, Offered).is_ok());
        assert!(transition(Healthy, Offered).is_err());
    }

    #[test]
    fn alert_policy_protects_outage_reporting_and_battery() {
        assert!(alert_node_accepts_ota(80.0, 35.0, true, true, false));
        assert!(!alert_node_accepts_ota(20.0, 35.0, true, true, false));
        assert!(!alert_node_accepts_ota(80.0, 35.0, false, true, false));
        assert!(!alert_node_accepts_ota(80.0, 35.0, true, false, false));
        assert!(!alert_node_accepts_ota(80.0, 35.0, true, true, true));
    }
}

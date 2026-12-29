use power_core::config::DeviceKind;
use power_core::ota::{signing_key_from_seed, OtaManifest, MANIFEST_VERSION};
fn main() {
    let key = signing_key_from_seed(&[7u8; 32]);
    let m = OtaManifest {
        manifest_version: MANIFEST_VERSION,
        artifact_id: "11111111-2222-3333-4444-555555555555".into(),
        kind: DeviceKind::NodePanel,
        version: "2.0.0".into(),
        version_code: 20000,
        hardware_model: "esp32".into(),
        hardware_revision: None,
        anti_rollback: 20000,
        size: 829072,
        sha256: "ab".repeat(32),
        key_id: "dev-1".into(),
    };
    println!(
        "{}",
        String::from_utf8(m.canonical_bytes().unwrap()).unwrap()
    );
    println!("{}", m.sign(&key).unwrap());
    println!("{}", power_core::ota::public_key_hex(&key));
}

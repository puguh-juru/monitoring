use power_core::config::{schema, DeviceKind, FieldRule};
use serde_json::{json, Map, Value};
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub struct FieldOption {
    pub value: String,
    pub label: String,
    pub selected: bool,
}

#[derive(Debug, Clone)]
pub struct ConfigFieldView {
    pub key: String,
    pub label: String,
    pub input_type: &'static str,
    pub value: String,
    pub checked: bool,
    pub options: Vec<FieldOption>,
    pub help: &'static str,
    pub placeholder: &'static str,
    pub full: bool,
    pub step: &'static str,
}

#[derive(Debug, Clone, Copy)]
pub struct FieldMeta {
    pub key: &'static str,
    pub label: &'static str,
    pub input_type: &'static str,
    pub help: &'static str,
    pub placeholder: &'static str,
    pub full: bool,
    pub options: &'static [(&'static str, &'static str)],
}

const LOG_LEVEL_OPTIONS: &[(&str, &str)] = &[
    ("info", "Info"),
    ("warn", "Warn"),
    ("error", "Error"),
    ("debug", "Debug"),
];

pub fn field_meta(kind: DeviceKind) -> &'static [FieldMeta] {
    match kind {
        DeviceKind::GatewayUplink => &[
            FieldMeta { key: "mqtt_host", label: "Host broker MQTT", input_type: "text", help: "Hostname atau IP broker yang dituju Gateway 2.", placeholder: "broker.example.id", full: false, options: &[] },
            FieldMeta { key: "mqtt_port", label: "Port MQTT", input_type: "number", help: "1883 untuk MQTT, 8883 untuk MQTT/TLS.", placeholder: "8883", full: false, options: &[] },
            FieldMeta { key: "mqtt_tls", label: "Gunakan MQTT/TLS", input_type: "checkbox", help: "Aktifkan bila broker mendukung TLS dan sertifikat tepercaya.", placeholder: "", full: false, options: &[] },
            FieldMeta { key: "mqtt_client_id", label: "Client ID gateway", input_type: "text", help: "Harus unik di broker. Kosongkan untuk memakai ID bawaan perangkat.", placeholder: "gw-site-01", full: false, options: &[] },
            FieldMeta { key: "mqtt_username", label: "Username MQTT", input_type: "text", help: "Sesuaikan dengan ACL broker untuk topik gateway ini.", placeholder: "gateway-01", full: false, options: &[] },
            FieldMeta { key: "mqtt_password", label: "Password MQTT", input_type: "password", help: "Tersimpan terenkripsi. Kosongkan saat mengedit untuk mempertahankan nilai lama.", placeholder: "••••••••", full: false, options: &[] },
            FieldMeta { key: "telemetry_topic", label: "Topik telemetri", input_type: "text", help: "Topik publikasi telemetri panel (default v1: power meter/data).", placeholder: "power meter/data", full: false, options: &[] },
            FieldMeta { key: "alert_topic", label: "Topik alert", input_type: "text", help: "Topik publikasi alert pemadaman (default v1: alert pemadaman/gedung).", placeholder: "alert pemadaman/gedung", full: false, options: &[] },
            FieldMeta { key: "ntp_servers", label: "Server NTP", input_type: "list", help: "Pisahkan dengan koma, maksimal 4 server. Contoh: id.pool.ntp.org, time.google.com.", placeholder: "id.pool.ntp.org", full: true, options: &[] },
            FieldMeta { key: "status_interval_secs", label: "Interval status (detik)", input_type: "number", help: "10–300 detik. Heartbeat dan status gateway ke backend.", placeholder: "30", full: false, options: &[] },
            FieldMeta { key: "buffer_max_messages", label: "Batas buffer pesan", input_type: "number", help: "1–2000 pesan saat MQTT terputus.", placeholder: "200", full: false, options: &[] },
            FieldMeta { key: "reboot_interval_hours", label: "Reboot pemeliharaan (jam)", input_type: "number", help: "0 = nonaktif. Reboot otomatis ditunda saat OTA/konfigurasi berjalan.", placeholder: "168", full: false, options: &[] },
            FieldMeta { key: "log_level", label: "Level log", input_type: "select", help: "Tingkat detail log serial perangkat.", placeholder: "", full: false, options: LOG_LEVEL_OPTIONS },
        ],
        DeviceKind::GatewayRadio => &[
            FieldMeta { key: "peer_allowlist", label: "Daftar MAC peer diizinkan", input_type: "maclist", help: "Pisahkan dengan koma, format AA:BB:CC:DD:EE:FF. Kosongkan berarti belum ada peer.", placeholder: "AA:BB:CC:DD:EE:FF, 11:22:33:44:55:66", full: true, options: &[] },
            FieldMeta { key: "forward_telemetry", label: "Teruskan telemetri panel", input_type: "checkbox", help: "Nonaktifkan hanya untuk pemeliharaan.", placeholder: "", full: false, options: &[] },
            FieldMeta { key: "forward_alerts", label: "Teruskan alert pemadaman", input_type: "checkbox", help: "Alert selalu diprioritaskan di atas transfer OTA.", placeholder: "", full: false, options: &[] },
            FieldMeta { key: "max_node_queue", label: "Batas antrean node", input_type: "number", help: "4–256 frame per node.", placeholder: "64", full: false, options: &[] },
            FieldMeta { key: "reboot_interval_hours", label: "Reboot pemeliharaan (jam)", input_type: "number", help: "0 = nonaktif.", placeholder: "168", full: false, options: &[] },
            FieldMeta { key: "log_level", label: "Level log", input_type: "select", help: "Tingkat detail log serial perangkat.", placeholder: "", full: false, options: LOG_LEVEL_OPTIONS },
        ],
        DeviceKind::NodePanel => &[
            FieldMeta { key: "cadence_secs", label: "Interval pembacaan Modbus (detik)", input_type: "number", help: "1–300 detik. Nilai lebih kecil menambah volume data.", placeholder: "5", full: false, options: &[] },
            FieldMeta { key: "modbus_slave_id", label: "Slave ID Modbus DIRIS", input_type: "number", help: "1–247, default DIRIS A-20 adalah 5.", placeholder: "5", full: false, options: &[] },
            FieldMeta { key: "ota_enabled", label: "Izinkan OTA untuk node ini", input_type: "checkbox", help: "Bila nonaktif, job OTA akan menunggu.", placeholder: "", full: false, options: &[] },
            FieldMeta { key: "log_level", label: "Level log", input_type: "select", help: "Tingkat detail log serial perangkat.", placeholder: "", full: false, options: LOG_LEVEL_OPTIONS },
        ],
        DeviceKind::NodeAlert => &[
            FieldMeta { key: "debounce_ms", label: "Debounce status PLN (ms)", input_type: "number", help: "100–10000 ms. Status harus stabil sebelum dikirim.", placeholder: "1000", full: false, options: &[] },
            FieldMeta { key: "backup_wake_secs", label: "Interval bangun cadangan (detik)", input_type: "number", help: "60–3600 detik.", placeholder: "300", full: false, options: &[] },
            FieldMeta { key: "retry_wake_secs", label: "Interval coba ulang (detik)", input_type: "number", help: "10–600 detik setelah gagal kirim.", placeholder: "30", full: false, options: &[] },
            FieldMeta { key: "battery_min_percent", label: "Ambang minimum baterai OTA (%)", input_type: "number", help: "OTA tidak dimulai bila baterai di bawah ambang ini.", placeholder: "35", full: false, options: &[] },
            FieldMeta { key: "ota_window_secs", label: "Jendela OTA maksimum (detik)", input_type: "number", help: "60–1800 detik. Update dihentikan bila jendela habis atau ada perubahan status PLN.", placeholder: "600", full: false, options: &[] },
            FieldMeta { key: "ota_enabled", label: "Izinkan OTA untuk node ini", input_type: "checkbox", help: "Alert pemadaman selalu diprioritaskan di atas OTA.", placeholder: "", full: false, options: &[] },
            FieldMeta { key: "log_level", label: "Level log", input_type: "select", help: "Tingkat detail log serial perangkat.", placeholder: "", full: false, options: LOG_LEVEL_OPTIONS },
        ],
    }
}

pub fn config_defaults(kind: DeviceKind) -> Value {
    match kind {
        DeviceKind::GatewayUplink => json!({
            // Connectivity settings (broker credentials, WiFi password) are
            // intentionally blank by default so an operator must enter them
            // explicitly; blank fields are preserved as "unchanged".
            "telemetry_topic": "power meter/data", "alert_topic": "alert pemadaman/gedung",
            "ntp_servers": ["id.pool.ntp.org"], "status_interval_secs": 30,
            "buffer_max_messages": 200, "reboot_interval_hours": 168, "log_level": "info"
        }),
        DeviceKind::GatewayRadio => json!({
            "peer_allowlist": [], "forward_telemetry": true, "forward_alerts": true,
            "max_node_queue": 64, "reboot_interval_hours": 168, "log_level": "info"
        }),
        DeviceKind::NodePanel => json!({
            "cadence_secs": 5, "modbus_slave_id": 5, "ota_enabled": true, "log_level": "info"
        }),
        DeviceKind::NodeAlert => json!({
            "debounce_ms": 1000, "backup_wake_secs": 300, "retry_wake_secs": 30,
            "battery_min_percent": 35, "ota_window_secs": 600, "ota_enabled": true, "log_level": "info"
        }),
    }
}

fn value_to_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Array(items) => items
            .iter()
            .filter_map(|x| x.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

pub fn config_fields(kind: DeviceKind, current: &Value) -> Vec<ConfigFieldView> {
    field_meta(kind)
        .iter()
        .map(|m| {
            let raw = current.get(m.key);
            let checked = raw.and_then(Value::as_bool).unwrap_or(false);
            let value = if m.input_type == "password" {
                String::new()
            } else {
                raw.map(value_to_string).unwrap_or_default()
            };
            let options = m
                .options
                .iter()
                .map(|(v, l)| FieldOption {
                    value: (*v).to_string(),
                    label: (*l).to_string(),
                    selected: value == *v,
                })
                .collect();
            ConfigFieldView {
                key: m.key.to_string(),
                label: m.label.to_string(),
                input_type: m.input_type,
                value,
                checked,
                options,
                help: m.help,
                placeholder: m.placeholder,
                full: m.full,
                step: if matches!(
                    schema(kind)
                        .iter()
                        .find(|(k, _)| *k == m.key)
                        .map(|(_, r)| r),
                    Some(FieldRule::Float { .. })
                ) {
                    "0.1"
                } else {
                    "1"
                },
            }
        })
        .collect()
}

/// Build a config patch from `f_<key>` form fields. Secret fields left blank
/// are omitted so the existing encrypted value is preserved by the merge.
pub fn parse_config_form(
    kind: DeviceKind,
    form: &HashMap<String, String>,
) -> Result<Value, String> {
    let mut out = Map::new();
    for m in field_meta(kind) {
        let field_name = format!("f_{}", m.key);
        match m.input_type {
            "checkbox" => {
                let checked = matches!(
                    form.get(&field_name).map(String::as_str),
                    Some("on" | "true" | "1")
                );
                out.insert(m.key.to_string(), Value::Bool(checked));
            }
            "password" => {
                if let Some(v) = form.get(&field_name) {
                    if !v.is_empty() {
                        out.insert(m.key.to_string(), Value::String(v.clone()));
                    }
                }
            }
            "number" => {
                let raw = form.get(&field_name).map(|s| s.trim()).unwrap_or("");
                if raw.is_empty() {
                    continue;
                }
                let rule = schema(kind)
                    .iter()
                    .find(|(k, _)| *k == m.key)
                    .map(|(_, r)| *r);
                match rule {
                    Some(FieldRule::Float { .. }) => {
                        let v: f64 = raw
                            .parse()
                            .map_err(|_| format!("{} harus berupa angka", m.label))?;
                        out.insert(m.key.to_string(), json!(v));
                    }
                    _ => {
                        let v: i64 = raw
                            .parse()
                            .map_err(|_| format!("{} harus berupa bilangan bulat", m.label))?;
                        out.insert(m.key.to_string(), json!(v));
                    }
                }
            }
            "list" | "maclist" => {
                let raw = form.get(&field_name).map(String::as_str).unwrap_or("");
                let items: Vec<Value> = raw
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| {
                        Value::String(if m.input_type == "maclist" {
                            s.to_uppercase()
                        } else {
                            s.to_string()
                        })
                    })
                    .collect();
                out.insert(m.key.to_string(), Value::Array(items));
            }
            "select" => {
                let v = form.get(&field_name).cloned().unwrap_or_default();
                out.insert(m.key.to_string(), Value::String(v));
            }
            _ => {
                // Blank text fields mean "leave unchanged" and are omitted so
                // merging never wipes an existing broker/WiFi setting by accident.
                let v = form.get(&field_name).cloned().unwrap_or_default();
                if !v.trim().is_empty() {
                    out.insert(m.key.to_string(), Value::String(v));
                }
            }
        }
    }
    Ok(Value::Object(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use power_core::config::validate_device_config;

    #[test]
    fn defaults_are_valid_for_every_kind() {
        for kind in DeviceKind::ALL {
            let v = config_defaults(kind);
            validate_device_config(kind, &v).unwrap_or_else(|e| panic!("{kind}: {e:?}"));
        }
    }

    #[test]
    fn form_parse_roundtrip_preserves_blank_password_and_lists() {
        let mut form = HashMap::new();
        form.insert("f_mqtt_host".into(), "broker.local".into());
        form.insert("f_mqtt_port".into(), "1883".into());
        form.insert("f_mqtt_tls".into(), "on".into());
        form.insert("f_ntp_servers".into(), "a.ntp,b.ntp".into());
        form.insert("f_mqtt_password".into(), "".into());
        form.insert("f_log_level".into(), "info".into());
        let patch = parse_config_form(DeviceKind::GatewayUplink, &form).unwrap();
        assert_eq!(patch["mqtt_host"], "broker.local");
        assert_eq!(patch["mqtt_port"], 1883);
        assert_eq!(patch["mqtt_tls"], true);
        assert_eq!(patch["ntp_servers"], json!(["a.ntp", "b.ntp"]));
        assert!(patch.get("mqtt_password").is_none());

        let mut form = HashMap::new();
        form.insert("f_battery_min_percent".into(), "42.5".into());
        form.insert("f_ota_enabled".into(), "on".into());
        let patch = parse_config_form(DeviceKind::NodeAlert, &form).unwrap();
        assert_eq!(patch["battery_min_percent"], 42.5);
        assert_eq!(patch["ota_enabled"], true);
        // Empty numeric inputs are skipped so the merge keeps the previous value.
        assert!(patch.get("ota_window_secs").is_none());
        assert!(patch.get("backup_wake_secs").is_none());
    }
}

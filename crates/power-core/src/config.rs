//! Device configuration schema and validation.
//!
//! Safe, remotely-applicable settings are listed here. Settings that can orphan
//! a device or its radio peers (ESP-NOW channel, UART baud, node identity/MAC)
//! are deliberately rejected for remote configuration.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DeviceKind {
    #[serde(rename = "gateway-uplink")]
    GatewayUplink,
    #[serde(rename = "gateway-radio")]
    GatewayRadio,
    #[serde(rename = "node-panel")]
    NodePanel,
    #[serde(rename = "node-alert")]
    NodeAlert,
}

impl DeviceKind {
    pub const ALL: [DeviceKind; 4] = [
        DeviceKind::GatewayUplink,
        DeviceKind::GatewayRadio,
        DeviceKind::NodePanel,
        DeviceKind::NodeAlert,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            DeviceKind::GatewayUplink => "gateway-uplink",
            DeviceKind::GatewayRadio => "gateway-radio",
            DeviceKind::NodePanel => "node-panel",
            DeviceKind::NodeAlert => "node-alert",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == s)
    }

    pub fn label(self) -> &'static str {
        match self {
            DeviceKind::GatewayUplink => "Gateway 2 · Uplink",
            DeviceKind::GatewayRadio => "Gateway 1 · Radio",
            DeviceKind::NodePanel => "Node Panel 3 Fasa",
            DeviceKind::NodeAlert => "Node Alert Gedung",
        }
    }

    pub fn is_gateway(self) -> bool {
        matches!(self, DeviceKind::GatewayUplink | DeviceKind::GatewayRadio)
    }
}

impl fmt::Display for DeviceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Field specification for a config key.
#[derive(Debug, Clone, Copy)]
pub enum FieldRule {
    Str { max: usize },
    Bool,
    Int { min: i64, max: i64 },
    Float { min: f64, max: f64 },
    MacList,
    StrList { max_items: usize, max_len: usize },
}

pub fn schema(kind: DeviceKind) -> &'static [(&'static str, FieldRule)] {
    use FieldRule::*;
    match kind {
        DeviceKind::GatewayUplink => &[
            ("mqtt_host", Str { max: 255 }),
            ("mqtt_port", Int { min: 1, max: 65535 }),
            ("mqtt_tls", Bool),
            ("mqtt_username", Str { max: 128 }),
            ("mqtt_password", Str { max: 256 }),
            ("mqtt_client_id", Str { max: 128 }),
            ("telemetry_topic", Str { max: 200 }),
            ("alert_topic", Str { max: 200 }),
            (
                "ntp_servers",
                StrList {
                    max_items: 4,
                    max_len: 128,
                },
            ),
            ("status_interval_secs", Int { min: 10, max: 300 }),
            ("buffer_max_messages", Int { min: 1, max: 2000 }),
            ("log_level", Str { max: 8 }),
            ("reboot_interval_hours", Int { min: 0, max: 720 }),
        ],
        DeviceKind::GatewayRadio => &[
            ("peer_allowlist", MacList),
            ("forward_telemetry", Bool),
            ("forward_alerts", Bool),
            ("log_level", Str { max: 8 }),
            ("reboot_interval_hours", Int { min: 0, max: 720 }),
            ("max_node_queue", Int { min: 4, max: 256 }),
        ],
        DeviceKind::NodePanel => &[
            ("cadence_secs", Int { min: 1, max: 300 }),
            ("modbus_slave_id", Int { min: 1, max: 247 }),
            ("log_level", Str { max: 8 }),
            ("ota_enabled", Bool),
        ],
        DeviceKind::NodeAlert => &[
            (
                "debounce_ms",
                Int {
                    min: 100,
                    max: 10000,
                },
            ),
            ("backup_wake_secs", Int { min: 60, max: 3600 }),
            ("retry_wake_secs", Int { min: 10, max: 600 }),
            (
                "battery_min_percent",
                Float {
                    min: 10.0,
                    max: 100.0,
                },
            ),
            ("ota_enabled", Bool),
            ("ota_window_secs", Int { min: 60, max: 1800 }),
            ("log_level", Str { max: 8 }),
        ],
    }
}

/// Fields that are intentionally local-only, with the reason shown in errors.
pub fn local_only_reason(key: &str) -> Option<&'static str> {
    match key {
        "espnow_channel" | "wifi_channel" => {
            Some("ESP-NOW channel is local-provisioning-only; changing it remotely would orphan nodes")
        }
        "uart_baud" | "uart_baudrate" => {
            Some("UART baud is local-provisioning-only; changing it remotely can break the G1-G2 link")
        }
        "node_id" | "mac" | "node_mac" | "gateway_mac" => {
            Some("Device identity/MAC is immutable after enrollment; replace and re-enroll instead")
        }
        "bootloader_ota" | "partition_table" => Some("Bootloader/partition updates are USB-only in v1"),
        "ethernet_mode" | "static_ip" | "static_netmask" | "static_gateway" | "static_dns" | "wifi_ssid" | "wifi_password" => {
            Some("Network interface and WiFi credentials are local-provisioning-only in v2.0; changing them remotely can lock out the gateway")
        }
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ConfigIssue {
    pub field: String,
    pub message: String,
}

impl fmt::Display for ConfigIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.field, self.message)
    }
}

fn issue(field: &str, message: impl Into<String>) -> ConfigIssue {
    ConfigIssue {
        field: field.to_string(),
        message: message.into(),
    }
}

fn valid_mac(s: &str) -> bool {
    let parts: Vec<&str> = s.split(':').collect();
    parts.len() == 6
        && parts
            .iter()
            .all(|p| p.len() == 2 && p.chars().all(|c| c.is_ascii_hexdigit()))
}

fn valid_host(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 255
        && !s
            .chars()
            .any(|c| c.is_whitespace() || c == '/' || c == '\\')
}

/// Validate a full desired-state configuration object for a device kind.
pub fn validate_device_config(kind: DeviceKind, value: &Value) -> Result<(), Vec<ConfigIssue>> {
    let Some(obj) = value.as_object() else {
        return Err(vec![issue("config", "must be a JSON object")]);
    };
    let mut issues = Vec::new();
    if obj.is_empty() {
        issues.push(issue("config", "must contain at least one setting"));
    }
    let rules = schema(kind);

    for (key, val) in obj {
        if let Some(reason) = local_only_reason(key) {
            issues.push(issue(key, reason));
            continue;
        }
        let Some((_, rule)) = rules.iter().find(|(k, _)| *k == key) else {
            issues.push(issue(key, format!("unknown setting for {}", kind.as_str())));
            continue;
        };
        match rule {
            FieldRule::Str { max } => match val {
                Value::String(s) if s.len() <= *max => {}
                Value::String(_) => {
                    issues.push(issue(key, format!("must be at most {max} characters")))
                }
                _ => issues.push(issue(key, "must be a string")),
            },
            FieldRule::Bool => {
                if !val.is_boolean() {
                    issues.push(issue(key, "must be true or false"));
                }
            }
            FieldRule::Int { min, max } => {
                let n = val.as_i64();
                if !matches!(n, Some(v) if v >= *min && v <= *max) {
                    issues.push(issue(
                        key,
                        format!("must be an integer between {min} and {max}"),
                    ));
                }
            }
            FieldRule::Float { min, max } => {
                let n = val.as_f64();
                if !matches!(n, Some(v) if v.is_finite() && v >= *min && v <= *max) {
                    issues.push(issue(
                        key,
                        format!("must be a number between {min} and {max}"),
                    ));
                }
            }
            FieldRule::MacList => match val {
                Value::Array(items) if items.len() <= 64 => {
                    for item in items {
                        match item.as_str() {
                            Some(m) if valid_mac(m) => {}
                            _ => issues.push(issue(
                                key,
                                "each item must be a MAC address like AA:BB:CC:DD:EE:FF",
                            )),
                        }
                    }
                }
                _ => issues.push(issue(key, "must be an array of at most 64 MAC addresses")),
            },
            FieldRule::StrList { max_items, max_len } => match val {
                Value::Array(items) if items.len() <= *max_items => {
                    for item in items {
                        if !matches!(item.as_str(), Some(s) if !s.is_empty() && s.len() <= *max_len)
                        {
                            issues.push(issue(key, format!("each item must be a non-empty string up to {max_len} characters")));
                        }
                    }
                }
                _ => issues.push(issue(
                    key,
                    format!("must be an array of at most {max_items} strings"),
                )),
            },
        }

        // Cross-field validation for fields with constrained vocabularies.
        match (key.as_str(), val) {
            ("log_level", Value::String(s))
                if !["error", "warn", "info", "debug"].contains(&s.as_str()) =>
            {
                issues.push(issue(key, "must be error, warn, info or debug"));
            }
            ("mqtt_host", Value::String(s)) if !valid_host(s) => {
                issues.push(issue(key, "must be a hostname or IP without spaces"));
            }
            _ => {}
        }
    }

    // Conditional requirements.
    if kind == DeviceKind::GatewayUplink
        && obj.get("mqtt_tls") == Some(&Value::Bool(true))
        && obj.get("mqtt_host").is_none()
    {
        // TLS is allowed with default trust store; host is required elsewhere.
        issues.push(issue("mqtt_host", "is required when mqtt_tls is set"));
    }

    if issues.is_empty() {
        Ok(())
    } else {
        Err(issues)
    }
}

/// Merge a validated config patch onto an existing full configuration.
/// Used by the UI, which posts only changed settings.
pub fn merge_config(
    kind: DeviceKind,
    existing: &Value,
    patch: &Value,
) -> Result<Value, Vec<ConfigIssue>> {
    let Some(patch_obj) = patch.as_object() else {
        return Err(vec![issue("config", "must be a JSON object")]);
    };
    let mut merged = match existing {
        Value::Object(m) => m.clone(),
        _ => Map::new(),
    };
    for (k, v) in patch_obj {
        if v.is_null() {
            merged.remove(k);
        } else {
            merged.insert(k.clone(), v.clone());
        }
    }
    let value = Value::Object(merged);
    validate_device_config(kind, &value)?;
    Ok(value)
}

/// Convert a `DeviceKind` to the gateway role string used in the DB.
pub fn gateway_role(kind: DeviceKind) -> Option<&'static str> {
    match kind {
        DeviceKind::GatewayUplink => Some("uplink"),
        DeviceKind::GatewayRadio => Some("radio"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn uplink_valid_config_passes() {
        let v = json!({
            "mqtt_host": "broker.local", "mqtt_port": 8883, "mqtt_tls": true,
            "status_interval_secs": 30, "ntp_servers": ["id.pool.ntp.org"],
            "buffer_max_messages": 200, "log_level": "info"
        });
        assert_eq!(
            validate_device_config(DeviceKind::GatewayUplink, &v),
            Ok(())
        );
    }

    #[test]
    fn rejects_local_only_and_unknown_fields() {
        let v = json!({"espnow_channel": 6, "uart_baud": 921600, "node_id": "X", "wat": 1});
        let errs = validate_device_config(DeviceKind::GatewayRadio, &v).unwrap_err();
        for key in ["espnow_channel", "uart_baud", "node_id", "wat"] {
            assert!(
                errs.iter().any(|e| e.field == key),
                "missing error for {key}"
            );
        }
    }

    #[test]
    fn rejects_bad_ranges_and_static_requirements() {
        let errs = validate_device_config(
            DeviceKind::GatewayUplink,
            &json!({"ethernet_mode": "static", "wifi_ssid": "x", "mqtt_port": 0, "log_level": "verbose"}),
        )
        .unwrap_err();
        assert!(errs.iter().any(|e| e.field == "mqtt_port"));
        assert!(errs.iter().any(|e| e.field == "log_level"));
        assert!(errs.iter().any(|e| e.field == "ethernet_mode"));
        assert!(errs.iter().any(|e| e.field == "wifi_ssid"));
    }

    #[test]
    fn alert_schema_checks_battery_and_ota_window() {
        let ok = json!({"debounce_ms": 1000, "backup_wake_secs": 300, "retry_wake_secs": 30,
            "battery_min_percent": 35, "ota_enabled": true, "ota_window_secs": 600});
        assert_eq!(validate_device_config(DeviceKind::NodeAlert, &ok), Ok(()));
        let bad = json!({"battery_min_percent": 5, "ota_window_secs": 10});
        assert_eq!(
            validate_device_config(DeviceKind::NodeAlert, &bad)
                .unwrap_err()
                .len(),
            2
        );
    }

    #[test]
    fn merge_keeps_previous_fields_and_applies_null_removal() {
        let existing = json!({"cadence_secs": 5, "modbus_slave_id": 5});
        let merged = merge_config(
            DeviceKind::NodePanel,
            &existing,
            &json!({"cadence_secs": 10, "modbus_slave_id": null}),
        )
        .unwrap();
        assert_eq!(merged, json!({"cadence_secs": 10}));
    }

    #[test]
    fn mac_allowlist_validates_format() {
        let ok = json!({"peer_allowlist": ["80:f3:da:ac:f3:f0", "AA:BB:CC:DD:EE:FF"]});
        assert_eq!(
            validate_device_config(DeviceKind::GatewayRadio, &ok),
            Ok(())
        );
        let bad = json!({"peer_allowlist": ["not-a-mac"]});
        assert!(validate_device_config(DeviceKind::GatewayRadio, &bad).is_err());
    }
}

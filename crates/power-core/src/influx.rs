//! Legacy-compatible payload mapping to InfluxDB line protocol.
//!
//! The field names below are the compatibility contract with the existing
//! Grafana dashboards. Do not rename fields without a dashboard migration.

use serde_json::Value;
use std::collections::BTreeMap;
use thiserror::Error;

pub const MIN_EPOCH_SECS: i64 = 1_577_836_800; // 2020-01-01T00:00:00Z
pub const FUTURE_GRACE_SECS: i64 = 86_400;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum MappingError {
    #[error("payload must be a JSON object")]
    NotObject,
    #[error("no recognised measurement fields were present")]
    NoFields,
    #[error("field '{0}' must be a finite number")]
    InvalidNumber(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointKind {
    Telemetry,
    Alert,
}

impl PointKind {
    pub fn as_str(self) -> &'static str {
        match self {
            PointKind::Telemetry => "telemetry",
            PointKind::Alert => "alert",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct MappedPoint {
    pub measurement: &'static str,
    pub kind: PointKind,
    /// InfluxDB line protocol with nanosecond timestamp.
    pub line: String,
    pub occurred_at_secs: i64,
    pub uptime_ms: Option<i64>,
}

/// Decide what timestamp a legacy payload should be stored under.
///
/// Legacy firmware sends uptime milliseconds in the `timestamp` field. Values
/// outside the plausible epoch window are treated as server receive time while
/// the raw value is retained separately as `device_uptime_ms`.
pub fn resolve_point_time(raw_ts: Option<i64>, now_secs: i64) -> (i64, Option<i64>) {
    match raw_ts {
        Some(ts) if ts >= MIN_EPOCH_SECS && ts <= now_secs + FUTURE_GRACE_SECS => (ts, None),
        Some(ts) if ts > 0 => (now_secs, Some(ts)),
        _ => (now_secs, None),
    }
}

fn number(value: &Value) -> Option<Result<f64, MappingError>> {
    match value {
        Value::Number(n) => Some(
            n.as_f64()
                .filter(|v| v.is_finite())
                .ok_or(MappingError::InvalidNumber("numeric".into())),
        ),
        Value::String(s) => s
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
            .map(Ok),
        _ => None,
    }
}

fn get_f64(obj: &Value, path: &[&str]) -> Result<Option<f64>, MappingError> {
    let mut cur = obj;
    for key in path {
        match cur.get(*key) {
            Some(v) => cur = v,
            None => return Ok(None),
        }
    }
    match number(cur) {
        Some(Ok(v)) => Ok(Some(v)),
        Some(Err(_)) => Err(MappingError::InvalidNumber(path.join("."))),
        None if cur.is_null() => Ok(None),
        None => Err(MappingError::InvalidNumber(path.join("."))),
    }
}

fn get_f64_top(obj: &Value, key: &str) -> Result<Option<f64>, MappingError> {
    get_f64(obj, &[key])
}

fn get_i64(obj: &Value, key: &str) -> Option<i64> {
    let v = obj.get(key)?;
    if let Some(i) = v.as_i64() {
        return Some(i);
    }
    if let Some(f) = v.as_f64() {
        if f.is_finite() && f.fract() == 0.0 {
            return Some(f as i64);
        }
    }
    v.as_str()?.trim().parse::<i64>().ok()
}

fn raw_timestamp(obj: &Value) -> Option<i64> {
    ["timestamp", "ts", "t"]
        .iter()
        .find_map(|k| get_i64(obj, k))
}

fn fmt_float(v: f64) -> String {
    let mut buf = ryu::Buffer::new();
    buf.format_finite(v).to_string()
}

fn escape_string(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Influx tag values escape backslashes, commas, equals signs and spaces.
fn escape_tag(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace(',', "\\,")
        .replace('=', "\\=")
        .replace(' ', "\\ ")
}

fn render_tags(tags: &[(&str, &str)]) -> String {
    let mut out = String::new();
    for (k, v) in tags {
        if v.trim().is_empty() {
            continue;
        }
        out.push(',');
        out.push_str(&escape_tag(k));
        out.push('=');
        out.push_str(&escape_tag(v.trim()));
    }
    out
}

#[derive(Debug, Default)]
struct FieldSet(BTreeMap<String, String>);

impl FieldSet {
    fn float(&mut self, key: &str, value: Option<f64>) {
        if let Some(v) = value {
            self.0.insert(key.to_string(), fmt_float(v));
        }
    }
    fn int(&mut self, key: &str, value: Option<i64>) {
        if let Some(v) = value {
            self.0.insert(key.to_string(), format!("{v}i"));
        }
    }
    fn string(&mut self, key: &str, value: Option<String>) {
        if let Some(v) = value {
            self.0
                .insert(key.to_string(), format!("\"{}\"", escape_string(&v)));
        }
    }
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    fn render(&self) -> String {
        self.0
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(",")
    }
}

fn string_field(obj: &Value, key: &str) -> Option<String> {
    match obj.get(key) {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    }
}

/// Map panel telemetry from the legacy gateway JSON or canonical v2 payload.
/// Writes the legacy untouched `panel_data` measurement.
pub fn map_panel_payload(
    payload: &Value,
    now_secs: i64,
    gateway_epoch_secs: Option<i64>,
) -> Result<MappedPoint, MappingError> {
    map_panel_with_meta(payload, now_secs, gateway_epoch_secs, "panel_data", &[])
}

/// Map panel telemetry into the multi-panel measurement `panel_data_v2` with
/// `site`, `gateway` and `panel` tags. Field names/values and timestamp logic
/// are identical to `map_panel_payload` so dashboard calculations stay intact.
pub fn map_panel_v2_payload(
    payload: &Value,
    now_secs: i64,
    gateway_epoch_secs: Option<i64>,
    site: &str,
    gateway: &str,
    panel: &str,
) -> Result<MappedPoint, MappingError> {
    map_panel_with_meta(
        payload,
        now_secs,
        gateway_epoch_secs,
        "panel_data_v2",
        &[("site", site), ("gateway", gateway), ("panel", panel)],
    )
}

fn map_panel_with_meta(
    payload: &Value,
    now_secs: i64,
    gateway_epoch_secs: Option<i64>,
    measurement: &'static str,
    tags: &[(&str, &str)],
) -> Result<MappedPoint, MappingError> {
    payload.as_object().ok_or(MappingError::NotObject)?;

    // Gateway epoch time (v2) wins when plausible; otherwise legacy device
    // timestamp logic applies.
    let raw_ts = raw_timestamp(payload);
    let (ts, uptime) = match gateway_epoch_secs {
        Some(g) if g >= MIN_EPOCH_SECS && g <= now_secs + FUTURE_GRACE_SECS => {
            // With a trusted gateway timestamp, only an implausible raw value is
            // recorded as device uptime; an epoch in `timestamp` is not uptime.
            let uptime =
                raw_ts.filter(|t| *t < MIN_EPOCH_SECS || *t > now_secs + FUTURE_GRACE_SECS);
            (g, uptime)
        }
        _ => resolve_point_time(raw_ts, now_secs),
    };

    let mut f = FieldSet::default();

    f.string("device", string_field(payload, "device"));
    f.int("panel_id", get_i64(payload, "panel_id"));
    f.int("message_id", get_i64(payload, "message_id"));

    for (path, field) in [
        (&["voltage", "v12"][..], "voltage_l12_v"),
        (&["voltage", "v23"][..], "voltage_l23_v"),
        (&["voltage", "v31"][..], "voltage_l31_v"),
        (&["voltage", "v1"][..], "voltage_l1_v"),
        (&["voltage", "v2"][..], "voltage_l2_v"),
        (&["voltage", "v3"][..], "voltage_l3_v"),
    ] {
        f.float(field, get_f64(payload, path)?);
    }
    f.float("frequency_hz", get_f64_top(payload, "frequency")?);

    for (path, field) in [
        (&["current", "i1"][..], "current_l1_a"),
        (&["current", "i2"][..], "current_l2_a"),
        (&["current", "i3"][..], "current_l3_a"),
        (&["current", "in"][..], "current_neutral_a"),
    ] {
        f.float(field, get_f64(payload, path)?);
    }

    for (path, field) in [
        (&["power", "total"][..], "power_active_total_w"),
        (&["power", "kvar"][..], "power_reactive_total_var"),
        (&["power", "kva"][..], "power_apparent_total_va"),
        (&["power", "l1"][..], "power_active_l1_w"),
        (&["power", "l2"][..], "power_active_l2_w"),
        (&["power", "l3"][..], "power_active_l3_w"),
    ] {
        f.float(field, get_f64(payload, path)?);
    }
    f.float("power_factor", get_f64_top(payload, "pf")?);

    for (path, field) in [
        (&["thd_voltage", "v12"][..], "thd_voltage_l12_percent"),
        (&["thd_voltage", "v23"][..], "thd_voltage_l23_percent"),
        (&["thd_voltage", "v31"][..], "thd_voltage_l31_percent"),
        (&["thd_voltage", "v1"][..], "thd_voltage_l1_percent"),
        (&["thd_voltage", "v2"][..], "thd_voltage_l2_percent"),
        (&["thd_voltage", "v3"][..], "thd_voltage_l3_percent"),
    ] {
        f.float(field, get_f64(payload, path)?);
    }
    for (path, field) in [
        (&["thd_current", "i1"][..], "thd_current_l1_percent"),
        (&["thd_current", "i2"][..], "thd_current_l2_percent"),
        (&["thd_current", "i3"][..], "thd_current_l3_percent"),
    ] {
        f.float(field, get_f64(payload, path)?);
    }
    f.float("energy_wh", get_f64_top(payload, "energy")?);

    if let Some(u) = uptime {
        f.int("device_uptime_ms", Some(u));
    }
    // v2 metadata, only when present, so legacy fixtures remain unchanged.
    if let Some(v) = get_f64_top(payload, "gateway_ts")? {
        let _ = v;
    }
    f.string("gateway_id", string_field(payload, "gateway_id"));
    f.string("node_mac", string_field(payload, "node_mac"));

    if f.is_empty() {
        return Err(MappingError::NoFields);
    }

    let line = format!(
        "{}{} {} {}",
        measurement,
        render_tags(tags),
        f.render(),
        ts.saturating_mul(1_000_000_000)
    );
    Ok(MappedPoint {
        measurement,
        kind: PointKind::Telemetry,
        line,
        occurred_at_secs: ts,
        uptime_ms: uptime,
    })
}

/// Map an outage alert from legacy gateway JSON or canonical v2 payload.
pub fn map_alert_payload(
    payload: &Value,
    now_secs: i64,
    gateway_epoch_secs: Option<i64>,
) -> Result<MappedPoint, MappingError> {
    payload.as_object().ok_or(MappingError::NotObject)?;
    let raw_ts = raw_timestamp(payload);
    let (ts, uptime) = match gateway_epoch_secs {
        Some(g) if g >= MIN_EPOCH_SECS && g <= now_secs + FUTURE_GRACE_SECS => {
            let uptime =
                raw_ts.filter(|t| *t < MIN_EPOCH_SECS || *t > now_secs + FUTURE_GRACE_SECS);
            (g, uptime)
        }
        _ => resolve_point_time(raw_ts, now_secs),
    };

    let mut f = FieldSet::default();
    f.string("device", string_field(payload, "device"));
    f.string("node", string_field(payload, "node"));
    f.string(
        "node_id",
        string_field(payload, "node_id").or_else(|| string_field(payload, "node")),
    );
    f.string("status", string_field(payload, "status"));
    let power_status = get_i64(payload, "power_status").or_else(|| {
        string_field(payload, "status").and_then(|s| match s.to_ascii_uppercase().as_str() {
            "ON" => Some(1),
            "OFF" => Some(0),
            _ => None,
        })
    });
    f.int("power_status", power_status);
    f.float("battery_percent", get_f64_top(payload, "battery_percent")?);
    f.string("gateway_id", string_field(payload, "gateway_id"));
    f.string("node_mac", string_field(payload, "node_mac"));
    if let Some(u) = uptime {
        f.int("device_uptime_ms", Some(u));
    }

    if f.is_empty() {
        return Err(MappingError::NoFields);
    }
    let line = format!(
        "alert_data {} {}",
        f.render(),
        ts.saturating_mul(1_000_000_000)
    );
    Ok(MappedPoint {
        measurement: "alert_data",
        kind: PointKind::Alert,
        line,
        occurred_at_secs: ts,
        uptime_ms: uptime,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: i64 = 1_800_000_000;

    fn full_panel() -> Value {
        json!({
            "device": "DIRIS_A20",
            "panel_id": 1,
            "message_id": 77,
            "timestamp": 385000,
            "voltage": {"v12": 402.58, "v23": 405.24, "v31": 405.92, "v1": 231.49, "v2": 233.21, "v3": 236.40},
            "frequency": 50.05,
            "current": {"i1": 16.965, "i2": 15.345, "i3": 6.615, "in": 7.065},
            "power": {"total": 84.9, "kvar": -10.8, "kva": 85.6, "l1": 37.2, "l2": 34.3, "l3": 13.3},
            "pf": 0.991,
            "thd_voltage": {"v12": 2.6, "v23": 2.6, "v31": 2.5, "v1": 3.8, "v2": 3.8, "v3": 3.6},
            "thd_current": {"i1": 23.0, "i2": 26.3, "i3": 53.4},
            "energy": 6173491.9
        })
    }

    #[test]
    fn panel_maps_every_legacy_field() {
        let p = map_panel_payload(&full_panel(), NOW, None).unwrap();
        assert_eq!(p.measurement, "panel_data");
        assert_eq!(p.occurred_at_secs, NOW);
        assert_eq!(p.uptime_ms, Some(385000));
        for needle in [
            "device=\"DIRIS_A20\"",
            "panel_id=1i",
            "message_id=77i",
            "voltage_l12_v=402.58",
            "voltage_l31_v=405.92",
            "voltage_l1_v=231.49",
            "frequency_hz=50.05",
            "current_l1_a=16.965",
            "current_neutral_a=7.065",
            "power_active_total_w=84.9",
            "power_reactive_total_var=-10.8",
            "power_apparent_total_va=85.6",
            "power_active_l3_w=13.3",
            "power_factor=0.991",
            "thd_voltage_l12_percent=2.6",
            "thd_voltage_l3_percent=3.6",
            "thd_current_l1_percent=23",
            "thd_current_l3_percent=53.4",
            "energy_wh=6173491.9",
            "device_uptime_ms=385000i",
        ] {
            assert!(p.line.contains(needle), "missing {needle} in {}", p.line);
        }
        assert!(p.line.ends_with(&format!(" {}", NOW * 1_000_000_000)));
    }

    #[test]
    fn valid_epoch_timestamp_is_kept() {
        let mut payload = full_panel();
        payload["timestamp"] = json!(1_700_000_000i64);
        let p = map_panel_payload(&payload, NOW, None).unwrap();
        assert_eq!(p.occurred_at_secs, 1_700_000_000);
        assert_eq!(p.uptime_ms, None);
        assert!(!p.line.contains("device_uptime_ms"));
    }

    #[test]
    fn future_timestamp_falls_back_to_now() {
        let mut payload = full_panel();
        payload["timestamp"] = json!(NOW + FUTURE_GRACE_SECS + 5);
        let p = map_panel_payload(&payload, NOW, None).unwrap();
        assert_eq!(p.occurred_at_secs, NOW);
        assert_eq!(p.uptime_ms, Some(NOW + FUTURE_GRACE_SECS + 5));
    }

    #[test]
    fn alert_maps_legacy_payload() {
        let payload = json!({
            "device": "POWER_ALERT", "node": "GEDUNG_A", "status": "OFF",
            "power_status": 0, "battery_percent": 24.1, "timestamp": 547941
        });
        let p = map_alert_payload(&payload, NOW, None).unwrap();
        assert_eq!(p.measurement, "alert_data");
        assert_eq!(p.occurred_at_secs, NOW);
        for needle in [
            "device=\"POWER_ALERT\"",
            "node=\"GEDUNG_A\"",
            "node_id=\"GEDUNG_A\"",
            "status=\"OFF\"",
            "power_status=0i",
            "battery_percent=24.1",
            "device_uptime_ms=547941i",
        ] {
            assert!(p.line.contains(needle), "missing {needle} in {}", p.line);
        }
    }

    #[test]
    fn alert_maps_v2_identity_and_string_status() {
        let payload = json!({
            "device": "POWER_ALERT", "node_id": "GEDUNG_B", "node_mac": "AA:BB:CC:DD:EE:FF",
            "status": "ON", "battery_percent": 87, "gateway_id": "gw-1"
        });
        let p = map_alert_payload(&payload, NOW, Some(NOW - 5)).unwrap();
        assert_eq!(p.occurred_at_secs, NOW - 5);
        assert_eq!(p.uptime_ms, None);
        assert!(!p.line.contains("device_uptime_ms"));
        assert!(p.line.contains("power_status=1i"));
        assert!(p.line.contains("node_id=\"GEDUNG_B\""));
        assert!(p.line.contains("gateway_id=\"gw-1\""));
    }

    #[test]
    fn rejects_empty_and_non_numeric_payloads() {
        assert_eq!(
            map_panel_payload(&json!({}), NOW, None),
            Err(MappingError::NoFields)
        );
        assert_eq!(
            map_panel_payload(&json!({"frequency": "abc"}), NOW, None),
            Err(MappingError::InvalidNumber("frequency".into()))
        );
        assert_eq!(
            map_alert_payload(&json!([]), NOW, None),
            Err(MappingError::NotObject)
        );
    }

    #[test]
    fn strings_are_escaped() {
        let payload = json!({"device": "A\"B\\C", "battery_percent": 10, "power_status": 0});
        let p = map_alert_payload(&payload, NOW, None).unwrap();
        assert!(p.line.contains("device=\"A\\\"B\\\\C\""));
    }

    #[test]
    fn panel_v2_adds_identical_fields_with_site_gateway_panel_tags() {
        let payload = full_panel();
        let legacy = map_panel_payload(&payload, NOW, None).unwrap();
        let v2 = map_panel_v2_payload(&payload, NOW, None, "site-1", "gw-1", "PANEL-01").unwrap();
        assert_eq!(v2.measurement, "panel_data_v2");
        assert_eq!(v2.occurred_at_secs, legacy.occurred_at_secs);
        assert!(v2
            .line
            .starts_with("panel_data_v2,site=site-1,gateway=gw-1,panel=PANEL-01 "));
        let legacy_fields = legacy.line.split_once(' ').unwrap().1;
        let v2_fields = v2.line.split_once(' ').unwrap().1;
        assert_eq!(
            v2_fields, legacy_fields,
            "field values/order must stay identical"
        );
        assert!(v2_fields.ends_with(&format!(" {}", NOW * 1_000_000_000)));
    }

    #[test]
    fn panel_v2_escapes_tag_values() {
        let payload = full_json_min();
        let point = map_panel_v2_payload(&payload, NOW, None, "s ite", "gw,1", "P=01").unwrap();
        assert!(point
            .line
            .starts_with("panel_data_v2,site=s\\ ite,gateway=gw\\,1,panel=P\\=01 "));
    }

    fn full_json_min() -> Value {
        json!({"frequency": 50.0})
    }
}

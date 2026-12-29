//! Simulator for one gateway pair (Gateway 2 + Gateway 1 + panel + two alert nodes).
//!
//! It speaks the same MQTT protocol as the firmware v2 sources: periodic status
//! and telemetry, config ACK/rollback, and signed OTA progress including
//! battery/asleep deferral and alert preemption. It does NOT flash real flash
//! partitions and is not a substitute for hardware-in-the-loop testing.

use chrono::Utc;
use power_core::config::{validate_device_config, DeviceKind};
use power_core::ota::{verifying_key_from_hex, OtaManifest};
use power_core::topic;
use rumqttc::{AsyncClient, Event, MqttOptions, Packet, QoS};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use uuid::Uuid;

#[derive(Debug, Clone)]
struct Settings {
    mqtt_host: String,
    mqtt_port: u16,
    mqtt_user: String,
    mqtt_pass: String,
    client_id: String,
    site: String,
    gateway: String,
    telemetry_secs: u64,
    status_secs: u64,
    battery: f64,
    preempt_first_alert: bool,
    legacy_once: bool,
    panel_count: usize,
}

impl Settings {
    fn from_env() -> Self {
        let env = |k: &str, d: &str| {
            std::env::var(k)
                .ok()
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| d.to_string())
        };
        Self {
            mqtt_host: env("SIM_MQTT_HOST", "localhost"),
            mqtt_port: env("SIM_MQTT_PORT", "1883").parse().unwrap_or(1883),
            mqtt_user: env("SIM_MQTT_USERNAME", "sim-gateway"),
            mqtt_pass: env("SIM_MQTT_PASSWORD", "gateway-pass-dev"),
            client_id: env("SIM_CLIENT_ID", "sim-gateway-site-1-gw-1"),
            site: env("SIM_SITE", "site-1"),
            gateway: env("SIM_GATEWAY", "gw-1"),
            telemetry_secs: env("SIM_TELEMETRY_SECS", "5").parse().unwrap_or(5).max(1),
            status_secs: env("SIM_STATUS_SECS", "15").parse().unwrap_or(15).max(3),
            battery: env("SIM_BATTERY", "82").parse().unwrap_or(82.0),
            preempt_first_alert: env("SIM_PREEMPT_FIRST_ALERT", "false") == "true",
            legacy_once: env("SIM_LEGACY_TOPICS", "true") == "true",
            panel_count: env("SIM_PANEL_COUNT", "11")
                .parse::<usize>()
                .unwrap_or(11)
                .clamp(1, 20),
        }
    }
}

#[derive(Debug, Clone)]
struct NodeSim {
    node_id: String,
    mac: String,
    firmware_version: String,
    version_code: i64,
    config_revision: i32,
}

fn panel_node(index: i32) -> NodeSim {
    let node_id = format!("PANEL-{index:02}");
    let mac = if index == 1 {
        "AA:BB:CC:00:00:01".to_string()
    } else {
        format!("AA:BB:CC:01:00:{index:02X}")
    };
    NodeSim {
        node_id,
        mac,
        firmware_version: "2.0.0-sim".into(),
        version_code: 20000,
        config_revision: 0,
    }
}

#[derive(Debug, Clone)]
struct SimState {
    uplink_version: String,
    uplink_code: i64,
    uplink_config_revision: i32,
    radio_version: String,
    radio_code: i64,
    radio_config_revision: i32,
    panels: Vec<NodeSim>,
    alert_a: NodeSim,
    alert_b: NodeSim,
    status_interval_secs: u64,
    cadence_secs: u64,
    alert_ota_enabled: bool,
    alert_battery_min_percent: f64,
    alert_ota_window_secs: u64,
    configs: HashMap<String, Value>,
    boot: chrono::DateTime<Utc>,
}

impl SimState {
    fn new(panel_count: usize) -> Self {
        let n = panel_count.clamp(1, 20);
        Self {
            uplink_version: "2.0.0-sim".into(),
            uplink_code: 20000,
            uplink_config_revision: 0,
            radio_version: "2.0.0-sim".into(),
            radio_code: 20000,
            radio_config_revision: 0,
            panels: (1..=n as i32).map(panel_node).collect(),
            alert_a: NodeSim {
                node_id: "GEDUNG_A".into(),
                mac: "AA:BB:CC:00:00:02".into(),
                firmware_version: "2.0.0-sim".into(),
                version_code: 20000,
                config_revision: 0,
            },
            alert_b: NodeSim {
                node_id: "GEDUNG_B".into(),
                mac: "AA:BB:CC:00:00:03".into(),
                firmware_version: "2.0.0-sim".into(),
                version_code: 20000,
                config_revision: 0,
            },
            status_interval_secs: 15,
            cadence_secs: 5,
            alert_ota_enabled: true,
            alert_battery_min_percent: 35.0,
            alert_ota_window_secs: 600,
            configs: HashMap::new(),
            boot: Utc::now(),
        }
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

async fn publish_json(client: &AsyncClient, topic: &str, value: &Value) {
    match serde_json::to_vec(value) {
        Ok(payload) => {
            if let Err(e) = client
                .publish(topic, QoS::AtLeastOnce, false, payload)
                .await
            {
                tracing::warn!(topic, error = %e, "publish failed");
            }
        }
        Err(e) => tracing::warn!(error = %e, "serialize failed"),
    }
}

async fn publish_status(client: &AsyncClient, cfg: &Settings, state: &Arc<Mutex<SimState>>) {
    let st = state.lock().await;
    let uptime = (Utc::now() - st.boot).num_seconds().max(0);
    let mut nodes: Vec<Value> = Vec::new();
    for p in &st.panels {
        nodes.push(json!({
            "node_id": p.node_id, "kind": "node-panel", "mac": p.mac, "online": true,
            "firmware_version": p.firmware_version, "version_code": p.version_code,
            "config_revision": p.config_revision
        }));
    }
    for (a, pwr) in [(&st.alert_a, 1), (&st.alert_b, 1)] {
        nodes.push(json!({
            "node_id": a.node_id, "kind": "node-alert", "mac": a.mac, "online": true,
            "battery_percent": cfg.battery, "firmware_version": a.firmware_version,
            "version_code": a.version_code, "config_revision": a.config_revision,
            "power_status": pwr
        }));
    }
    let peer_count = st.panels.len() + 2;
    let payload = json!({
        "online": true,
        "firmware_version": st.uplink_version,
        "version_code": st.uplink_code,
        "config_revision": st.uplink_config_revision,
        "hardware_model": "esp32",
        "firmware_kind": "gateway-uplink",
        "simulated": true,
        "uptime_secs": uptime,
        "source": "sim-gateway",
        "radio": {
            "online": true,
            "firmware_version": st.radio_version,
            "version_code": st.radio_code,
            "config_revision": st.radio_config_revision,
            "mac": "80:F3:DA:AC:F3:F0",
            "uart": {"tx_errors": 0, "rx_errors": 0, "framing": "v2"},
            "espnow": {"channel": 1, "peers": peer_count}
        },
        "nodes": nodes
    });
    drop(st);
    publish_json(
        client,
        &topic::status_topic(&cfg.site, &cfg.gateway),
        &payload,
    )
    .await;
}

fn panel_payload(cfg: &Settings, seq: u64, node: &NodeSim, index: i32) -> Value {
    let t = Utc::now().timestamp();
    // Deterministic, realistic DIRIS-like values with small daily variation and
    // per-panel load differences so dashboard filtering is easy to verify.
    let wobble = ((seq % 20) as f64 - 10.0) * 0.35;
    let factor = 0.60 + (index as f64) * 0.085;
    let total = (2840.0 * factor) + wobble * 18.0;
    let kva = (2880.6 * factor) + wobble * 18.0;
    let v_base = 231.49 + (index as f64 - 1.0) * 0.18 + wobble;
    json!({
        "device": "DIRIS_A20",
        "panel_id": index,
        "message_id": seq,
        "timestamp": t,
        "gateway_ts": t,
        "gateway_id": cfg.gateway,
        "node_id": node.node_id,
        "node_mac": node.mac,
        "voltage": {"v12": 402.58 + wobble, "v23": 405.24 + wobble, "v31": 405.92, "v1": v_base, "v2": v_base + 1.7, "v3": v_base + 4.9},
        "frequency": 50.02,
        "current": {"i1": 16.965 * factor + wobble * 0.2, "i2": 15.345 * factor, "i3": 6.615 * factor, "in": 7.065 * factor},
        "power": {"total": total, "kvar": -110.8 * factor, "kva": kva, "l1": 1237.2 * factor, "l2": 1134.3 * factor, "l3": 468.5 * factor},
        "pf": 0.991,
        "thd_voltage": {"v12": 2.6, "v23": 2.6, "v31": 2.5, "v1": 3.8, "v2": 3.8, "v3": 3.6},
        "thd_current": {"i1": 23.0, "i2": 26.3, "i3": 53.4},
        "energy": 5000000.0 + (index as f64) * 100000.0 + (seq as f64) * 3.94
    })
}

fn legacy_panel_payload() -> Value {
    let t = Utc::now().timestamp();
    json!({
        "device": "DIRIS_A20", "panel_id": 1, "message_id": 1, "timestamp": t,
        "voltage": {"v12": 402.58, "v23": 405.24, "v31": 405.92, "v1": 231.49, "v2": 233.21, "v3": 236.40},
        "frequency": 50.05,
        "current": {"i1": 16.965, "i2": 15.345, "i3": 6.615, "in": 7.065},
        "power": {"total": 2840.9, "kvar": -110.8, "kva": 2880.6, "l1": 1237.2, "l2": 1134.3, "l3": 468.5},
        "pf": 0.991,
        "thd_voltage": {"v12": 2.6, "v23": 2.6, "v31": 2.5, "v1": 3.8, "v2": 3.8, "v3": 3.6},
        "thd_current": {"i1": 23.0, "i2": 26.3, "i3": 53.4},
        "energy": 6173491.9
    })
}

async fn handle_config(
    client: AsyncClient,
    cfg: Settings,
    state: Arc<Mutex<SimState>>,
    payload: &[u8],
) {
    let v: Value = match serde_json::from_slice(payload) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(error = %e, "bad config command");
            return;
        }
    };
    let assignment_id = v
        .get("assignment_id")
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s).ok());
    let target_kind = v.get("target_kind").and_then(Value::as_str).unwrap_or("");
    let target_id = v.get("target_id").cloned().unwrap_or(Value::Null);
    let revision = v.get("revision").and_then(Value::as_i64).unwrap_or(0) as i32;
    let nonce = v
        .get("nonce")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let config = v.get("config").cloned().unwrap_or(Value::Null);
    let Some(assignment_id) = assignment_id else {
        return;
    };
    let ack_topic = topic::config_ack_topic(&cfg.site, &cfg.gateway);
    let base = json!({"assignment_id": assignment_id, "target_kind": target_kind, "target_id": target_id, "revision": revision, "nonce": nonce});

    let mut delivered = base.clone();
    delivered["status"] = json!("delivered");
    publish_json(&client, &ack_topic, &delivered).await;
    tokio::time::sleep(Duration::from_millis(350)).await;

    let Some(kind) = DeviceKind::parse(target_kind) else {
        let mut rejected = base;
        rejected["status"] = json!("rejected");
        rejected["reason"] = json!("unknown target_kind");
        publish_json(&client, &ack_topic, &rejected).await;
        return;
    };
    if let Err(issues) = validate_device_config(kind, &config) {
        let mut rejected = base;
        rejected["status"] = json!("rejected");
        rejected["reason"] = json!(issues
            .iter()
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join("; "));
        publish_json(&client, &ack_topic, &rejected).await;
        return;
    }

    // Simulate the last-known-good rollback path: an unreachable MQTT broker
    // configured on Gateway 2 fails the apply and restores the previous config.
    if kind == DeviceKind::GatewayUplink {
        if let Some(host) = config.get("mqtt_host").and_then(Value::as_str) {
            if host.ends_with(".invalid") || host == "unreachable" {
                tokio::time::sleep(Duration::from_millis(400)).await;
                let mut rb = base;
                rb["status"] = json!("rolled_back");
                rb["reason"] = json!(format!(
                    "simulated broker unreachable: {host}; restored last-known-good"
                ));
                publish_json(&client, &ack_topic, &rb).await;
                return;
            }
        }
    }

    // Apply safe config fields to simulator state.
    {
        let mut st = state.lock().await;
        st.configs.insert(target_kind.to_string(), config.clone());
        match kind {
            DeviceKind::GatewayUplink => {
                st.uplink_config_revision = revision;
                if let Some(n) = config.get("status_interval_secs").and_then(Value::as_u64) {
                    st.status_interval_secs = n.clamp(10, 300);
                }
            }
            DeviceKind::GatewayRadio => st.radio_config_revision = revision,
            DeviceKind::NodePanel => {
                let target_key = v
                    .get("node_id")
                    .and_then(Value::as_str)
                    .or_else(|| v.get("target_mac").and_then(Value::as_str))
                    .or_else(|| v.get("target_name").and_then(Value::as_str))
                    .unwrap_or("")
                    .to_string();
                let only_one = st.panels.len() == 1;
                let found = st.panels.iter().position(|p| {
                    !target_key.is_empty()
                        && (p.node_id.eq_ignore_ascii_case(&target_key)
                            || p.mac.eq_ignore_ascii_case(&target_key)
                            || target_key
                                .to_lowercase()
                                .contains(&p.node_id.to_lowercase()))
                });
                if let Some(idx) = found.or(if only_one { Some(0) } else { None }) {
                    if let Some(panel) = st.panels.get_mut(idx) {
                        panel.config_revision = revision;
                    }
                }
                if let Some(n) = config.get("cadence_secs").and_then(Value::as_u64) {
                    st.cadence_secs = n.clamp(1, 300);
                }
            }
            DeviceKind::NodeAlert => {
                if let Some(n) = config.get("ota_enabled").and_then(Value::as_bool) {
                    st.alert_ota_enabled = n;
                }
                if let Some(n) = config.get("battery_min_percent").and_then(Value::as_f64) {
                    st.alert_battery_min_percent = n;
                }
                if let Some(n) = config.get("ota_window_secs").and_then(Value::as_u64) {
                    st.alert_ota_window_secs = n;
                }
                // In a real system the node ACKs at its next wake. The simulator
                // maps target names to GEDUNG_A / GEDUNG_B for demo revisions.
                let target_name = v
                    .get("target_name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_lowercase();
                let _ = target_name;
                if target_kind == "node-alert" {
                    st.alert_a.config_revision = revision;
                    st.alert_b.config_revision = revision;
                }
            }
        }
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut applied = base;
    applied["status"] = json!("applied");
    applied["reason"] = json!("applied in simulator; ACK sent");
    publish_json(&client, &ack_topic, &applied).await;
    tracing::info!(%assignment_id, target_kind, revision, "config applied (sim)");
}

#[derive(Debug, Deserialize)]
struct OtaCommand {
    job_id: Uuid,
    #[allow(dead_code)]
    artifact_id: Option<Uuid>,
    target_kind: String,
    #[allow(dead_code)]
    target_id: Option<Value>,
    #[serde(default)]
    target_name: String,
    #[serde(default)]
    node_id: String,
    #[serde(default)]
    target_mac: String,
    manifest: OtaManifest,
    signature: String,
    public_key: String,
    url: String,
    #[allow(dead_code)]
    attempt: Option<i32>,
}

async fn handle_ota(
    client: AsyncClient,
    http: reqwest::Client,
    cfg: Settings,
    state: Arc<Mutex<SimState>>,
    preempted_once: Arc<AtomicBool>,
    payload: &[u8],
) {
    let cmd: OtaCommand = match serde_json::from_slice(payload) {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error = %e, "bad OTA command");
            return;
        }
    };
    let topic_p = topic::ota_progress_topic(&cfg.site, &cfg.gateway);
    let job_id = cmd.job_id;
    let total = cmd.manifest.size as i64;
    let kind_text = cmd.target_kind.clone();
    let version_text = cmd.manifest.version.clone();
    let send = |state_name: &str,
                progress: i32,
                bytes_done: i64,
                error: Option<&str>,
                reason: Option<&str>| {
        let client = client.clone();
        let topic_p = topic_p.clone();
        let kind_text = kind_text.clone();
        let version_text = version_text.clone();
        let state_name = state_name.to_string();
        let error = error.map(str::to_string);
        let reason = reason.map(str::to_string);
        async move {
            let mut v = json!({
                "job_id": job_id, "state": state_name, "progress": progress,
                "bytes_done": bytes_done, "bytes_total": total,
                "target_kind": kind_text, "version": version_text
            });
            if let Some(e) = error {
                v["error"] = json!(e);
            }
            if let Some(r) = reason {
                v["reason"] = json!(r);
            }
            publish_json(&client, &topic_p, &v).await;
        }
    };

    // 1. Offer.
    send("offered", 0, 0, None, None).await;
    tracing::info!(job_id = %cmd.job_id, kind = %cmd.manifest.kind, version = %cmd.manifest.version, "OTA offered (sim)");

    if cmd.manifest.kind.as_str() != cmd.target_kind {
        send(
            "failed",
            0,
            0,
            Some("wrong_kind"),
            Some("manifest kind does not match target"),
        )
        .await;
        return;
    }

    // 2. Verify pinned public key + manifest signature before touching flash.
    let verify = (|| -> Result<(), &'static str> {
        let key = verifying_key_from_hex(&cmd.public_key).map_err(|_| "invalid_signature")?;
        cmd.manifest
            .verify(&cmd.signature, &key)
            .map_err(|_| "bad_signature")?;
        Ok(())
    })();
    if let Err(code) = verify {
        send(
            "failed",
            0,
            0,
            Some(code),
            Some("manifest signature verification failed"),
        )
        .await;
        return;
    }

    // 3. Node-specific policy (battery / wake / alert preemption).
    if cmd.target_kind == "node-alert" {
        let (enabled, min_battery, _window) = {
            let st = state.lock().await;
            (
                st.alert_ota_enabled,
                st.alert_battery_min_percent,
                st.alert_ota_window_secs,
            )
        };
        if !enabled {
            send("queued", 0, 0, None, Some("ota_disabled")).await;
            return;
        }
        if cfg.battery < min_battery {
            send("queued", 0, 0, None, Some("battery_low")).await;
            return;
        }
        if cfg.preempt_first_alert && !preempted_once.swap(true, Ordering::SeqCst) {
            send(
                "transferring",
                20,
                (cmd.manifest.size / 5) as i64,
                None,
                None,
            )
            .await;
            tokio::time::sleep(Duration::from_millis(300)).await;
            send("queued", 0, 0, None, Some("preempted_by_alert")).await;
            tracing::info!(job_id = %cmd.job_id, "alert OTA preempted by simulated power-status change");
            return;
        }
    }

    // 4. Download over HTTP(S) and verify size + SHA-256.
    send("downloading", 10, 0, None, None).await;
    let downloaded = match http.get(&cmd.url).send().await {
        Ok(resp) if resp.status().is_success() => resp.bytes().await.map(|b| b.to_vec()),
        Ok(resp) => {
            send(
                "failed",
                10,
                0,
                Some("download_failed"),
                Some(&format!("HTTP {}", resp.status().as_u16())),
            )
            .await;
            return;
        }
        Err(e) => {
            send(
                "failed",
                10,
                0,
                Some("download_failed"),
                Some(&e.to_string()),
            )
            .await;
            return;
        }
    };
    let Ok(bytes) = downloaded else {
        send(
            "failed",
            10,
            0,
            Some("download_failed"),
            Some("download interrupted"),
        )
        .await;
        return;
    };
    if bytes.len() as u64 != cmd.manifest.size {
        send(
            "failed",
            15,
            bytes.len() as i64,
            Some("size_mismatch"),
            Some("downloaded size mismatch"),
        )
        .await;
        return;
    }
    if sha256_hex(&bytes) != cmd.manifest.sha256 {
        send(
            "failed",
            15,
            bytes.len() as i64,
            Some("sha256_mismatch"),
            Some("downloaded SHA-256 mismatch"),
        )
        .await;
        return;
    }

    // 5. Stream chunks in a realistic progression (UART/ESP-NOW relay).
    let total = bytes.len() as i64;
    let stages = [
        ("transferring", 35, 30),
        ("transferring", 65, 35),
        ("transferring", 85, 25),
    ];
    let mut done = 0i64;
    for (st, pct, share) in stages {
        tokio::time::sleep(Duration::from_millis(350)).await;
        done += total * share / 100;
        send(st, pct, done.min(total), None, None).await;
    }
    tokio::time::sleep(Duration::from_millis(250)).await;
    send("verifying", 90, total, None, None).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    send("rebooting", 95, total, None, None).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    send("trial", 97, total, None, None).await;
    tokio::time::sleep(Duration::from_millis(700)).await;

    // 6. Trial boot health checks passed → confirm and update simulated firmware.
    {
        let mut st = state.lock().await;
        let version = cmd.manifest.version.clone();
        let code = cmd.manifest.version_code as i64;
        match cmd.manifest.kind {
            DeviceKind::GatewayUplink => {
                st.uplink_version = version;
                st.uplink_code = code;
            }
            DeviceKind::GatewayRadio => {
                st.radio_version = version;
                st.radio_code = code;
            }
            DeviceKind::NodePanel => {
                let target = if !cmd.node_id.is_empty() {
                    cmd.node_id.clone()
                } else if !cmd.target_mac.is_empty() {
                    cmd.target_mac.clone()
                } else {
                    cmd.target_name.clone()
                };
                if let Some(panel) = st.panels.iter_mut().find(|p| {
                    p.node_id.eq_ignore_ascii_case(&target)
                        || p.mac.eq_ignore_ascii_case(&target)
                        || target.to_lowercase().contains(&p.node_id.to_lowercase())
                }) {
                    panel.firmware_version = version;
                    panel.version_code = code;
                }
            }
            DeviceKind::NodeAlert => {
                let target = cmd.target_name.to_lowercase();
                if target.contains("gedung b")
                    || target.contains("b") && !target.contains("gedung a")
                {
                    st.alert_b.firmware_version = version;
                    st.alert_b.version_code = code;
                } else {
                    st.alert_a.firmware_version = version;
                    st.alert_a.version_code = code;
                }
            }
        }
    }
    send(
        "healthy",
        100,
        total,
        None,
        Some("trial boot health checks passed"),
    )
    .await;
    tracing::info!(job_id = %cmd.job_id, target_kind = %cmd.target_kind, version = %cmd.manifest.version, "OTA completed (sim)");
    publish_status(&client, &cfg, &state).await;
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let cfg = Settings::from_env();
    let state = Arc::new(Mutex::new(SimState::new(cfg.panel_count)));
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()?;
    let preempted_once = Arc::new(AtomicBool::new(false));
    tracing::info!(site = %cfg.site, gateway = %cfg.gateway, broker = %format!("{}:{}", cfg.mqtt_host, cfg.mqtt_port), "starting gateway pair simulator");

    let mut seq: u64 = 0;
    let mut legacy_done = false;
    loop {
        let mut opts = MqttOptions::new(&cfg.client_id, &cfg.mqtt_host, cfg.mqtt_port);
        opts.set_keep_alive(Duration::from_secs(30));
        opts.set_clean_session(false);
        opts.set_credentials(&cfg.mqtt_user, &cfg.mqtt_pass);
        let (client, mut eventloop) = AsyncClient::new(opts, 128);
        let cmd_filter = format!("{}/+/+/cmd/#", topic::TOPIC_PREFIX);
        let _ = cmd_filter;
        let cmd_sub = format!("{}/{}/{}/cmd/#", topic::TOPIC_PREFIX, cfg.site, cfg.gateway);
        let subscribed = Arc::new(AtomicBool::new(false));
        let sub_flag = subscribed.clone();
        let sub_client = client.clone();
        let sub_topic = cmd_sub.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;
                if !sub_flag.load(Ordering::SeqCst) {
                    continue;
                }
                if let Err(e) = sub_client.subscribe(&sub_topic, QoS::AtLeastOnce).await {
                    tracing::warn!(error = %e, "subscribe failed");
                } else {
                    break;
                }
            }
        });

        let mut status_timer = tokio::time::interval(Duration::from_secs(cfg.status_secs.min(5)));
        let mut telemetry_timer = tokio::time::interval(Duration::from_secs(cfg.telemetry_secs));

        loop {
            tokio::select! {
                event = eventloop.poll() => {
                    match event {
                        Ok(Event::Incoming(Packet::ConnAck(_))) => {
                            tracing::info!("simulator connected to broker");
                            // Subscribe directly after ConnAck (the request channel is live).
                            if let Err(e) = client.subscribe(&cmd_sub, QoS::AtLeastOnce).await {
                                tracing::warn!(error = %e, "subscribe failed");
                            }
                            subscribed.store(true, Ordering::SeqCst);
                            publish_status(&client, &cfg, &state).await;
                            if cfg.legacy_once && !legacy_done {
                                legacy_done = true;
                                // Exercise legacy parsers once (also populates dashboards immediately).
                                let _ = client.publish(topic::LEGACY_TELEMETRY_TOPIC, QoS::AtLeastOnce, false, serde_json::to_vec(&legacy_panel_payload()).unwrap()).await;
                                let now = Utc::now().timestamp();
                                for (node, battery) in [("GEDUNG_A", 84.0), ("GEDUNG_B", 91.0)] {
                                    let alert = json!({"device":"POWER_ALERT","node":node,"status":"ON","power_status":1,"battery_percent":battery,"timestamp":now});
                                    let _ = client.publish(topic::LEGACY_ALERT_TOPIC, QoS::AtLeastOnce, false, serde_json::to_vec(&alert).unwrap()).await;
                                }
                            }
                        }
                        Ok(Event::Incoming(Packet::Publish(p))) => {
                            let topic_name = p.topic.clone();
                            let payload = p.payload.to_vec();
                            if topic_name.ends_with("/cmd/config") {
                                let c = client.clone(); let cf = cfg.clone(); let st = state.clone();
                                tokio::spawn(async move { handle_config(c, cf, st, &payload).await; });
                            } else if topic_name.ends_with("/cmd/ota") {
                                let c = client.clone(); let h = http.clone(); let cf = cfg.clone(); let st = state.clone(); let pre = preempted_once.clone();
                                tokio::spawn(async move { handle_ota(c, h, cf, st, pre, &payload).await; });
                            } else if topic_name.ends_with("/cmd/reboot") {
                                tracing::info!("reboot command received in simulator (ignored)");
                            }
                        }
                        Ok(_) => {}
                        Err(e) => {
                            tracing::warn!(error = %e, "simulator MQTT error; reconnecting");
                            break;
                        }
                    }
                }
                _ = status_timer.tick() => {
                    publish_status(&client, &cfg, &state).await;
                }
                _ = telemetry_timer.tick() => {
                    seq += 1;
                    let snapshot = { state.lock().await.panels.clone() };
                    for (i, panel) in snapshot.iter().enumerate() {
                        let payload = panel_payload(&cfg, seq, panel, (i + 1) as i32);
                        publish_json(&client, &topic::telemetry_topic(&cfg.site, &cfg.gateway), &payload).await;
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

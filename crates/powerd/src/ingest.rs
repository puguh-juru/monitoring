use crate::configs;
use crate::db;
use crate::influx::FluxPoint;
use crate::models::{ConfigAckMessage, NodeStatusPart, OtaProgressMessage, StatusMessage};
use crate::mqtt::InboundMessage;
use crate::ota;
use crate::state::AppState;
use crate::telegram;
use chrono::{DateTime, Utc};
use power_core::influx::{map_alert_payload, map_panel_payload, map_panel_v2_payload, MappedPoint};
use power_core::topic::{parse_topic, ParsedTopic, TopicRoute};
use serde_json::{json, Value};
use tokio::sync::mpsc;
use uuid::Uuid;

pub async fn ingest_loop(state: AppState, mut rx: mpsc::Receiver<InboundMessage>) {
    while let Some(msg) = rx.recv().await {
        let topic = msg.topic.clone();
        let preview = String::from_utf8_lossy(&msg.payload)
            .chars()
            .take(500)
            .collect::<String>();
        if let Err(reason) = handle_inbound(&state, &msg.topic, &msg.payload).await {
            tracing::warn!(topic = %msg.topic, reason = %reason, "message rejected");
            db::add_dead_letter(&state.pool, &topic, &preview, &reason).await;
        }
    }
    tracing::error!("ingest loop ended unexpectedly");
}

pub async fn handle_inbound(state: &AppState, topic: &str, payload: &[u8]) -> Result<(), String> {
    let parsed = parse_topic(topic).ok_or_else(|| "topic tidak dikenal".to_string())?;
    match parsed {
        ParsedTopic::LegacyTelemetry => handle_telemetry(state, payload, None, None).await,
        ParsedTopic::LegacyAlert => handle_alert(state, payload, None, None).await,
        ParsedTopic::Canonical(route) => match route {
            TopicRoute::Telemetry { site, gateway } => {
                handle_telemetry(state, payload, Some((site, gateway)), None).await
            }
            TopicRoute::Alert { site, gateway } => {
                handle_alert(state, payload, Some((site, gateway)), None).await
            }
            TopicRoute::Status { site, gateway } => {
                handle_status(state, payload, &site, &gateway).await
            }
            TopicRoute::Event { site, gateway } => {
                handle_event(state, payload, &site, &gateway).await
            }
            TopicRoute::ConfigAck { site, gateway } => {
                handle_config_ack(state, payload, &site, &gateway).await
            }
            TopicRoute::OtaProgress { site, gateway } => {
                handle_ota_progress(state, payload, &site, &gateway).await
            }
            TopicRoute::CmdConfig { .. }
            | TopicRoute::CmdOta { .. }
            | TopicRoute::CmdReboot { .. } => Ok(()),
        },
    }
}

async fn resolve_pair(
    state: &AppState,
    routing: Option<(String, String)>,
) -> Result<Option<(Uuid, String, String, String)>, String> {
    match routing {
        Some((site, gw)) => {
            let row: Option<(Uuid, String)> = sqlx::query_as(
                "SELECT p.id, p.name FROM gateway_pairs p JOIN sites s ON s.id=p.site_id WHERE s.slug=$1 AND p.slug=$2",
            )
            .bind(&site)
            .bind(&gw)
            .fetch_optional(&state.pool)
            .await
            .map_err(|e| e.to_string())?;
            Ok(row.map(|(id, name)| (id, site, gw, name)))
        }
        None => db::resolve_legacy_pair(&state.pool)
            .await
            .map_err(|e| e.to_string()),
    }
}

async fn enqueue_point(state: &AppState, point: &MappedPoint) -> Result<(), String> {
    let active: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM influx_profiles WHERE is_active LIMIT 1")
            .fetch_optional(&state.pool)
            .await
            .map_err(|e| e.to_string())?;
    let Some(profile_id) = active else {
        return Err("tidak ada profil InfluxDB aktif; titik data tidak dapat dibuffer".into());
    };
    let occurred =
        DateTime::<Utc>::from_timestamp(point.occurred_at_secs, 0).unwrap_or_else(Utc::now);
    sqlx::query(
        "INSERT INTO telemetry_outbox(profile_id, kind, measurement, line, occurred_at) VALUES ($1,$2,$3,$4,$5)",
    )
    .bind(profile_id)
    .bind(point.kind.as_str())
    .bind(point.measurement)
    .bind(&point.line)
    .bind(occurred)
    .execute(&state.pool)
    .await
    .map_err(|e| e.to_string())?;
    state.outbox_notify.notify_one();
    Ok(())
}

fn parse_json(payload: &[u8]) -> Result<Value, String> {
    let v: Value = serde_json::from_slice(payload).map_err(|e| format!("JSON tidak valid: {e}"))?;
    if !v.is_object() {
        return Err("payload harus berupa objek JSON".into());
    }
    Ok(v)
}

fn gateway_epoch(v: &Value) -> Option<i64> {
    v.get("gateway_ts").and_then(|x| {
        x.as_i64()
            .or_else(|| x.as_str().and_then(|s| s.parse().ok()))
    })
}

fn string_or_uuid(v: &Value, key: &str) -> Option<String> {
    match v.get(key) {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    }
}

async fn panel_dual_write_enabled(state: &AppState) -> bool {
    match db::setting_str(&state.pool, "panel_dual_write").await {
        Ok(Some(v)) => v != "false",
        _ => true,
    }
}

async fn handle_telemetry(
    state: &AppState,
    payload: &[u8],
    routing: Option<(String, String)>,
    _unused: Option<()>,
) -> Result<(), String> {
    let v = parse_json(payload)?;
    let now = Utc::now().timestamp();
    let epoch = gateway_epoch(&v);
    let node_mac = string_or_uuid(&v, "node_mac");
    let node_id_payload = string_or_uuid(&v, "node_id");

    let pair = resolve_pair(state, routing.clone()).await?;
    let pair_id = pair.as_ref().map(|p| p.0);
    let (site_slug, gateway_slug) = match &pair {
        Some((_, site, gateway, _)) => (site.clone(), gateway.clone()),
        None => match &routing {
            Some((site, gateway)) => (site.clone(), gateway.clone()),
            None => (
                state.cfg.legacy_site.clone(),
                state.cfg.legacy_gateway.clone(),
            ),
        },
    };

    // Resolve the physical panel row by MAC first, then logical node_id. This
    // becomes the Influx `panel` tag used by every multi-panel dashboard query.
    let matched_panel: Option<(Uuid, String, String, Value)> = if let Some(pid) = pair_id {
        sqlx::query_as(
            "SELECT id, node_id, name, state FROM nodes
             WHERE pair_id=$1 AND kind='node-panel' AND archived_at IS NULL
               AND (($2::text IS NOT NULL AND lower(mac)=lower($2))
                    OR ($3::text IS NOT NULL AND node_id=$3))
             ORDER BY CASE WHEN $2::text IS NOT NULL AND lower(mac)=lower($2) THEN 0 ELSE 1 END,
                      created_at ASC
             LIMIT 1",
        )
        .bind(pid)
        .bind(&node_mac)
        .bind(&node_id_payload)
        .fetch_optional(&state.pool)
        .await
        .map_err(|e| e.to_string())?
    } else {
        None
    };

    let panel_key = if let Some((_, node_id, _, _)) = &matched_panel {
        node_id.clone()
    } else if let Some(id) = node_id_payload.clone() {
        // Unknown/unregistered MAC but the sender declared a logical identity.
        id
    } else if let Some(mac) = node_mac.clone() {
        mac.to_ascii_uppercase()
    } else if let Some(pid) = pair_id {
        // Legacy payloads have no identity: only the single legacy panel node is
        // eligible. Never fall back to "all panels" when several exist.
        let legacy_panel: Option<String> = sqlx::query_scalar(
            "SELECT node_id FROM nodes WHERE pair_id=$1 AND kind='node-panel' AND archived_at IS NULL
             ORDER BY (node_id='PANEL-01') DESC, created_at ASC LIMIT 1",
        )
        .bind(pid)
        .fetch_optional(&state.pool)
        .await
        .map_err(|e| e.to_string())?;
        legacy_panel.unwrap_or_else(|| "PANEL-01".to_string())
    } else {
        "PANEL-01".to_string()
    };

    // Multi-panel measurement with stable tags; dashboard formulas are unchanged.
    let mapped_v2 = map_panel_v2_payload(&v, now, epoch, &site_slug, &gateway_slug, &panel_key)
        .map_err(|e| e.to_string())?;
    enqueue_point(state, &mapped_v2).await?;

    // Safe transition: dual-write the legacy untagged measurement by default.
    if panel_dual_write_enabled(state).await {
        let mapped_legacy = map_panel_payload(&v, now, epoch).map_err(|e| e.to_string())?;
        enqueue_point(state, &mapped_legacy).await?;
    }

    if let Some(pid) = pair_id {
        sqlx::query("UPDATE gateways SET last_seen_at=now(), online=TRUE WHERE pair_id=$1 AND role='uplink'")
            .bind(pid)
            .execute(&state.pool)
            .await
            .map_err(|e| e.to_string())?;
        if let Some((row_id, _, _, _)) = &matched_panel {
            sqlx::query("UPDATE nodes SET last_seen_at=now(), online=TRUE WHERE id=$1")
                .bind(row_id)
                .execute(&state.pool)
                .await
                .map_err(|e| e.to_string())?;
        } else if let Some(nid) = &node_id_payload {
            sqlx::query("UPDATE nodes SET last_seen_at=now(), online=TRUE WHERE pair_id=$1 AND kind='node-panel' AND node_id=$2")
                .bind(pid)
                .bind(nid)
                .execute(&state.pool)
                .await
                .map_err(|e| e.to_string())?;
        } else {
            // Legacy source with no identity: mark only the legacy panel node.
            sqlx::query(
                "UPDATE nodes SET last_seen_at=now(), online=TRUE
                 WHERE id = (SELECT id FROM nodes WHERE pair_id=$1 AND kind='node-panel' AND archived_at IS NULL
                             ORDER BY (node_id='PANEL-01') DESC, created_at ASC LIMIT 1)",
            )
            .bind(pid)
            .execute(&state.pool)
            .await
            .map_err(|e| e.to_string())?;
        }
        if let Some((row_id, node_id, node_name, old_state)) = &matched_panel {
            let old_failure = old_state.get("power_failure").and_then(Value::as_bool);
            let power_failure = telegram::is_power_failure(&v);
            if old_failure != Some(power_failure) {
                let now = Utc::now();
                let mut patch = json!({"power_failure": power_failure});
                let mut duration: Option<i64> = None;
                if power_failure {
                    patch["power_outage_since"] = json!(now.timestamp());
                    patch["power_outage_reason"] = json!("panel_voltage_missing_or_below_5v");
                } else {
                    if old_failure == Some(true) {
                        duration = old_state
                            .get("power_outage_since")
                            .and_then(Value::as_i64)
                            .map(|since| (now.timestamp() - since).max(0));
                        if let Some(d) = duration {
                            patch["last_outage_seconds"] = json!(d);
                        }
                    }
                    patch["power_outage_since"] = Value::Null;
                }
                sqlx::query("UPDATE nodes SET state = state || $2::jsonb WHERE id=$1")
                    .bind(row_id)
                    .bind(patch)
                    .execute(&state.pool)
                    .await
                    .map_err(|e| e.to_string())?;
                if power_failure || old_failure == Some(true) {
                    let summary = telegram::power_failure_summary(&v);
                    let st = AppState::clone(state);
                    let site_c = site_slug.clone();
                    let gw_c = gateway_slug.clone();
                    let node_id_c = node_id.clone();
                    let node_name_c = node_name.clone();
                    let restored = !power_failure;
                    tokio::spawn(async move {
                        if restored {
                            telegram::notify_power_restore(
                                &st,
                                &site_c,
                                &gw_c,
                                &node_id_c,
                                &node_name_c,
                                &summary,
                                duration,
                                Utc::now(),
                            )
                            .await;
                        } else {
                            telegram::notify_power_failure(
                                &st,
                                &site_c,
                                &gw_c,
                                &node_id_c,
                                &node_name_c,
                                &summary,
                                Utc::now(),
                            )
                            .await;
                        }
                    });
                }
            }
        }
    }
    Ok(())
}

async fn handle_alert(
    state: &AppState,
    payload: &[u8],
    routing: Option<(String, String)>,
    _unused: Option<()>,
) -> Result<(), String> {
    let v = parse_json(payload)?;
    let mapped = map_alert_payload(&v, Utc::now().timestamp(), gateway_epoch(&v))
        .map_err(|e| e.to_string())?;
    enqueue_point(state, &mapped).await?;

    if let Some((pair_id, site_slug, gateway_slug, _)) = resolve_pair(state, routing).await? {
        let node_id = string_or_uuid(&v, "node_id").or_else(|| string_or_uuid(&v, "node"));
        let battery = v.get("battery_percent").and_then(Value::as_f64);
        let power_status_opt = if mapped.line.contains("power_status=1i") {
            Some(1i64)
        } else if mapped.line.contains("power_status=0i") {
            Some(0i64)
        } else {
            None
        };
        let power_status = power_status_opt == Some(1);
        sqlx::query("UPDATE gateways SET last_seen_at=now(), online=TRUE WHERE pair_id=$1 AND role='uplink'")
            .bind(pair_id)
            .execute(&state.pool)
            .await
            .map_err(|e| e.to_string())?;
        if let Some(node_id) = node_id {
            let existing: Option<(String, Value)> = sqlx::query_as(
                "SELECT name, state FROM nodes WHERE pair_id=$1 AND node_id=$2 LIMIT 1",
            )
            .bind(pair_id)
            .bind(&node_id)
            .fetch_optional(&state.pool)
            .await
            .map_err(|e| e.to_string())?;
            let old_status = existing
                .as_ref()
                .and_then(|(_, st)| st.get("power_status"))
                .and_then(Value::as_i64);
            let node_name = existing
                .as_ref()
                .map(|(name, _)| name.clone())
                .unwrap_or_else(|| node_id.clone());
            let now = Utc::now();
            let new_status = power_status_opt.unwrap_or(0);
            let outage_edge = old_status != Some(0) && new_status == 0;
            let restore_edge = old_status == Some(0) && new_status == 1;
            let mut state_patch = json!({
                "power_status": if power_status {1} else {0},
                "last_alert_status": v.get("status")
            });
            let mut outage_duration: Option<i64> = None;
            if outage_edge {
                state_patch["outage_since"] = json!(now.timestamp());
            }
            if restore_edge {
                outage_duration = existing
                    .as_ref()
                    .and_then(|(_, st)| st.get("outage_since"))
                    .and_then(Value::as_i64)
                    .map(|since| (now.timestamp() - since).max(0));
                state_patch["outage_since"] = Value::Null;
                if let Some(d) = outage_duration {
                    state_patch["last_outage_seconds"] = json!(d);
                }
            }
            let result = sqlx::query(
                "UPDATE nodes SET last_seen_at=now(), online=TRUE,
                    battery_percent=COALESCE($3, battery_percent),
                    state = state || $4::jsonb
                 WHERE pair_id=$1 AND node_id=$2",
            )
            .bind(pair_id)
            .bind(&node_id)
            .bind(battery)
            .bind(state_patch)
            .execute(&state.pool)
            .await
            .map_err(|e| e.to_string())?;
            if result.rows_affected() == 0 {
                tracing::info!(%node_id, "alert received from unregistered node; stored in InfluxDB only");
            } else {
                // An alert wake is a rare chance to reach a sleeping battery node:
                // if a queued OTA job targets it, release the dispatch delay now.
                let released = sqlx::query(
                    "UPDATE ota_jobs SET last_dispatched_at = NULL
                     WHERE state = 'queued' AND target_kind = 'node-alert'
                       AND target_id = (SELECT id FROM nodes WHERE pair_id=$1 AND node_id=$2 LIMIT 1)",
                )
                .bind(pair_id)
                .bind(&node_id)
                .execute(&state.pool)
                .await
                .map(|r| r.rows_affected())
                .unwrap_or(0);
                if released > 0 {
                    tracing::info!(%node_id, "queued OTA released on alert-node wake");
                    state.notify_command_worker().await;
                }
                if outage_edge || restore_edge {
                    let st = AppState::clone(state);
                    let site_c = site_slug.clone();
                    let gateway_c = gateway_slug.clone();
                    let node_id_c = node_id.clone();
                    let node_name_c = node_name.clone();
                    let restored = restore_edge;
                    let duration = outage_duration;
                    tokio::spawn(async move {
                        telegram::notify_outage(
                            &st,
                            &site_c,
                            &gateway_c,
                            &node_id_c,
                            &node_name_c,
                            battery,
                            restored,
                            duration,
                            Utc::now(),
                        )
                        .await;
                    });
                }
            }
        }
    }
    Ok(())
}

async fn handle_status(
    state: &AppState,
    payload: &[u8],
    site: &str,
    gateway: &str,
) -> Result<(), String> {
    let v = parse_json(payload)?;
    let msg: StatusMessage =
        serde_json::from_value(v).map_err(|e| format!("status tidak valid: {e}"))?;
    let pair = resolve_pair(state, Some((site.to_string(), gateway.to_string())))
        .await?
        .ok_or_else(|| format!("gateway pair {site}/{gateway} tidak terdaftar"))?;
    let (pair_id, _, _, _) = pair;
    let now = Utc::now();

    let uplink_online = msg.online.unwrap_or(true);
    if !uplink_online {
        sqlx::query("UPDATE gateways SET online=FALSE, state=state || $2::jsonb WHERE pair_id=$1 AND role='uplink'")
            .bind(pair_id)
            .bind(json!({"offline_reason": msg.reason, "reported_at": now}))
            .execute(&state.pool)
            .await
            .map_err(|e| e.to_string())?;
        sqlx::query("UPDATE gateways SET online=FALSE WHERE pair_id=$1 AND role='radio'")
            .bind(pair_id)
            .execute(&state.pool)
            .await
            .map_err(|e| e.to_string())?;
        return Ok(());
    }

    let mut extra = serde_json::Map::new();
    for (k, v) in &msg.extra {
        extra.insert(k.clone(), v.clone());
    }
    extra.insert("reported_at".into(), json!(now));
    sqlx::query(
        "UPDATE gateways SET last_seen_at=now(), online=TRUE,
            firmware_version=COALESCE($2, firmware_version),
            version_code=COALESCE($3, version_code),
            config_revision=COALESCE($4, config_revision),
            hardware_model=COALESCE($5, hardware_model),
            state = state || $6::jsonb
         WHERE pair_id=$1 AND role='uplink'",
    )
    .bind(pair_id)
    .bind(&msg.firmware_version)
    .bind(msg.version_code)
    .bind(msg.config_revision)
    .bind(&msg.hardware_model)
    .bind(Value::Object(extra))
    .execute(&state.pool)
    .await
    .map_err(|e| e.to_string())?;

    if let Some(radio) = &msg.radio {
        let mut rex = serde_json::Map::new();
        for (k, v) in &radio.extra {
            rex.insert(k.clone(), v.clone());
        }
        rex.insert("reported_at".into(), json!(now));
        sqlx::query(
            "UPDATE gateways SET last_seen_at=now(), online=COALESCE($2, online),
                firmware_version=COALESCE($3, firmware_version),
                version_code=COALESCE($4, version_code),
                config_revision=COALESCE($5, config_revision),
                mac=COALESCE($6, mac),
                state = state || $7::jsonb
             WHERE pair_id=$1 AND role='radio'",
        )
        .bind(pair_id)
        .bind(radio.online)
        .bind(&radio.firmware_version)
        .bind(radio.version_code)
        .bind(radio.config_revision)
        .bind(&radio.mac)
        .bind(Value::Object(rex))
        .execute(&state.pool)
        .await
        .map_err(|e| e.to_string())?;
    }

    for node in &msg.nodes {
        update_node_status(state, pair_id, node, now).await?;
    }
    Ok(())
}

async fn update_node_status(
    state: &AppState,
    pair_id: Uuid,
    node: &NodeStatusPart,
    now: DateTime<Utc>,
) -> Result<(), String> {
    if node.node_id.trim().is_empty() {
        return Ok(());
    }
    let mut nex = serde_json::Map::new();
    for (k, v) in &node.extra {
        // Power outage state comes from alert_data (handle_alert), never from
        // periodic gateway/node status heartbeats, so an outage cannot be
        // overwritten by a stale status or trigger a false restoration.
        if k == "power_status" || k == "last_alert_status" {
            continue;
        }
        nex.insert(k.clone(), v.clone());
    }
    nex.insert("reported_at".into(), json!(now));
    let kind = node
        .kind
        .clone()
        .filter(|k| k == "node-panel" || k == "node-alert");
    let result = sqlx::query(
        "UPDATE nodes SET last_seen_at = CASE WHEN COALESCE($4, online) THEN now() ELSE last_seen_at END,
            online=COALESCE($4, online),
            firmware_version=COALESCE($5, firmware_version),
            version_code=COALESCE($6, version_code),
            config_revision=COALESCE($7, config_revision),
            battery_percent=COALESCE($8, battery_percent),
            mac=COALESCE(mac, $9),
            state = state || $10::jsonb
         WHERE pair_id=$1 AND node_id=$2 AND ($3::text IS NULL OR kind=$3)",
    )
    .bind(pair_id)
    .bind(&node.node_id)
    .bind(&kind)
    .bind(node.online)
    .bind(&node.firmware_version)
    .bind(node.version_code)
    .bind(node.config_revision)
    .bind(node.battery_percent)
    .bind(&node.mac)
    .bind(Value::Object(nex))
    .execute(&state.pool)
    .await
    .map_err(|e| e.to_string())?;
    if result.rows_affected() == 0 {
        tracing::debug!(node_id = %node.node_id, "status for unregistered node ignored");
    }
    Ok(())
}

async fn handle_config_ack(
    state: &AppState,
    payload: &[u8],
    site: &str,
    gateway: &str,
) -> Result<(), String> {
    if resolve_pair(state, Some((site.to_string(), gateway.to_string())))
        .await?
        .is_none()
    {
        return Err("config ack untuk gateway pair tidak terdaftar".into());
    }
    let msg: ConfigAckMessage =
        serde_json::from_slice(payload).map_err(|e| format!("config ack tidak valid: {e}"))?;
    configs::apply_ack(state, msg)
        .await
        .map_err(|e| e.to_string())
}

async fn handle_ota_progress(
    state: &AppState,
    payload: &[u8],
    site: &str,
    gateway: &str,
) -> Result<(), String> {
    if resolve_pair(state, Some((site.to_string(), gateway.to_string())))
        .await?
        .is_none()
    {
        return Err("OTA progress untuk gateway pair tidak terdaftar".into());
    }
    let msg: OtaProgressMessage =
        serde_json::from_slice(payload).map_err(|e| format!("OTA progress tidak valid: {e}"))?;
    ota::apply_progress(state, msg)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

async fn handle_event(
    state: &AppState,
    payload: &[u8],
    site: &str,
    gateway: &str,
) -> Result<(), String> {
    let v = parse_json(payload)?;
    let pair = resolve_pair(state, Some((site.to_string(), gateway.to_string()))).await?;
    let pair_id = pair.as_ref().map(|p| p.0);
    let entity_id = pair_id.map(|p| p.to_string()).unwrap_or_default();
    // Firmware can emit an `ota_awake` event when a battery node wakes. Release
    // queued OTA jobs immediately so they can catch that wake window.
    if v.get("type").and_then(Value::as_str) == Some("ota_awake") {
        if let (Some(pid), Some(node_id)) = (pair_id, v.get("node_id").and_then(Value::as_str)) {
            let released = sqlx::query(
                "UPDATE ota_jobs SET last_dispatched_at = NULL
                 WHERE state = 'queued' AND target_kind = 'node-alert'
                   AND target_id = (SELECT id FROM nodes WHERE pair_id=$1 AND node_id=$2 LIMIT 1)",
            )
            .bind(pid)
            .bind(node_id)
            .execute(&state.pool)
            .await
            .map(|r| r.rows_affected())
            .unwrap_or(0);
            if released > 0 {
                state.notify_command_worker().await;
            }
        }
    }
    db::insert_audit_system(&state.pool, "device.event", "gateway_pair", &entity_id, v).await;
    Ok(())
}

fn _timestamp(secs: i64) -> Option<DateTime<Utc>> {
    DateTime::<Utc>::from_timestamp(secs, 0)
}

#[allow(dead_code)]
fn _flux_value_used(_: FluxPoint) {}

/// Presence cleanup: mark gateways/nodes offline after their expected silence
/// window, using applied node configs where available. Panel telemetry timeouts
/// also count as a panel-side blackout (`power_failure=true`) so the outage is
/// alerted with a start timestamp and can be closed with a duration when data
/// returns.
pub async fn presence_loop(state: AppState) {
    loop {
        if let Err(e) = presence_tick(&state).await {
            tracing::debug!(error = %e, "presence tick error");
        }
        tokio::time::sleep(std::time::Duration::from_secs(15)).await;
    }
}

pub async fn presence_tick(state: &AppState) -> anyhow::Result<()> {
    let pool = &state.pool;
    sqlx::query(
        "UPDATE gateways g SET online=FALSE, state=state || '{\"offline_reason\":\"status_timeout\"}'::jsonb
         FROM (
            SELECT g2.id, g2.pair_id, g2.online, g2.last_seen_at,
                   (SELECT u2.online FROM gateways u2 WHERE u2.pair_id=g2.pair_id AND u2.role='uplink') AS uplink_online,
                   (SELECT u2.last_seen_at FROM gateways u2 WHERE u2.pair_id=g2.pair_id AND u2.role='uplink') AS uplink_seen
            FROM gateways g2
         ) s
         WHERE g.id = s.id AND g.online = TRUE AND (
            (g.role='uplink' AND (g.last_seen_at IS NULL OR g.last_seen_at < now() - interval '90 seconds'))
            OR (g.role='radio' AND (s.uplink_online IS NOT TRUE OR s.uplink_seen IS NULL OR s.uplink_seen < now() - interval '90 seconds'))
         )",
    )
    .execute(pool)
    .await?;

    // Nodes: compute per-node timeout from latest applied config.
    type PresenceNodeRow = (
        Uuid,
        String,
        Option<DateTime<Utc>>,
        bool,
        Option<Value>,
        String,
        String,
        Value,
        String,
        String,
    );
    let nodes: Vec<PresenceNodeRow> = sqlx::query_as(
        "SELECT n.id, n.kind, n.last_seen_at, n.online,
                (SELECT dc.config FROM device_configs dc
                 WHERE dc.target_id=n.id AND dc.status='applied'
                 ORDER BY dc.revision DESC LIMIT 1) AS config,
                n.node_id, n.name, n.state, s.slug, p.slug
         FROM nodes n
         JOIN gateway_pairs p ON p.id=n.pair_id
         JOIN sites s ON s.id=p.site_id
         WHERE n.archived_at IS NULL AND n.online = TRUE",
    )
    .fetch_all(pool)
    .await?;
    let now = Utc::now();
    for (id, kind, last_seen, online, config, node_id, name, node_state, site, gateway) in nodes {
        if !online {
            continue;
        }
        let timeout_secs: i64 = if kind == "node-panel" {
            let cadence = config
                .as_ref()
                .and_then(|c| c.get("cadence_secs"))
                .and_then(Value::as_i64)
                .unwrap_or(5);
            (cadence * 3).max(20)
        } else {
            let wake = config
                .as_ref()
                .and_then(|c| c.get("backup_wake_secs"))
                .and_then(Value::as_i64)
                .unwrap_or(300);
            wake * 2 + 90
        };
        let stale = last_seen
            .map(|t| (now - t).num_seconds() > timeout_secs)
            .unwrap_or(true);
        if !stale {
            continue;
        }
        if kind == "node-panel" {
            let old_failure = node_state.get("power_failure").and_then(Value::as_bool);
            let notify_failure = old_failure != Some(true);
            let mut patch = json!({"offline_reason": "presence_timeout"});
            if notify_failure {
                patch["power_failure"] = json!(true);
                patch["power_outage_since"] = json!(now.timestamp());
                patch["power_outage_reason"] = json!("telemetry_timeout");
            }
            sqlx::query("UPDATE nodes SET online=FALSE, state = state || $2::jsonb WHERE id=$1")
                .bind(id)
                .bind(patch)
                .execute(pool)
                .await?;
            if notify_failure {
                let st = AppState::clone(state);
                let summary = format!(
                    "Data telemetri/tegangan tidak terkirim (timeout presence > {timeout_secs} dtk)\nTegangan: data tegangan tidak terkirim"
                );
                tokio::spawn(async move {
                    telegram::notify_power_failure(
                        &st,
                        &site,
                        &gateway,
                        &node_id,
                        &name,
                        &summary,
                        Utc::now(),
                    )
                    .await;
                });
            }
        } else {
            sqlx::query(
                "UPDATE nodes SET online=FALSE, state=state || '{\"offline_reason\":\"presence_timeout\"}'::jsonb WHERE id=$1",
            )
            .bind(id)
            .execute(pool)
            .await?;
        }
    }
    Ok(())
}

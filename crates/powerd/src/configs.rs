use crate::crypto::random_hex;
use crate::db;
use crate::models::{ConfigAckMessage, DeviceConfigRow};
use crate::state::AppState;
use anyhow::anyhow;
use power_core::config::{validate_device_config, DeviceKind};
use power_core::topic::cmd_config_topic;
use rumqttc::QoS;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

const SECRET_CONFIG_KEYS: [&str; 2] = ["mqtt_password", "wifi_password"];

/// Encrypt secret-valued config keys before persisting. Stored JSON contains
/// `__enc_<key>` ciphertext instead of plaintext; dispatch decrypts in memory.
pub fn seal_config(state: &AppState, config: &Value) -> anyhow::Result<Value> {
    let mut obj = config
        .as_object()
        .cloned()
        .ok_or_else(|| anyhow!("config must be an object"))?;
    for key in SECRET_CONFIG_KEYS {
        if let Some(Value::String(secret)) = obj.remove(key) {
            if !secret.is_empty() {
                obj.insert(
                    format!("__enc_{key}"),
                    Value::String(state.keys.encrypt_secret(&secret)?),
                );
            }
        }
    }
    Ok(Value::Object(obj))
}

/// Decrypt secrets for delivery to the device. Never expose the result in UI/API.
pub fn open_config(state: &AppState, stored: &Value) -> anyhow::Result<Value> {
    let mut obj = stored
        .as_object()
        .cloned()
        .ok_or_else(|| anyhow!("config must be an object"))?;
    for key in SECRET_CONFIG_KEYS {
        if let Some(Value::String(enc)) = obj.remove(&format!("__enc_{key}")) {
            if !enc.is_empty() {
                obj.insert(
                    key.to_string(),
                    Value::String(state.keys.decrypt_secret(Some(&enc))?),
                );
            }
        }
    }
    Ok(Value::Object(obj))
}

/// Strip any secret fields for display in history/UI.
pub fn redact_config(stored: &Value) -> Value {
    let mut out = serde_json::Map::new();
    if let Some(obj) = stored.as_object() {
        for (k, v) in obj {
            if k.starts_with("__enc_") || k.ends_with("password") {
                out.insert(k.clone(), Value::String("••••••••".into()));
            } else {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    Value::Object(out)
}

#[derive(Debug, Clone)]
pub struct NewAssignment {
    pub pair_id: Uuid,
    pub kind: DeviceKind,
    pub target_id: Uuid,
    pub config: Value,
    pub note: String,
    pub created_by: Option<Uuid>,
}

pub async fn create_assignment(state: &AppState, input: NewAssignment) -> anyhow::Result<Uuid> {
    validate_device_config(input.kind, &input.config).map_err(|issues| {
        anyhow!(issues
            .iter()
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join("; "))
    })?;

    // Verify target exists under this pair and matches kind.
    let target_name: Option<String> = match input.kind {
        DeviceKind::GatewayUplink => {
            sqlx::query_scalar(
                "SELECT name FROM gateways WHERE id=$1 AND pair_id=$2 AND role='uplink'",
            )
            .bind(input.target_id)
            .bind(input.pair_id)
            .fetch_optional(&state.pool)
            .await?
        }
        DeviceKind::GatewayRadio => {
            sqlx::query_scalar(
                "SELECT name FROM gateways WHERE id=$1 AND pair_id=$2 AND role='radio'",
            )
            .bind(input.target_id)
            .bind(input.pair_id)
            .fetch_optional(&state.pool)
            .await?
        }
        DeviceKind::NodePanel | DeviceKind::NodeAlert => sqlx::query_scalar(
            "SELECT name FROM nodes WHERE id=$1 AND pair_id=$2 AND kind=$3 AND archived_at IS NULL",
        )
        .bind(input.target_id)
        .bind(input.pair_id)
        .bind(input.kind.as_str())
        .fetch_optional(&state.pool)
        .await?,
    };
    let Some(target_name) = target_name else {
        anyhow::bail!("target tidak ditemukan atau jenis target tidak sesuai");
    };

    let busy: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM ota_jobs WHERE pair_id=$1 AND state NOT IN ('healthy','rolled_back','failed','canceled','expired')",
    )
    .bind(input.pair_id)
    .fetch_one(&state.pool)
    .await?;
    if busy > 0 {
        anyhow::bail!(
            "tidak dapat mengirim konfigurasi saat ada job OTA aktif pada gateway pair ini"
        );
    }

    let max_rev: i32 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(revision), 0) FROM device_configs WHERE target_kind=$1 AND target_id=$2",
    )
    .bind(input.kind.as_str())
    .bind(input.target_id)
    .fetch_one(&state.pool)
    .await?;
    let revision = max_rev + 1;
    let id = uuid::Uuid::new_v4();
    let nonce = random_hex(8);
    let sealed = seal_config(state, &input.config)?;
    sqlx::query(
        "INSERT INTO device_configs(id, pair_id, target_kind, target_id, target_name, revision, config, status, nonce, note, created_by)
         VALUES ($1,$2,$3,$4,$5,$6,$7,'pending',$8,$9,$10)",
    )
    .bind(id)
    .bind(input.pair_id)
    .bind(input.kind.as_str())
    .bind(input.target_id)
    .bind(&target_name)
    .bind(revision)
    .bind(&sealed)
    .bind(&nonce)
    .bind(&input.note)
    .bind(input.created_by)
    .execute(&state.pool)
    .await?;
    state.notify_command_worker().await;
    Ok(id)
}

pub async fn dispatch_assignment(state: &AppState, row: &DeviceConfigRow) -> anyhow::Result<()> {
    let pair: Option<(String, String)> = sqlx::query_as(
        "SELECT s.slug, p.slug FROM gateway_pairs p JOIN sites s ON s.id = p.site_id WHERE p.id=$1",
    )
    .bind(row.pair_id)
    .fetch_optional(&state.pool)
    .await?;
    let Some((site_slug, gateway_slug)) = pair else {
        return Ok(());
    };
    let plain_config = open_config(state, &row.config)?;
    let (target_mac, node_id): (String, String) = if row.target_kind.starts_with("node-") {
        let found: Option<(Option<String>, String)> =
            sqlx::query_as("SELECT mac, node_id FROM nodes WHERE id=$1")
                .bind(row.target_id)
                .fetch_optional(&state.pool)
                .await?;
        found
            .map(|(m, n)| (m.unwrap_or_default(), n))
            .unwrap_or_default()
    } else {
        (String::new(), String::new())
    };
    let payload = json!({
        "assignment_id": row.id,
        "target_kind": row.target_kind,
        "target_id": row.target_id,
        "target_name": row.target_name,
        "target_mac": target_mac,
        "node_id": node_id,
        "revision": row.revision,
        "nonce": row.nonce,
        "config": plain_config,
        "note": row.note,
    });
    let topic = cmd_config_topic(&site_slug, &gateway_slug);
    state
        .mqtt
        .publish(
            &topic,
            serde_json::to_vec(&payload)?,
            QoS::AtLeastOnce,
            false,
        )
        .await
        .map_err(|e| anyhow!(e))?;
    sqlx::query("UPDATE device_configs SET status='delivered', last_dispatched_at=now() WHERE id=$1 AND status IN ('pending','delivered')")
        .bind(row.id)
        .execute(&state.pool)
        .await?;
    tracing::info!(assignment_id = %row.id, topic = %topic, revision = row.revision, "config assignment dispatched");
    Ok(())
}

pub async fn dispatcher_loop(state: AppState) {
    loop {
        if let Err(e) = dispatch_due_assignments(&state).await {
            tracing::debug!(error = %e, "config dispatcher waiting");
        }
        if let Err(e) = expire_stale_assignments(&state.pool).await {
            tracing::warn!(error = %e, "config expiry error");
        }
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            state.command_notify.notified(),
        )
        .await;
    }
}

pub async fn dispatch_due_assignments(state: &AppState) -> anyhow::Result<()> {
    let rows = sqlx::query_as::<_, DeviceConfigRow>(
        "SELECT * FROM device_configs
         WHERE status IN ('pending','delivered')
           AND (last_dispatched_at IS NULL OR last_dispatched_at < now() - interval '20 seconds')
         ORDER BY created_at ASC LIMIT 20",
    )
    .fetch_all(&state.pool)
    .await?;
    for row in rows {
        // Skip while an OTA is active on the pair; it will be picked up after the OTA ends.
        let busy: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM ota_jobs WHERE pair_id=$1 AND state NOT IN ('healthy','rolled_back','failed','canceled','expired')",
        )
        .bind(row.pair_id)
        .fetch_one(&state.pool)
        .await?;
        if busy > 0 {
            continue;
        }
        if dispatch_assignment(state, &row).await.is_err() {
            return Ok(());
        }
    }
    Ok(())
}

pub async fn expire_stale_assignments(pool: &PgPool) -> anyhow::Result<()> {
    let rows: Vec<(Uuid,)> = sqlx::query_as(
        "UPDATE device_configs SET status='expired', status_reason='expired_after_24h', finished_at=now()
         WHERE status IN ('pending','delivered') AND created_at < now() - interval '24 hours' RETURNING id",
    )
    .fetch_all(pool)
    .await?;
    for (id,) in rows {
        let _ = sqlx::query("INSERT INTO audit_log(actor_email, action, entity_type, entity_id, detail) VALUES ('system','config.expired','device_config',$1,$2)")
            .bind(id.to_string())
            .bind(json!({"reason": "no acknowledgement within 24h"}))
            .execute(pool)
            .await;
    }
    Ok(())
}

pub async fn apply_ack(state: &AppState, msg: ConfigAckMessage) -> anyhow::Result<()> {
    let Some(row) =
        sqlx::query_as::<_, DeviceConfigRow>("SELECT * FROM device_configs WHERE id=$1")
            .bind(msg.assignment_id)
            .fetch_optional(&state.pool)
            .await?
    else {
        anyhow::bail!("assignment {} tidak ditemukan", msg.assignment_id);
    };
    if row.status == "expired" {
        return Ok(());
    }
    if msg.revision != row.revision {
        anyhow::bail!(
            "revision ACK {} tidak cocok dengan assignment {}",
            msg.revision,
            row.revision
        );
    }
    if let Some(n) = &msg.nonce {
        if !n.is_empty() && n != &row.nonce {
            anyhow::bail!("nonce ACK tidak cocok");
        }
    }
    let new_status = match msg.status.as_str() {
        "delivered" | "accepted" => "delivered",
        "applied" => "applied",
        "rejected" => "rejected",
        "rolled_back" => "rolled_back",
        other => anyhow::bail!("status ACK tidak dikenal: {other}"),
    };
    let terminal = matches!(new_status, "applied" | "rejected" | "rolled_back");
    // Terminal states cannot be overwritten by a late "delivered".
    if matches!(row.status.as_str(), "applied" | "rejected" | "rolled_back")
        && new_status == "delivered"
    {
        return Ok(());
    }
    sqlx::query(
        "UPDATE device_configs SET status=$2, status_reason=$3, finished_at=CASE WHEN $4 THEN now() ELSE finished_at END WHERE id=$1",
    )
    .bind(row.id)
    .bind(new_status)
    .bind(&msg.reason)
    .bind(terminal)
    .execute(&state.pool)
    .await?;
    if new_status == "applied" {
        match row.target_kind.as_str() {
            "gateway-uplink" | "gateway-radio" => {
                sqlx::query("UPDATE gateways SET config_revision=$2, last_seen_at=now(), online=TRUE WHERE id=$1")
                    .bind(row.target_id)
                    .bind(row.revision)
                    .execute(&state.pool)
                    .await?;
            }
            _ => {
                sqlx::query("UPDATE nodes SET config_revision=$2, last_seen_at=now(), online=TRUE WHERE id=$1")
                    .bind(row.target_id)
                    .bind(row.revision)
                    .execute(&state.pool)
                    .await?;
            }
        }
    }
    db::insert_audit_system(
        &state.pool,
        &format!("config.{new_status}"),
        "device_config",
        &row.id.to_string(),
        json!({"target_kind": row.target_kind, "target_name": row.target_name, "revision": row.revision, "reason": msg.reason}),
    )
    .await;
    Ok(())
}

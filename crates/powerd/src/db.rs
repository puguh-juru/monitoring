use crate::config::AppConfig;
use crate::crypto::{hash_password, random_uuid, KeyRing};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

#[allow(clippy::too_many_arguments)]
pub async fn audit(
    pool: &PgPool,
    actor_id: Option<Uuid>,
    actor_email: &str,
    action: &str,
    entity_type: &str,
    entity_id: &str,
    detail: Value,
    ip: Option<&str>,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO audit_log(actor_user_id, actor_email, action, entity_type, entity_id, detail, ip)
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(actor_id)
    .bind(actor_email)
    .bind(action)
    .bind(entity_type)
    .bind(entity_id)
    .bind(detail)
    .bind(ip)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn get_setting(pool: &PgPool, key: &str) -> anyhow::Result<Option<Value>> {
    let row: Option<(Value,)> = sqlx::query_as("SELECT value FROM settings WHERE key = $1")
        .bind(key)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(|r| r.0))
}

pub async fn set_setting(pool: &PgPool, key: &str, value: Value) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO settings(key, value, updated_at) VALUES ($1, $2, now())
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = now()",
    )
    .bind(key)
    .bind(value)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn setting_str(pool: &PgPool, key: &str) -> anyhow::Result<Option<String>> {
    Ok(get_setting(pool, key)
        .await?
        .and_then(|v| v.as_str().map(str::to_string)))
}

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| default.to_string())
}

/// First-start bootstrap: admin user, initial profiles, demo inventory.
pub async fn bootstrap(pool: &PgPool, cfg: &AppConfig, keys: &KeyRing) -> anyhow::Result<()> {
    // Admin user
    let user_count: i64 = sqlx::query_scalar("SELECT count(*) FROM users")
        .fetch_one(pool)
        .await?;
    let mut admin_id: Option<Uuid> = None;
    if user_count == 0 {
        if cfg.admin_password.is_empty() {
            anyhow::bail!("ADMIN_PASSWORD is required for first-start bootstrap in production");
        }
        let id = random_uuid();
        let hash = hash_password(&cfg.admin_password)?;
        sqlx::query("INSERT INTO users(id, email, name, password_hash, role) VALUES ($1, $2, $3, $4, 'admin')")
            .bind(id)
            .bind(cfg.admin_email.to_lowercase())
            .bind(&cfg.admin_name)
            .bind(hash)
            .execute(pool)
            .await?;
        tracing::info!(email = %cfg.admin_email, "bootstrap admin user created");
        admin_id = Some(id);
    }

    // Initial profiles from environment are a development/bootstrap convenience
    // only. Production starts empty unless the operator explicitly supplies an
    // endpoint env var; all real settings are created in the UI.
    let env_mqtt_supplied = std::env::var("MQTT_HOST")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .is_some();
    let env_influx_supplied = std::env::var("INFLUXDB_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .is_some();
    let seed_env_profiles = !cfg.is_production() || env_mqtt_supplied || env_influx_supplied;

    // Initial MQTT profile from environment (never overwrites UI-managed profiles).
    let mqtt_count: i64 = sqlx::query_scalar("SELECT count(*) FROM mqtt_profiles")
        .fetch_one(pool)
        .await?;
    if seed_env_profiles && mqtt_count == 0 {
        let host = env_or("MQTT_HOST", "localhost");
        let port: i32 = env_or("MQTT_PORT", "1883").parse().unwrap_or(1883);
        let username = std::env::var("MQTT_USERNAME")
            .ok()
            .filter(|v| !v.is_empty());
        let password = std::env::var("MQTT_PASSWORD")
            .ok()
            .filter(|v| !v.is_empty());
        let pass_enc = match password {
            Some(p) => Some(keys.encrypt_secret(&p)?),
            None => None,
        };
        let id = random_uuid();
        sqlx::query(
            "INSERT INTO mqtt_profiles(id, name, host, port, tls, client_id, username, password_enc,
                 keepalive_secs, clean_session, legacy_topics, is_active, created_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 60, FALSE, TRUE, TRUE, $9)",
        )
        .bind(id)
        .bind(format!("Bootstrap ({host})"))
        .bind(&host)
        .bind(port)
        .bind(env_or("MQTT_TLS", "false") == "true")
        .bind(env_or("MQTT_CLIENT_ID", "powerd-backend"))
        .bind(&username)
        .bind(&pass_enc)
        .bind(admin_id)
        .execute(pool)
        .await?;
        tracing::info!(host = %host, port, "bootstrap MQTT profile created");
    }

    // Initial InfluxDB profile from environment.
    let influx_count: i64 = sqlx::query_scalar("SELECT count(*) FROM influx_profiles")
        .fetch_one(pool)
        .await?;
    if seed_env_profiles && influx_count == 0 {
        let url = env_or("INFLUXDB_URL", "http://localhost:8086");
        let token = env_or("INFLUXDB_TOKEN", "powerd-dev-token");
        let org = env_or("INFLUXDB_ORG", "powermeter-org");
        let bucket = env_or("INFLUXDB_BUCKET", "powermeter-bucket");
        let id = random_uuid();
        sqlx::query(
            "INSERT INTO influx_profiles(id, name, url, org, token_enc, bucket, timeout_ms, batch_size, is_active, created_by)
             VALUES ($1, $2, $3, $4, $5, $6, 10000, 200, TRUE, $7)",
        )
        .bind(id)
        .bind(format!("Bootstrap ({bucket})"))
        .bind(&url)
        .bind(&org)
        .bind(keys.encrypt_secret(&token)?)
        .bind(&bucket)
        .bind(admin_id)
        .execute(pool)
        .await?;
        tracing::info!(url = %url, org = %org, bucket = %bucket, "bootstrap InfluxDB profile created");
    }

    if cfg.seed_demo {
        seed_demo_inventory(pool, cfg, admin_id).await?;
    }
    Ok(())
}

async fn seed_demo_inventory(
    pool: &PgPool,
    cfg: &AppConfig,
    admin_id: Option<Uuid>,
) -> anyhow::Result<()> {
    let site_count: i64 = sqlx::query_scalar("SELECT count(*) FROM sites")
        .fetch_one(pool)
        .await?;
    if site_count > 0 {
        return Ok(());
    }
    let site_id = random_uuid();
    sqlx::query(
        "INSERT INTO sites(id, slug, name, capacity_kva, tariff) VALUES ($1, $2, $3, 100, 1444.7)",
    )
    .bind(site_id)
    .bind(&cfg.legacy_site)
    .bind("Gedung A & B")
    .execute(pool)
    .await?;
    let pair_id = random_uuid();
    sqlx::query("INSERT INTO gateway_pairs(id, site_id, slug, name, legacy_source, notes) VALUES ($1, $2, $3, $4, TRUE, $5)")
        .bind(pair_id)
        .bind(site_id)
        .bind(&cfg.legacy_gateway)
        .bind("Gateway Pair 01")
        .bind("Pasangan gateway contoh untuk pengujian lokal.")
        .execute(pool)
        .await?;
    let uplink_id = random_uuid();
    sqlx::query(
        "INSERT INTO gateways(id, pair_id, role, name, hardware_model, mac, firmware_version, version_code)
         VALUES ($1, $2, 'uplink', 'Gateway 2 · Uplink', 'esp32-eth01', '80:F3:DA:AC:F3:F1', '1.0.0', 10000),
                ($3, $2, 'radio', 'Gateway 1 · Radio', 'esp32', '80:F3:DA:AC:F3:F0', '1.0.0', 10000)",
    )
    .bind(uplink_id)
    .bind(pair_id)
    .bind(random_uuid())
    .execute(pool)
    .await?;
    // Demo fleet: 11 panel meters (prepared for the 10 additional panels) and
    // the two legacy alert nodes. MACs for PANEL-02..11 match the simulator.
    for panel in 1..=11i32 {
        let node_id = format!("PANEL-{panel:02}");
        let mac = if panel == 1 {
            "AA:BB:CC:00:00:01".to_string()
        } else {
            format!("AA:BB:CC:01:00:{panel:02X}")
        };
        let name = if panel == 1 {
            "Panel DIRIS A-20".to_string()
        } else {
            format!("Panel DIRIS A-20 #{panel:02}")
        };
        sqlx::query(
            "INSERT INTO nodes(id, pair_id, kind, node_id, name, mac, hardware_model, firmware_version, version_code,
                 panel_id, capacity_kva, tariff)
             VALUES ($1, $2, 'node-panel', $3, $4, $5, 'esp32', '1.0.0', 10000, $6, 33, 1444.7)",
        )
        .bind(random_uuid())
        .bind(pair_id)
        .bind(&node_id)
        .bind(&name)
        .bind(&mac)
        .bind(panel)
        .execute(pool)
        .await?;
    }
    for (node_id, name, mac) in [
        ("GEDUNG_A", "Alert Gedung A", "AA:BB:CC:00:00:02"),
        ("GEDUNG_B", "Alert Gedung B", "AA:BB:CC:00:00:03"),
    ] {
        sqlx::query(
            "INSERT INTO nodes(id, pair_id, kind, node_id, name, mac, hardware_model, firmware_version, version_code)
             VALUES ($1, $2, 'node-alert', $3, $4, $5, 'esp32', '1.0.0', 10000)",
        )
        .bind(random_uuid())
        .bind(pair_id)
        .bind(node_id)
        .bind(name)
        .bind(mac)
        .execute(pool)
        .await?;
    }
    let _ = admin_id;
    tracing::info!("seeded demo site, gateway pair, 11 panel nodes and 2 alert nodes");
    Ok(())
}

/// Resolve the gateway pair used for legacy topics. Prefers the pair marked
/// `legacy_source`; if none, only the oldest pair is used so data is never
/// attributed ambiguously.
pub async fn resolve_legacy_pair(
    pool: &PgPool,
) -> anyhow::Result<Option<(Uuid, String, String, String)>> {
    let row: Option<(Uuid, String, String, String)> = sqlx::query_as(
        "SELECT p.id, s.slug, p.slug, p.name
         FROM gateway_pairs p JOIN sites s ON s.id = p.site_id
         WHERE p.legacy_source = TRUE
         ORDER BY p.created_at ASC LIMIT 1",
    )
    .fetch_optional(pool)
    .await?;
    if row.is_some() {
        return Ok(row);
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM gateway_pairs")
        .fetch_one(pool)
        .await?;
    if count != 1 {
        return Ok(None);
    }
    let row = sqlx::query_as(
        "SELECT p.id, s.slug, p.slug, p.name
         FROM gateway_pairs p JOIN sites s ON s.id = p.site_id
         ORDER BY p.created_at ASC LIMIT 1",
    )
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn resolve_pair_by_slugs(
    pool: &PgPool,
    site_slug: &str,
    gateway_slug: &str,
) -> anyhow::Result<Option<(Uuid, String)>> {
    let row: Option<(Uuid, String)> = sqlx::query_as(
        "SELECT p.id, p.name FROM gateway_pairs p JOIN sites s ON s.id = p.site_id
         WHERE s.slug = $1 AND p.slug = $2",
    )
    .bind(site_slug)
    .bind(gateway_slug)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn add_dead_letter(pool: &PgPool, topic: &str, payload: &str, reason: &str) {
    let truncated: String = payload.chars().take(4000).collect();
    if let Err(e) =
        sqlx::query("INSERT INTO dead_letters(topic, payload, reason) VALUES ($1, $2, $3)")
            .bind(topic)
            .bind(truncated)
            .bind(reason)
            .execute(pool)
            .await
    {
        tracing::warn!(error = %e, "failed to insert dead letter");
    }
}

pub async fn insert_audit_system(
    pool: &PgPool,
    action: &str,
    entity_type: &str,
    entity_id: &str,
    detail: Value,
) {
    if let Err(e) = audit(
        pool,
        None,
        "system",
        action,
        entity_type,
        entity_id,
        detail,
        None,
    )
    .await
    {
        tracing::warn!(error = %e, "failed to insert audit");
    }
}

pub async fn prune_old_rows(pool: &PgPool) {
    let _ = sqlx::query("DELETE FROM dead_letters WHERE id IN (SELECT id FROM dead_letters ORDER BY id DESC OFFSET 2000)").execute(pool).await;
    let _ = sqlx::query("DELETE FROM sessions WHERE expires_at < now() - interval '1 day'")
        .execute(pool)
        .await;
}

pub fn json_msg(message: &str) -> Value {
    json!({ "message": message })
}

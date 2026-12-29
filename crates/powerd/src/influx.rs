use crate::crypto::KeyRing;
use chrono::{DateTime, Utc};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BucketInfo {
    pub id: String,
    pub name: String,
    pub retention_seconds: Option<i64>,
    pub created_at: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProbeResult {
    pub ok: bool,
    pub org_id: Option<String>,
    pub buckets: Vec<BucketInfo>,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct InfluxCredentials {
    pub url: String,
    pub org: String,
    pub token: String,
    pub timeout_ms: u64,
}

impl InfluxCredentials {
    fn base(&self) -> String {
        self.url.trim_end_matches('/').to_string()
    }
}

#[derive(Debug, Deserialize)]
struct OrgsResponse {
    #[serde(default)]
    orgs: Vec<OrgItem>,
}
#[derive(Debug, Deserialize)]
struct OrgItem {
    id: String,
    name: String,
}
#[derive(Debug, Deserialize)]
struct BucketsResponse {
    #[serde(default)]
    buckets: Vec<BucketItem>,
}
#[derive(Debug, Deserialize)]
struct BucketItem {
    id: String,
    name: String,
    #[serde(default, rename = "retentionRules")]
    retention_rules: Vec<RetentionRule>,
    #[serde(default, rename = "createdAt")]
    created_at: Option<String>,
}
#[derive(Debug, Deserialize)]
struct RetentionRule {
    #[serde(default, rename = "everySeconds")]
    every_seconds: i64,
}

fn safe_error_body(status: StatusCode, body: &str) -> String {
    let msg = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| {
            v.get("message")
                .and_then(|m| m.as_str())
                .map(str::to_string)
        })
        .unwrap_or_else(|| body.chars().take(240).collect());
    format!("InfluxDB HTTP {}: {}", status.as_u16(), msg.trim())
}

fn with_timeout(creds: &InfluxCredentials) -> Duration {
    Duration::from_millis(creds.timeout_ms.clamp(500, 120_000))
}

async fn list_buckets_raw(
    http: &reqwest::Client,
    creds: &InfluxCredentials,
    org_id: &str,
) -> Result<Vec<BucketInfo>, String> {
    let url = format!("{}/api/v2/buckets", creds.base());
    let resp = http
        .get(url)
        .query(&[("orgID", org_id), ("limit", "100")])
        .header("Authorization", format!("Token {}", creds.token))
        .timeout(with_timeout(creds))
        .send()
        .await
        .map_err(|e| format!("tidak dapat terhubung ke InfluxDB: {e}"))?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(safe_error_body(status, &body));
    }
    let parsed: BucketsResponse =
        serde_json::from_str(&body).map_err(|e| format!("respons bucket tidak valid: {e}"))?;
    Ok(parsed
        .buckets
        .into_iter()
        .map(|b| BucketInfo {
            id: b.id,
            name: b.name,
            retention_seconds: b.retention_rules.first().map(|r| r.every_seconds),
            created_at: b.created_at,
        })
        .collect())
}

/// Test connectivity, token permissions, org and bucket listing.
pub async fn probe(
    http: &reqwest::Client,
    creds: &InfluxCredentials,
) -> Result<ProbeResult, String> {
    let url = format!("{}/api/v2/orgs", creds.base());
    let resp = http
        .get(&url)
        .query(&[("org", creds.org.as_str())])
        .header("Authorization", format!("Token {}", creds.token))
        .timeout(with_timeout(creds))
        .send()
        .await
        .map_err(|e| format!("tidak dapat terhubung ke InfluxDB: {e}"))?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(safe_error_body(status, &body));
    }
    let orgs: OrgsResponse =
        serde_json::from_str(&body).map_err(|e| format!("respons organisasi tidak valid: {e}"))?;
    let Some(org) = orgs.orgs.into_iter().find(|o| o.name == creds.org) else {
        return Err(format!(
            "organisasi '{}' tidak ditemukan atau token tidak punya akses",
            creds.org
        ));
    };
    let buckets = list_buckets_raw(http, creds, &org.id).await?;
    let n = buckets.len();
    Ok(ProbeResult {
        ok: true,
        org_id: Some(org.id),
        buckets,
        message: format!("Terhubung ke InfluxDB; {n} bucket dapat diakses"),
    })
}

pub async fn list_buckets(
    http: &reqwest::Client,
    creds: &InfluxCredentials,
) -> Result<(String, Vec<BucketInfo>), String> {
    let resp = http
        .get(format!("{}/api/v2/orgs", creds.base()))
        .query(&[("org", creds.org.as_str())])
        .header("Authorization", format!("Token {}", creds.token))
        .timeout(with_timeout(creds))
        .send()
        .await
        .map_err(|e| format!("tidak dapat terhubung ke InfluxDB: {e}"))?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(safe_error_body(status, &body));
    }
    let orgs: OrgsResponse =
        serde_json::from_str(&body).map_err(|e| format!("respons organisasi tidak valid: {e}"))?;
    let org = orgs
        .orgs
        .into_iter()
        .find(|o| o.name == creds.org)
        .ok_or_else(|| format!("organisasi '{}' tidak ditemukan", creds.org))?;
    let buckets = list_buckets_raw(http, creds, &org.id).await?;
    Ok((org.id, buckets))
}

/// Create a bucket. `retention_days = None` means infinite retention.
pub async fn create_bucket(
    http: &reqwest::Client,
    creds: &InfluxCredentials,
    name: &str,
    retention_days: Option<i64>,
) -> Result<BucketInfo, String> {
    let name = name.trim();
    if name.is_empty() || name.len() > 64 {
        return Err("nama bucket harus 1–64 karakter".into());
    }
    let (org_id, _) = list_buckets(http, creds).await?;
    let rules = match retention_days {
        Some(days) if days > 0 => {
            serde_json::json!([{ "type": "expire", "everySeconds": days * 86_400 }])
        }
        _ => serde_json::json!([]),
    };
    let resp = http
        .post(format!("{}/api/v2/buckets", creds.base()))
        .header("Authorization", format!("Token {}", creds.token))
        .timeout(with_timeout(creds))
        .json(&serde_json::json!({ "orgID": org_id, "name": name, "retentionRules": rules }))
        .send()
        .await
        .map_err(|e| format!("tidak dapat terhubung ke InfluxDB: {e}"))?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(safe_error_body(status, &body));
    }
    let item: BucketItem =
        serde_json::from_str(&body).map_err(|e| format!("respons bucket tidak valid: {e}"))?;
    Ok(BucketInfo {
        id: item.id,
        name: item.name,
        retention_seconds: item.retention_rules.first().map(|r| r.every_seconds),
        created_at: item.created_at,
    })
}

#[derive(Debug)]
pub struct WriteFailure {
    pub message: String,
    pub permanent: bool,
}

/// Write line protocol directly to one bucket. No retries here; the outbox owns retries.
pub async fn write_lines(
    http: &reqwest::Client,
    creds: &InfluxCredentials,
    bucket: &str,
    body: &str,
) -> Result<(), WriteFailure> {
    let resp = http
        .post(format!("{}/api/v2/write", creds.base()))
        .query(&[
            ("org", creds.org.as_str()),
            ("bucket", bucket),
            ("precision", "ns"),
        ])
        .header("Authorization", format!("Token {}", creds.token))
        .header("Content-Type", "text/plain; charset=utf-8")
        .timeout(with_timeout(creds))
        .body(body.to_string())
        .send()
        .await
        .map_err(|e| WriteFailure {
            message: format!("koneksi gagal: {e}"),
            permanent: false,
        })?;
    let status = resp.status();
    if status.is_success() {
        return Ok(());
    }
    let text = resp.text().await.unwrap_or_default();
    Err(WriteFailure {
        message: safe_error_body(status, &text),
        permanent: status == StatusCode::BAD_REQUEST || status == StatusCode::PAYLOAD_TOO_LARGE,
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct FluxPoint {
    pub time: DateTime<Utc>,
    pub field: String,
    pub measurement: String,
    pub value: f64,
}

/// Minimal RFC4180-ish CSV row parser for Flux annotated CSV output.
fn parse_csv_line(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    cur.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                cur.push(c);
            }
        } else if c == '"' {
            in_quotes = true;
        } else if c == ',' {
            out.push(std::mem::take(&mut cur));
        } else {
            cur.push(c);
        }
    }
    out.push(cur);
    out
}

pub fn parse_flux_csv(csv: &str) -> Vec<FluxPoint> {
    let mut header: Option<Vec<String>> = None;
    let mut points = Vec::new();
    for raw_line in csv.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let cols = parse_csv_line(line);
        if header.is_none() {
            header = Some(cols);
            continue;
        }
        let Some(h) = header.as_ref() else { continue };
        let idx = |name: &str| h.iter().position(|c| c == name);
        let (Some(it), Some(iv), Some(ifield), Some(imeas)) = (
            idx("_time"),
            idx("_value"),
            idx("_field"),
            idx("_measurement"),
        ) else {
            continue;
        };
        let get = |i: usize| cols.get(i).map(String::as_str).unwrap_or("");
        let Ok(time) = DateTime::parse_from_rfc3339(get(it)) else {
            continue;
        };
        let Ok(value) = get(iv).parse::<f64>() else {
            continue;
        };
        points.push(FluxPoint {
            time: time.with_timezone(&Utc),
            field: get(ifield).to_string(),
            measurement: get(imeas).to_string(),
            value,
        });
    }
    points
}

/// Execute an arbitrary Flux query and parse its annotated CSV result.
pub async fn query_flux(
    http: &reqwest::Client,
    creds: &InfluxCredentials,
    flux: &str,
) -> Result<Vec<FluxPoint>, String> {
    let resp = http
        .post(format!("{}/api/v2/query", creds.base()))
        .query(&[("org", creds.org.as_str())])
        .header("Authorization", format!("Token {}", creds.token))
        .header("Accept", "application/csv")
        .header("Content-Type", "application/json")
        .timeout(with_timeout(creds))
        .json(&serde_json::json!({"query": flux, "type": "flux", "dialect": {"annotations": ["datatype", "group", "default"]}}))
        .send()
        .await
        .map_err(|e| format!("query gagal: {e}"))?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(safe_error_body(status, &body));
    }
    Ok(parse_flux_csv(&body))
}

/// Query recent field data for the monitoring page.
pub async fn query_recent(
    http: &reqwest::Client,
    creds: &InfluxCredentials,
    bucket: &str,
    minutes: i64,
) -> Result<Vec<FluxPoint>, String> {
    let range = format!("-{}m", minutes.clamp(1, 60 * 24 * 30));
    let flux = format!(
        r#"from(bucket: "{bucket}")
  |> range(start: {range})
  |> filter(fn: (r) => r._measurement == "panel_data")
  |> filter(fn: (r) => r._field == "voltage_l1_v" or r._field == "voltage_l2_v" or r._field == "voltage_l3_v" or r._field == "power_active_total_w" or r._field == "frequency_hz" or r._field == "current_l1_a" or r._field == "current_l2_a" or r._field == "current_l3_a")
  |> aggregateWindow(every: 30s, fn: mean, createEmpty: false)
  |> keep(columns: ["_time", "_value", "_field", "_measurement"])
  |> sort(columns: ["_time"])"#
    );
    query_flux(http, creds, &flux).await
}

fn flux_string(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Recent panel trend for the multi-panel measurement, filtered to one panel
/// and site so the monitoring page never blends meters.
pub async fn query_recent_panel(
    http: &reqwest::Client,
    creds: &InfluxCredentials,
    bucket: &str,
    minutes: i64,
    site: &str,
    panel: &str,
) -> Result<Vec<FluxPoint>, String> {
    let range = format!("-{}m", minutes.clamp(1, 60 * 24 * 30));
    let flux = format!(
        r#"from(bucket: "{}")
  |> range(start: {range})
  |> filter(fn: (r) => r._measurement == "panel_data_v2")
  |> filter(fn: (r) => r.site == "{}" and r.panel == "{}")
  |> filter(fn: (r) => r._field == "voltage_l1_v" or r._field == "voltage_l2_v" or r._field == "voltage_l3_v" or r._field == "power_active_total_w" or r._field == "frequency_hz" or r._field == "current_l1_a" or r._field == "current_l2_a" or r._field == "current_l3_a")
  |> aggregateWindow(every: 30s, fn: mean, createEmpty: false)
  |> keep(columns: ["_time", "_value", "_field", "_measurement"])
  |> sort(columns: ["_time"])"#,
        flux_string(bucket),
        flux_string(site),
        flux_string(panel)
    );
    query_flux(http, creds, &flux).await
}

/// Latest field values for one panel in the last 24h, used by the Telegram bot
/// `/panel` and `/data` chat commands. Power fields stay raw (the caller scales
/// them exactly like the corrected Grafana dashboard).
pub async fn query_latest_panel(
    http: &reqwest::Client,
    creds: &InfluxCredentials,
    bucket: &str,
    site: &str,
    panel: &str,
) -> Result<Vec<FluxPoint>, String> {
    let flux = format!(
        r#"from(bucket: "{}")
  |> range(start: -24h)
  |> filter(fn: (r) => r._measurement == "panel_data_v2")
  |> filter(fn: (r) => r.site == "{}" and r.panel == "{}")
  |> filter(fn: (r) => r._field == "voltage_l1_v" or r._field == "voltage_l2_v" or r._field == "voltage_l3_v" or r._field == "voltage_l12_v" or r._field == "voltage_l23_v" or r._field == "voltage_l31_v" or r._field == "current_l1_a" or r._field == "current_l2_a" or r._field == "current_l3_a" or r._field == "current_neutral_a" or r._field == "power_active_total_w" or r._field == "power_active_l1_w" or r._field == "power_active_l2_w" or r._field == "power_active_l3_w" or r._field == "power_apparent_total_va" or r._field == "power_reactive_total_var" or r._field == "power_factor" or r._field == "frequency_hz" or r._field == "energy_wh")
  |> group(columns: ["_field"])
  |> last()
  |> keep(columns: ["_time", "_value", "_field", "_measurement"])"#,
        flux_string(bucket),
        flux_string(site),
        flux_string(panel)
    );
    query_flux(http, creds, &flux).await
}

/// Aggregated multi-field series for the Monitoring page Grafana-like view.
/// Fields remain raw; the UI scales power fields exactly like the corrected
/// dashboard (kW/kVA/kVAr = raw / 100).
pub async fn query_monitoring_series(
    http: &reqwest::Client,
    creds: &InfluxCredentials,
    bucket: &str,
    site: &str,
    panel: &str,
    minutes: i64,
    step_secs: i64,
) -> Result<Vec<FluxPoint>, String> {
    let minutes = minutes.clamp(60, 60 * 24 * 31);
    let step = step_secs.clamp(10, 3600);
    let flux = format!(
        r#"from(bucket: "{}")
  |> range(start: -{}m)
  |> filter(fn: (r) => r._measurement == "panel_data_v2")
  |> filter(fn: (r) => r.site == "{}" and r.panel == "{}")
  |> filter(fn: (r) => r._field == "voltage_l1_v" or r._field == "voltage_l2_v" or r._field == "voltage_l3_v" or r._field == "voltage_l12_v" or r._field == "voltage_l23_v" or r._field == "voltage_l31_v" or r._field == "current_l1_a" or r._field == "current_l2_a" or r._field == "current_l3_a" or r._field == "current_neutral_a" or r._field == "power_active_total_w" or r._field == "power_active_l1_w" or r._field == "power_active_l2_w" or r._field == "power_active_l3_w" or r._field == "power_apparent_total_va" or r._field == "power_reactive_total_var" or r._field == "power_factor" or r._field == "frequency_hz" or r._field == "thd_voltage_l12_percent" or r._field == "thd_voltage_l23_percent" or r._field == "thd_voltage_l31_percent" or r._field == "thd_voltage_l1_percent" or r._field == "thd_voltage_l2_percent" or r._field == "thd_voltage_l3_percent" or r._field == "thd_current_l1_percent" or r._field == "thd_current_l2_percent" or r._field == "thd_current_l3_percent")
  |> aggregateWindow(every: {}s, fn: mean, createEmpty: false)
  |> keep(columns: ["_time", "_value", "_field", "_measurement"])
  |> sort(columns: ["_time"])"#,
        flux_string(bucket),
        minutes,
        flux_string(site),
        flux_string(panel),
        step
    );
    query_flux(http, creds, &flux).await
}

/// Hourly `energy_wh` counter for energy/cost/profile sections.
pub async fn query_monitoring_energy(
    http: &reqwest::Client,
    creds: &InfluxCredentials,
    bucket: &str,
    site: &str,
    panel: &str,
    minutes: i64,
) -> Result<Vec<FluxPoint>, String> {
    let minutes = minutes.clamp(60, 60 * 24 * 31);
    let flux = format!(
        r#"from(bucket: "{}")
  |> range(start: -{}m)
  |> filter(fn: (r) => r._measurement == "panel_data_v2")
  |> filter(fn: (r) => r.site == "{}" and r.panel == "{}")
  |> filter(fn: (r) => r._field == "energy_wh")
  |> aggregateWindow(every: 1h, fn: last, createEmpty: false)
  |> keep(columns: ["_time", "_value", "_field", "_measurement"])
  |> sort(columns: ["_time"])"#,
        flux_string(bucket),
        minutes,
        flux_string(site),
        flux_string(panel)
    );
    query_flux(http, creds, &flux).await
}

/// Building-level outage status series (`alert_data.power_status`) for period
/// availability/downtime cards on Monitoring.
pub async fn query_monitoring_power_status(
    http: &reqwest::Client,
    creds: &InfluxCredentials,
    bucket: &str,
    minutes: i64,
) -> Result<Vec<FluxPoint>, String> {
    let minutes = minutes.clamp(60, 60 * 24 * 31);
    let flux = format!(
        r#"from(bucket: "{}")
  |> range(start: -{}m)
  |> filter(fn: (r) => r._measurement == "alert_data" and r._field == "power_status")
  |> filter(fn: (r) => r._value == 0.0 or r._value == 1.0)
  |> aggregateWindow(every: 1m, fn: last, createEmpty: false)
  |> keep(columns: ["_time", "_value", "_field", "_measurement"])
  |> sort(columns: ["_time"])"#,
        flux_string(bucket),
        minutes
    );
    query_flux(http, creds, &flux).await
}

/// Copy existing untagged `panel_data` points into the tagged `panel_data_v2`
/// measurement (same bucket, idempotent at identical timestamps/series).
/// `start` is a Flux time literal, e.g. `-30d` or `1970-01-01T00:00:00Z`.
pub async fn backfill_panel_v2(
    http: &reqwest::Client,
    creds: &InfluxCredentials,
    bucket: &str,
    site: &str,
    gateway: &str,
    panel: &str,
    start: &str,
) -> Result<(), String> {
    let start = match start.trim() {
        "" => "1970-01-01T00:00:00Z",
        v => v,
    };
    if !(start.starts_with('-') || start.chars().next().is_some_and(|c| c.is_ascii_digit())) {
        return Err("start harus berupa durasi Flux (mis. -30d) atau timestamp RFC3339".into());
    }
    let flux = format!(
        r#"from(bucket: "{bucket}")
  |> range(start: {start})
  |> filter(fn: (r) => r._measurement == "panel_data")
  |> set(key: "_measurement", value: "panel_data_v2")
  |> set(key: "site", value: "{site}")
  |> set(key: "gateway", value: "{gateway}")
  |> set(key: "panel", value: "{panel}")
  |> to(bucket: "{bucket}", org: "{org}", tagColumns: ["site", "gateway", "panel"])"#,
        bucket = flux_string(bucket),
        site = flux_string(site),
        gateway = flux_string(gateway),
        panel = flux_string(panel),
        org = flux_string(&creds.org),
    );
    query_flux(http, creds, &flux).await.map(|_| ())
}

#[derive(Debug, Clone)]
struct OutboxRow {
    id: i64,
    kind: String,
    line: String,
}

/// Background outbox writer. Rows are pinned to the Influx profile revision
/// they were accepted for, so switching the active profile never misroutes or
/// loses already-buffered points.
pub async fn writer_loop(
    pool: PgPool,
    keys: Arc<KeyRing>,
    http: reqwest::Client,
    notify: Arc<Notify>,
) {
    loop {
        match flush_outbox_once(&pool, &keys, &http).await {
            Ok((processed, had_more)) => {
                if processed > 0 {
                    tracing::debug!(processed, "outbox batch flushed");
                }
                if let Err(e) = apply_pending_switch(&pool).await {
                    tracing::warn!(error = %e, "pending Influx profile switch check failed");
                }
                if !had_more {
                    let _ =
                        tokio::time::timeout(Duration::from_millis(1200), notify.notified()).await;
                }
            }
            Err(e) => {
                tracing::error!(error = %e, "outbox flush loop error");
                let _ = tokio::time::timeout(Duration::from_secs(3), notify.notified()).await;
            }
        }
    }
}

/// Activate a profile that was queued with "switch after drain" once the
/// outbox is completely empty. Rows already pin their old profile, so this
/// never misroutes buffered points.
pub async fn apply_pending_switch(pool: &PgPool) -> anyhow::Result<()> {
    let Some(value) = crate::db::get_setting(pool, "influx_pending_activate").await? else {
        return Ok(());
    };
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM telemetry_outbox")
        .fetch_one(pool)
        .await?;
    if remaining > 0 {
        return Ok(());
    }
    let Some(profile_id) = value
        .get("profile_id")
        .and_then(|v| v.as_str())
        .and_then(|s| Uuid::parse_str(s).ok())
    else {
        sqlx::query("DELETE FROM settings WHERE key='influx_pending_activate'")
            .execute(pool)
            .await?;
        return Ok(());
    };
    let name: Option<String> = sqlx::query_scalar("SELECT name FROM influx_profiles WHERE id=$1")
        .bind(profile_id)
        .fetch_optional(pool)
        .await?;
    let Some(name) = name else {
        sqlx::query("DELETE FROM settings WHERE key='influx_pending_activate'")
            .execute(pool)
            .await?;
        return Ok(());
    };
    let mut tx = pool.begin().await?;
    sqlx::query("UPDATE influx_profiles SET is_active=FALSE WHERE is_active")
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE influx_profiles SET is_active=TRUE WHERE id=$1")
        .bind(profile_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM settings WHERE key='influx_pending_activate'")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    crate::db::insert_audit_system(
        pool,
        "influx.activate_after_drain",
        "influx_profile",
        &profile_id.to_string(),
        serde_json::json!({"name": name, "reason": "outbox drained"}),
    )
    .await;
    tracing::info!(profile = %name, "pending InfluxDB profile activated after outbox drained");
    Ok(())
}

pub async fn flush_outbox_once(
    pool: &PgPool,
    keys: &KeyRing,
    http: &reqwest::Client,
) -> anyhow::Result<(usize, bool)> {
    let rows: Vec<(i64, Uuid, String, String)> = sqlx::query_as(
        "SELECT id, profile_id, kind, line FROM telemetry_outbox
         WHERE next_attempt_at <= now()
         ORDER BY (kind = 'alert') DESC, id ASC
         LIMIT 500",
    )
    .fetch_all(pool)
    .await?;

    if rows.is_empty() {
        return Ok((0, false));
    }
    let had_more = rows.len() == 500;

    let mut grouped: BTreeMap<Uuid, Vec<OutboxRow>> = BTreeMap::new();
    for (id, profile_id, kind, line) in rows {
        grouped
            .entry(profile_id)
            .or_default()
            .push(OutboxRow { id, kind, line });
    }

    let mut processed = 0usize;
    for (profile_id, items) in grouped {
        let profile: Option<(String, String, String, String, i32)> = sqlx::query_as(
            "SELECT url, org, token_enc, bucket, batch_size FROM influx_profiles WHERE id = $1",
        )
        .bind(profile_id)
        .fetch_optional(pool)
        .await?;
        let Some((url, org, token_enc, bucket, batch_size)) = profile else {
            continue;
        };
        let token = match keys.decrypt_secret(Some(&token_enc)) {
            Ok(t) => t,
            Err(e) => {
                tracing::error!(%profile_id, error = %e, "cannot decrypt Influx token; outbox rows remain queued");
                continue;
            }
        };
        let creds = InfluxCredentials {
            url,
            org,
            token,
            timeout_ms: 10_000,
        };
        let batch_size = batch_size.clamp(1, 1000) as usize;

        for batch in items.chunks(batch_size) {
            // Alerts must not sit behind telemetry if the batch limit is reached;
            // selection above already prioritises alerts.
            let body = batch
                .iter()
                .map(|r| r.line.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            let ids: Vec<i64> = batch.iter().map(|r| r.id).collect();
            match write_lines(http, &creds, &bucket, &body).await {
                Ok(()) => {
                    sqlx::query("DELETE FROM telemetry_outbox WHERE id = ANY($1)")
                        .bind(&ids)
                        .execute(pool)
                        .await?;
                    processed += batch.len();
                }
                Err(failure) if failure.permanent => {
                    // Invalid line protocol will never succeed; preserve it for inspection.
                    for row in batch {
                        sqlx::query(
                            "INSERT INTO dead_letters(topic, payload, reason) VALUES ($1, $2, $3)",
                        )
                        .bind(format!("influx:{}", row.kind))
                        .bind(&row.line)
                        .bind(&failure.message)
                        .execute(pool)
                        .await?;
                        sqlx::query("DELETE FROM telemetry_outbox WHERE id = $1")
                            .bind(row.id)
                            .execute(pool)
                            .await?;
                    }
                    tracing::error!(reason = %failure.message, "discarded permanently invalid Influx points into dead letters");
                }
                Err(failure) => {
                    sqlx::query(
                        "UPDATE telemetry_outbox
                         SET attempts = attempts + 1, last_error = $2,
                             next_attempt_at = now() + make_interval(secs => LEAST(300, (1 << LEAST(attempts + 1, 8)))::double precision)
                         WHERE id = ANY($1)",
                    )
                    .bind(&ids)
                    .bind(&failure.message)
                    .execute(pool)
                    .await?;
                    tracing::warn!(reason = %failure.message, rows = ids.len(), "Influx write failed; rows queued for retry");
                    break;
                }
            }
        }
    }
    Ok((processed, had_more))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_flux_annotated_csv() {
        let csv = "#datatype,string,long,dateTime:RFC3339,dateTime:RFC3339,dateTime:RFC3339,double,string,string\n\
#group,false,false,true,true,false,false,true,true\n\
#default,_result,,,,,,,\n\
,result,table,_start,_stop,_time,_value,_field,_measurement\n\
,,0,2026-01-01T00:00:00Z,2026-01-01T01:00:00Z,2026-01-01T00:00:30Z,231.5,voltage_l1_v,panel_data\n\
,,0,2026-01-01T00:00:00Z,2026-01-01T01:00:00Z,2026-01-01T00:01:00Z,232.25,voltage_l1_v,panel_data\n\
,,0,2026-01-01T00:00:00Z,2026-01-01T01:00:00Z,2026-01-01T00:01:00Z,,voltage_l1_v,panel_data\n";
        let pts = parse_flux_csv(csv);
        assert_eq!(pts.len(), 2);
        assert_eq!(pts[0].field, "voltage_l1_v");
        assert_eq!(pts[0].value, 231.5);
        assert_eq!(pts[1].value, 232.25);
    }

    #[test]
    fn csv_parser_handles_quotes() {
        assert_eq!(
            parse_csv_line("a,\"b,c\",\"d\"\"e\",f"),
            vec!["a", "b,c", "d\"e", "f"]
        );
    }
}

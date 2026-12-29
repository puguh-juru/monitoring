use crate::auth::{require_page, AuthUser};
use crate::configs::{open_config, redact_config};
use crate::db;
use crate::error::AppError;
use crate::influx::{
    list_buckets, query_monitoring_energy, query_monitoring_power_status, query_monitoring_series,
    InfluxCredentials,
};
use crate::models::*;
use crate::state::AppState;
use crate::web::common::*;
use crate::web::forms::{config_defaults, config_fields, ConfigFieldView};
use crate::web::monitoring::{build_monitoring, MonitoringDashboard, MonitoringInputs};
use crate::web::views::*;
use askama::Template;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::Html;
use chrono::{DateTime, Utc};
use power_core::config::DeviceKind;
use serde::Deserialize;
use serde_json::Value;
use sqlx::PgPool;
use std::collections::HashMap;
use uuid::Uuid;

// ============================================================================
// Shared topology views
// ============================================================================

#[derive(Debug, Clone, serde::Serialize)]
pub struct EndpointView {
    pub id: String,
    pub name: String,
    pub href: String,
    pub role_tag: &'static str,
    pub online: bool,
    pub status_label: &'static str,
    pub badge_class: &'static str,
    pub firmware: String,
    pub config_revision: i32,
    pub last_seen_short: String,
    pub mac: String,
    pub hardware: String,
    pub letter: &'static str,
    pub is_node: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct PairView {
    pub id: String,
    pub name: String,
    pub site_name: String,
    pub site_slug: String,
    pub slug: String,
    pub legacy_source: bool,
    pub notes: String,
    pub uplink: Option<EndpointView>,
    pub radio: Option<EndpointView>,
    pub nodes: Vec<EndpointView>,
    pub has_nodes: bool,
    pub ota_busy: bool,
}

fn gateway_endpoint(g: &GatewayRow) -> EndpointView {
    let (status_label, badge_class) = online_badge(g.online);
    let (role_tag, letter) = if g.role == "uplink" {
        ("Gateway 2 · Uplink", "G2")
    } else {
        ("Gateway 1 · Radio", "G1")
    };
    EndpointView {
        id: g.id.to_string(),
        name: g.name.clone(),
        href: format!("/gateways/{}", g.id),
        role_tag,
        online: g.online,
        status_label,
        badge_class,
        firmware: if g.firmware_version.is_empty() {
            "—".into()
        } else {
            g.firmware_version.clone()
        },
        config_revision: g.config_revision,
        last_seen_short: fmt_ago(g.last_seen_at),
        mac: g.mac.clone().unwrap_or_else(|| "—".into()),
        hardware: g.hardware_model.clone(),
        letter,
        is_node: false,
    }
}

fn node_endpoint(n: &NodeRow) -> EndpointView {
    let (status_label, badge_class) = online_badge(n.online);
    let (role_tag, letter) = if n.kind == "node-panel" {
        ("Panel 3 Fasa", "PN")
    } else {
        ("Alert Gedung", "AL")
    };
    EndpointView {
        id: n.id.to_string(),
        name: n.name.clone(),
        href: format!("/nodes/{}", n.id),
        role_tag,
        online: n.online,
        status_label,
        badge_class,
        firmware: if n.firmware_version.is_empty() {
            "—".into()
        } else {
            n.firmware_version.clone()
        },
        config_revision: n.config_revision,
        last_seen_short: fmt_ago(n.last_seen_at),
        mac: n.mac.clone().unwrap_or_else(|| "—".into()),
        hardware: n.hardware_model.clone(),
        letter,
        is_node: true,
    }
}

pub async fn load_topology(pool: &PgPool) -> anyhow::Result<Vec<PairView>> {
    let pairs: Vec<PairRow> = sqlx::query_as(
        "SELECT p.id, p.site_id, p.slug, p.name, p.legacy_source, p.notes, p.created_at,
                s.slug AS site_slug, s.name AS site_name
         FROM gateway_pairs p JOIN sites s ON s.id=p.site_id
         ORDER BY s.name, p.name",
    )
    .fetch_all(pool)
    .await?;
    let gateways: Vec<GatewayRow> = sqlx::query_as("SELECT * FROM gateways ORDER BY role DESC")
        .fetch_all(pool)
        .await?;
    let nodes: Vec<NodeRow> =
        sqlx::query_as("SELECT * FROM nodes WHERE archived_at IS NULL ORDER BY kind, name")
            .fetch_all(pool)
            .await?;
    let busy: Vec<(Uuid,)> = sqlx::query_as(
        "SELECT DISTINCT pair_id FROM ota_jobs WHERE state NOT IN ('healthy','rolled_back','failed','canceled','expired')",
    )
    .fetch_all(pool)
    .await?;
    let busy_set: std::collections::HashSet<Uuid> = busy.into_iter().map(|r| r.0).collect();

    let mut out = Vec::new();
    for p in pairs {
        let mut uplink = None;
        let mut radio = None;
        let mut pnodes = Vec::new();
        for g in gateways.iter().filter(|g| g.pair_id == p.id) {
            if g.role == "uplink" {
                uplink = Some(gateway_endpoint(g));
            } else {
                radio = Some(gateway_endpoint(g));
            }
        }
        for n in nodes.iter().filter(|n| n.pair_id == p.id) {
            pnodes.push(node_endpoint(n));
        }
        out.push(PairView {
            id: p.id.to_string(),
            name: p.name,
            site_name: p.site_name,
            site_slug: p.site_slug,
            slug: p.slug,
            legacy_source: p.legacy_source,
            notes: p.notes,
            uplink,
            radio,
            has_nodes: !pnodes.is_empty(),
            nodes: pnodes,
            ota_busy: busy_set.contains(&p.id),
        });
    }
    Ok(out)
}

async fn load_job_views(pool: &PgPool, limit: i64) -> anyhow::Result<Vec<JobView>> {
    let jobs: Vec<OtaJobRow> =
        sqlx::query_as("SELECT * FROM ota_jobs ORDER BY created_at DESC LIMIT $1")
            .bind(limit)
            .fetch_all(pool)
            .await?;
    let versions: HashMap<Uuid, String> =
        sqlx::query_as::<_, (Uuid, String)>("SELECT id, version FROM firmware_artifacts")
            .fetch_all(pool)
            .await?
            .into_iter()
            .collect();
    let pairs: HashMap<Uuid, String> =
        sqlx::query_as::<_, (Uuid, String)>("SELECT id, name FROM gateway_pairs")
            .fetch_all(pool)
            .await?
            .into_iter()
            .collect();
    Ok(jobs
        .iter()
        .map(|j| {
            job_view(
                j,
                versions
                    .get(&j.artifact_id)
                    .map(String::as_str)
                    .unwrap_or("-"),
                pairs.get(&j.pair_id).map(String::as_str).unwrap_or("-"),
            )
        })
        .collect())
}

// ============================================================================
// Overview
// ============================================================================

#[derive(Template)]
#[template(path = "overview.html")]
pub struct OverviewTemplate {
    pub user: UserView,
    pub active: &'static str,
    pub page_title: &'static str,
    pub notice: Option<String>,
    pub error: Option<String>,
    pub mqtt_connected: bool,
    pub mqtt_detail: String,
    pub mqtt_profile: String,
    pub mqtt_last_error: Option<String>,
    pub influx_name: Option<String>,
    pub influx_bucket: Option<String>,
    pub outbox_total: i64,
    pub outbox_alerts: i64,
    pub outbox_oldest: Option<String>,
    pub outbox_last_error: Option<String>,
    pub dead_letters_24: i64,
    pub gw_online: i64,
    pub gw_total: i64,
    pub node_online: i64,
    pub node_total: i64,
    pub outages: i64,
    pub ota_running: i64,
    pub ota_failed_24: i64,
    pub pairs: Vec<PairView>,
    pub has_pairs: bool,
    pub jobs: Vec<JobView>,
    pub has_jobs: bool,
    pub configs: Vec<ConfigView>,
    pub has_configs: bool,
}

pub async fn get_overview(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<FlashQuery>,
) -> Result<Html<String>, AppError> {
    let auth = require_page(&state.pool, &headers).await?;
    let (notice, error) = flash(&q);
    let pool = &state.pool;
    let mqtt = state.mqtt.snapshot().await;

    let gw_total: i64 = sqlx::query_scalar("SELECT count(*) FROM gateways")
        .fetch_one(pool)
        .await?;
    let gw_online: i64 = sqlx::query_scalar("SELECT count(*) FROM gateways WHERE online")
        .fetch_one(pool)
        .await?;
    let node_total: i64 =
        sqlx::query_scalar("SELECT count(*) FROM nodes WHERE archived_at IS NULL")
            .fetch_one(pool)
            .await?;
    let node_online: i64 =
        sqlx::query_scalar("SELECT count(*) FROM nodes WHERE archived_at IS NULL AND online")
            .fetch_one(pool)
            .await?;
    let outages: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM nodes WHERE archived_at IS NULL AND state->>'power_status' = '0'",
    )
    .fetch_one(pool)
    .await?;
    let ota_running: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM ota_jobs WHERE state NOT IN ('healthy','rolled_back','failed','canceled','expired')",
    )
    .fetch_one(pool)
    .await?;
    let ota_failed_24: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM ota_jobs WHERE state IN ('failed','rolled_back') AND updated_at > now() - interval '24 hours'",
    )
    .fetch_one(pool)
    .await?;

    let influx: Option<(String, String)> =
        sqlx::query_as("SELECT name, bucket FROM influx_profiles WHERE is_active LIMIT 1")
            .fetch_optional(pool)
            .await?;
    let (outbox_total, outbox_alerts, outbox_oldest): (i64, i64, Option<DateTime<Utc>>) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER (WHERE kind='alert'), min(created_at) FROM telemetry_outbox",
    )
    .fetch_one(pool)
    .await?;
    let outbox_last_error: Option<String> = sqlx::query_scalar(
        "SELECT last_error FROM telemetry_outbox WHERE last_error IS NOT NULL ORDER BY id DESC LIMIT 1",
    )
    .fetch_optional(pool)
    .await?;
    let dead_letters_24: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM dead_letters WHERE created_at > now() - interval '24 hours'",
    )
    .fetch_one(pool)
    .await?;

    let pairs = load_topology(pool).await?;
    let jobs = load_job_views(pool, 5).await?;
    let config_rows: Vec<DeviceConfigRow> =
        sqlx::query_as("SELECT * FROM device_configs ORDER BY created_at DESC LIMIT 5")
            .fetch_all(pool)
            .await?;
    let configs: Vec<ConfigView> = config_rows
        .iter()
        .map(|c| config_view(c, redact_config(&c.config)))
        .collect();

    render(OverviewTemplate {
        user: (&auth).into(),
        active: "overview",
        page_title: "Ringkasan",
        notice,
        error,
        mqtt_connected: mqtt.connected,
        mqtt_detail: mqtt.detail.clone(),
        mqtt_profile: mqtt
            .profile_name
            .clone()
            .unwrap_or_else(|| "Belum ada profil".into()),
        mqtt_last_error: mqtt.last_error.clone(),
        influx_name: influx.as_ref().map(|i| i.0.clone()),
        influx_bucket: influx.as_ref().map(|i| i.1.clone()),
        outbox_total,
        outbox_alerts,
        outbox_oldest: outbox_oldest.map(|d| fmt_wib(Some(d))),
        outbox_last_error,
        dead_letters_24,
        gw_online,
        gw_total,
        node_online,
        node_total,
        outages,
        ota_running,
        ota_failed_24,
        has_pairs: !pairs.is_empty(),
        pairs,
        has_jobs: !jobs.is_empty(),
        jobs,
        has_configs: !configs.is_empty(),
        configs,
    })
}

// ============================================================================
// Monitoring
// ============================================================================

#[derive(Debug, Clone)]
pub struct RangeOption {
    pub value: &'static str,
    pub label: &'static str,
    pub selected: bool,
}

#[derive(Debug, sqlx::FromRow)]
struct MonitoringPanelMeta {
    node_id: String,
    name: String,
    site_slug: String,
    pair_slug: String,
    site_name: String,
    capacity_kva: Option<f64>,
    tariff: Option<f64>,
    state: Value,
    online: bool,
    last_seen_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
pub struct BucketOption {
    pub name: String,
    pub label: String,
    pub selected: bool,
}

#[derive(Debug, Clone)]
pub struct AlertNodeRow {
    pub name: String,
    pub node_id: String,
    pub href: String,
    pub pair_name: String,
    pub status_label: &'static str,
    pub status_class: &'static str,
    pub battery_text: String,
    pub battery_class: &'static str,
    pub battery_width: i32,
    pub has_battery: bool,
    pub last_seen: String,
}

#[derive(Template)]
#[template(path = "monitoring.html")]
pub struct MonitoringTemplate {
    pub user: UserView,
    pub active: &'static str,
    pub page_title: &'static str,
    pub notice: Option<String>,
    pub error: Option<String>,
    pub has_profile: bool,
    pub profile_name: String,
    pub active_bucket: String,
    pub selected_bucket: String,
    pub buckets: Vec<BucketOption>,
    pub query_error: Option<String>,
    pub panels: Vec<PanelOption>,
    pub has_panels: bool,
    pub selected_panel: String,
    pub selected_panel_label: String,
    pub selected_site: String,
    pub selected_gateway: String,
    pub range_options: Vec<RangeOption>,
    pub selected_range_label: &'static str,
    pub selected_range_note: String,
    pub grafana_url: Option<String>,
    pub panel_online: bool,
    pub panel_last_seen: String,
    pub panel_capacity: String,
    pub panel_power_label: &'static str,
    pub panel_power_class: &'static str,
    pub panel_power_detail: String,
    pub dashboard: MonitoringDashboard,
    pub nodes: Vec<AlertNodeRow>,
    pub has_nodes: bool,
    pub updated_at: String,
}

#[derive(Debug, Clone)]
pub struct PanelOption {
    pub value: String,
    pub label: String,
    pub selected: bool,
}

#[derive(Debug, Deserialize)]
pub struct MonitoringQuery {
    #[serde(default)]
    pub notice: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub bucket: Option<String>,
    #[serde(default)]
    pub panel: Option<String>,
    #[serde(default)]
    pub range: Option<String>,
}

pub async fn get_monitoring(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<MonitoringQuery>,
) -> Result<Html<String>, AppError> {
    let auth = require_page(&state.pool, &headers).await?;
    let (notice, error) = (
        q.notice.as_ref().map(|s| truncate(s, 600)),
        q.error.as_ref().map(|s| truncate(s, 600)),
    );
    let pool = &state.pool;

    let range_code = q.range.as_deref().unwrap_or("48h");
    let (range_key, range_label, range_minutes, range_step) = match range_code {
        "6h" => ("6h", "6 jam", 360, 30),
        "24h" => ("24h", "24 jam", 1_440, 120),
        "7d" => ("7d", "7 hari", 10_080, 900),
        _ => ("48h", "2 hari", 2_880, 300),
    };
    let range_options: Vec<RangeOption> = [
        ("6h", "6 jam"),
        ("24h", "24 jam"),
        ("48h", "2 hari"),
        ("7d", "7 hari"),
    ]
    .iter()
    .map(|(value, label)| RangeOption {
        value,
        label,
        selected: *value == range_key,
    })
    .collect();

    let profile: Option<InfluxProfileRow> =
        sqlx::query_as("SELECT * FROM influx_profiles WHERE is_active LIMIT 1")
            .fetch_optional(pool)
            .await?;

    let mut has_profile = false;
    let mut profile_name = String::new();
    let mut active_bucket = String::new();
    let mut selected_bucket = String::new();
    let mut buckets = Vec::new();
    let mut query_error: Option<String> = None;
    let mut raw_series: Vec<crate::influx::FluxPoint> = Vec::new();
    let mut energy_raw: Vec<crate::influx::FluxPoint> = Vec::new();
    let mut power_status: Vec<crate::influx::FluxPoint> = Vec::new();
    let mut updated_at = "—".to_string();

    // Panel selector: every query is filtered to exactly one site+panel tag.
    let panel_rows: Vec<MonitoringPanelMeta> = sqlx::query_as(
        "SELECT n.node_id, n.name, s.slug AS site_slug, p.slug AS pair_slug,
                s.name AS site_name, n.capacity_kva, n.tariff, n.state, n.online, n.last_seen_at
         FROM nodes n JOIN gateway_pairs p ON p.id=n.pair_id JOIN sites s ON s.id=p.site_id
         WHERE n.kind='node-panel' AND n.archived_at IS NULL
         ORDER BY n.node_id",
    )
    .fetch_all(pool)
    .await?;
    let selected_panel = q
        .panel
        .clone()
        .filter(|sel| panel_rows.iter().any(|r| &r.node_id == sel))
        .unwrap_or_else(|| {
            panel_rows
                .first()
                .map(|r| r.node_id.clone())
                .unwrap_or_default()
        });
    let selected_meta = panel_rows.iter().find(|r| r.node_id == selected_panel);
    let selected_panel_label = selected_meta
        .map(|r| format!("{} · {} ({})", r.node_id, r.name, r.site_name))
        .unwrap_or_else(|| "Belum ada node panel".into());
    let selected_site = selected_meta
        .map(|r| r.site_slug.clone())
        .unwrap_or_default();
    let selected_gateway = selected_meta
        .map(|r| r.pair_slug.clone())
        .unwrap_or_default();
    let capacity = selected_meta.and_then(|r| r.capacity_kva).unwrap_or(33.0);
    let tariff = selected_meta.and_then(|r| r.tariff).unwrap_or(1444.7);
    let panels: Vec<PanelOption> = panel_rows
        .iter()
        .map(|r| PanelOption {
            value: r.node_id.clone(),
            label: format!("{} · {}", r.node_id, r.name),
            selected: r.node_id == selected_panel,
        })
        .collect();

    if let Some(p) = &profile {
        has_profile = true;
        profile_name = p.name.clone();
        active_bucket = p.bucket.clone();
        let token = state
            .keys
            .decrypt_secret(Some(&p.token_enc))
            .unwrap_or_default();
        let creds = InfluxCredentials {
            url: p.url.clone(),
            org: p.org.clone(),
            token,
            timeout_ms: 15_000,
        };
        let mut names = vec![p.bucket.clone()];
        match list_buckets(&state.http, &creds).await {
            Ok((_, list)) => {
                names = list.into_iter().map(|b| b.name).collect();
                if !names.contains(&p.bucket) {
                    names.insert(0, p.bucket.clone());
                }
            }
            Err(e) => {
                query_error = Some(format!("Daftar bucket tidak dapat dimuat: {e}"));
            }
        }
        selected_bucket = q
            .bucket
            .clone()
            .filter(|b| names.contains(b))
            .unwrap_or_else(|| p.bucket.clone());
        buckets = names
            .iter()
            .map(|n| BucketOption {
                name: n.clone(),
                label: n.clone(),
                selected: *n == selected_bucket,
            })
            .collect();
        if selected_meta.is_some() {
            let site = selected_site.clone();
            let panel = selected_panel.clone();
            let bucket = selected_bucket.clone();
            let (series_res, energy_res, status_res) = tokio::join!(
                query_monitoring_series(
                    &state.http,
                    &creds,
                    &bucket,
                    &site,
                    &panel,
                    range_minutes,
                    range_step
                ),
                query_monitoring_energy(&state.http, &creds, &bucket, &site, &panel, range_minutes),
                query_monitoring_power_status(&state.http, &creds, &bucket, range_minutes)
            );
            let mut errs = Vec::new();
            match series_res {
                Ok(v) => raw_series = v,
                Err(e) => errs.push(format!("series: {e}")),
            }
            match energy_res {
                Ok(v) => energy_raw = v,
                Err(e) => errs.push(format!("energi: {e}")),
            }
            match status_res {
                Ok(v) => power_status = v,
                Err(e) => errs.push(format!("status alert: {e}")),
            }
            if !errs.is_empty() {
                let msg = format!("Query InfluxDB gagal: {}", errs.join("; "));
                query_error = Some(match query_error {
                    Some(prev) => format!("{prev} · {msg}"),
                    None => msg,
                });
            }
            if let Some(last) = raw_series.iter().map(|p| p.time).max() {
                updated_at = fmt_wib(Some(last));
            } else if let Some(last) = energy_raw.iter().map(|p| p.time).max() {
                updated_at = fmt_wib(Some(last));
            }
        }
    }

    type AlertNodeQueryRow = (
        Uuid,
        String,
        String,
        String,
        String,
        bool,
        Option<f64>,
        Option<DateTime<Utc>>,
        Value,
    );
    let rows: Vec<AlertNodeQueryRow> = sqlx::query_as(
        "SELECT n.id, n.name, n.node_id, n.kind, COALESCE(p.name,'-'), n.online, n.battery_percent, n.last_seen_at, n.state
         FROM nodes n JOIN gateway_pairs p ON p.id=n.pair_id
         WHERE n.kind='node-alert' AND n.archived_at IS NULL ORDER BY n.name",
    )
    .fetch_all(pool)
    .await?;
    let mut nodes: Vec<AlertNodeRow> = Vec::new();
    let mut padam_names: Vec<String> = Vec::new();
    let mut normal_names: Vec<String> = Vec::new();
    for (id, name, node_id, _kind, pair_name, _online, battery, last_seen, node_state) in rows {
        let ps = node_state.get("power_status").and_then(Value::as_i64);
        let (status_label, status_class) = match ps {
            Some(0) => {
                padam_names.push(node_id.clone());
                ("PLN Padam", "danger")
            }
            Some(1) => {
                normal_names.push(node_id.clone());
                ("PLN Normal", "ok")
            }
            _ => ("Belum ada data", "muted"),
        };
        let (battery_class_s, width) = battery_class(battery);
        nodes.push(AlertNodeRow {
            name,
            node_id,
            href: format!("/nodes/{id}"),
            pair_name,
            status_label,
            status_class,
            battery_text: battery
                .map(|b| format!("{b:.0}%"))
                .unwrap_or_else(|| "—".into()),
            battery_class: battery_class_s,
            battery_width: width,
            has_battery: battery.is_some(),
            last_seen: fmt_ago(last_seen),
        });
    }
    let (pln_label, pln_tone, pln_sub) = if !padam_names.is_empty() {
        let mut parts = vec![format!("Padam: {}", padam_names.join(", "))];
        if !normal_names.is_empty() {
            parts.push(format!("Normal: {}", normal_names.join(", ")));
        }
        ("POWER OFF", "danger", parts.join(" · "))
    } else if !normal_names.is_empty() {
        (
            "POWER ON",
            "ok",
            format!("PLN normal: {}", normal_names.join(", ")),
        )
    } else {
        (
            "TIDAK ADA DATA",
            "muted",
            "Belum ada laporan node alert".to_string(),
        )
    };

    let panel_online = selected_meta.map(|r| r.online).unwrap_or(false);
    let panel_last_seen = selected_meta
        .map(|r| fmt_ago(r.last_seen_at))
        .unwrap_or_else(|| "—".into());
    let panel_capacity = selected_meta
        .map(|r| format!("{:.0} kVA", r.capacity_kva.unwrap_or(33.0)))
        .unwrap_or_else(|| "—".into());
    let failure = selected_meta
        .map(|r| r.state.get("power_failure").and_then(Value::as_bool) == Some(true))
        .unwrap_or(false);
    let (panel_power_label, panel_power_class, panel_power_detail) = if failure {
        let detail = selected_meta
            .and_then(|r| r.state.get("power_outage_since"))
            .and_then(Value::as_i64)
            .map(|since| {
                format!(
                    "Lampu mati · sudah {}",
                    crate::telegram::format_duration(Utc::now().timestamp() - since)
                )
            })
            .unwrap_or_else(|| "Lampu mati / data tegangan tidak terkirim".into());
        ("LAMPU MATI / POWER FAILURE", "danger", detail)
    } else {
        ("Normal", "ok", "Tegangan & telemetri normal".to_string())
    };
    let grafana_url = selected_meta.map(|r| {
        build_grafana_url(
            &state,
            &selected_bucket,
            &r.site_slug,
            &r.pair_slug,
            &r.node_id,
            r.capacity_kva,
            r.tariff,
        )
    });
    let selected_range_note = format!(
        "Periode {} · bucket {} · data panel_data_v2 (site {} / panel {})",
        range_label, selected_bucket, selected_site, selected_panel
    );
    let dashboard = build_monitoring(MonitoringInputs {
        raw_series: &raw_series,
        energy_raw: &energy_raw,
        power_status: &power_status,
        capacity_kva: capacity,
        tariff,
        range_minutes,
        pln_label: pln_label.to_string(),
        pln_tone,
        pln_sub,
    });

    render(MonitoringTemplate {
        user: (&auth).into(),
        active: "monitoring",
        page_title: "Monitoring",
        notice,
        error,
        has_profile,
        profile_name,
        active_bucket,
        selected_bucket,
        buckets,
        query_error,
        has_panels: !panels.is_empty(),
        panels,
        selected_panel,
        selected_panel_label,
        selected_site,
        selected_gateway,
        range_options,
        selected_range_label: range_label,
        selected_range_note,
        grafana_url,
        panel_online,
        panel_last_seen,
        panel_capacity,
        panel_power_label,
        panel_power_class,
        panel_power_detail,
        dashboard,
        has_nodes: !nodes.is_empty(),
        nodes,
        updated_at,
    })
}

// ============================================================================
// Gateways & Nodes list
// ============================================================================

#[derive(Template)]
#[template(path = "gateways.html")]
pub struct GatewaysTemplate {
    pub user: UserView,
    pub active: &'static str,
    pub page_title: &'static str,
    pub notice: Option<String>,
    pub error: Option<String>,
    pub pairs: Vec<PairView>,
    pub has_pairs: bool,
    pub pair_count: usize,
    pub mqtt_connected: bool,
    pub mqtt_detail: String,
    pub mqtt_profile: String,
    pub is_admin: bool,
}

pub async fn get_gateways(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<FlashQuery>,
) -> Result<Html<String>, AppError> {
    let auth = require_page(&state.pool, &headers).await?;
    let (notice, error) = flash(&q);
    let pairs = load_topology(&state.pool).await?;
    let mqtt = state.mqtt.snapshot().await;
    let pair_count = pairs.len();
    render(GatewaysTemplate {
        user: (&auth).into(),
        active: "gateways",
        page_title: "Gateway",
        notice,
        error,
        has_pairs: !pairs.is_empty(),
        pairs,
        pair_count,
        mqtt_connected: mqtt.connected,
        mqtt_detail: mqtt.detail.clone(),
        mqtt_profile: mqtt
            .profile_name
            .unwrap_or_else(|| "Belum ada profil".into()),
        is_admin: auth.is_admin(),
    })
}

#[derive(Debug, Clone)]
pub struct NodeListRow {
    pub id: String,
    pub href: String,
    pub name: String,
    pub node_id: String,
    pub kind_label: &'static str,
    pub kind_short: &'static str,
    pub kind: String,
    pub pair_name: String,
    pub site_name: String,
    pub online: bool,
    pub status_label: &'static str,
    pub badge_class: &'static str,
    pub firmware: String,
    pub config_revision: i32,
    pub last_seen_short: String,
    pub mac: String,
    pub hardware: String,
    pub battery_text: String,
    pub battery_class: &'static str,
    pub battery_width: i32,
    pub has_battery: bool,
    pub power_label: &'static str,
    pub power_class: &'static str,
    pub has_power: bool,
    pub panel_id_text: String,
    pub has_panel_meta: bool,
    pub grafana_url: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PairOption {
    pub id: String,
    pub label: String,
}

#[derive(Template)]
#[template(path = "nodes.html")]
pub struct NodesTemplate {
    pub user: UserView,
    pub active: &'static str,
    pub page_title: &'static str,
    pub notice: Option<String>,
    pub error: Option<String>,
    pub nodes: Vec<NodeListRow>,
    pub has_nodes: bool,
    pub pairs: Vec<PairOption>,
    pub has_pairs: bool,
    pub is_admin: bool,
}

pub async fn get_nodes(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<FlashQuery>,
) -> Result<Html<String>, AppError> {
    let auth = require_page(&state.pool, &headers).await?;
    let (notice, error) = flash(&q);
    let rows: Vec<NodeRow> =
        sqlx::query_as("SELECT * FROM nodes WHERE archived_at IS NULL ORDER BY kind, name")
            .fetch_all(&state.pool)
            .await
            .map_err(|e| AppError::Internal(e.into()))?;
    // pair_id -> (pair name, pair slug, site name, site slug)
    let pairs: HashMap<Uuid, (String, String, String, String)> = {
        let ps: Vec<(Uuid, String, String, String, String)> = sqlx::query_as(
            "SELECT p.id, p.name, p.slug, s.name, s.slug FROM gateway_pairs p JOIN sites s ON s.id=p.site_id",
        )
        .fetch_all(&state.pool)
        .await?;
        ps.into_iter()
            .map(|(id, pn, pslug, sn, sslug)| (id, (pn, pslug, sn, sslug)))
            .collect()
    };
    let active_bucket = active_bucket_name(&state.pool).await;
    let mut nodes = Vec::new();
    for n in rows {
        let (pair_name, pair_slug, site_name, site_slug) = pairs
            .get(&n.pair_id)
            .cloned()
            .unwrap_or(("—".into(), "".into(), "—".into(), "".into()));
        let (status_label, badge_class) = online_badge(n.online);
        let (battery_class_s, width) = battery_class(n.battery_percent);
        let ps = n.state.get("power_status").and_then(Value::as_i64);
        let (power_label, power_class, has_power) = match ps {
            Some(0) => ("PLN Padam", "danger", true),
            Some(1) => ("PLN Normal", "ok", true),
            _ => ("—", "muted", false),
        };
        let is_panel = n.kind == "node-panel";
        let grafana_url = if is_panel {
            Some(build_grafana_url(
                &state,
                &active_bucket,
                &site_slug,
                &pair_slug,
                &n.node_id,
                n.capacity_kva,
                n.tariff,
            ))
        } else {
            None
        };
        nodes.push(NodeListRow {
            id: n.id.to_string(),
            href: format!("/nodes/{}", n.id),
            name: n.name,
            node_id: n.node_id,
            kind_label: kind_label(&n.kind),
            kind_short: kind_short(&n.kind),
            kind: n.kind.clone(),
            pair_name,
            site_name,
            online: n.online,
            status_label,
            badge_class,
            firmware: if n.firmware_version.is_empty() {
                "—".into()
            } else {
                n.firmware_version
            },
            config_revision: n.config_revision,
            last_seen_short: fmt_ago(n.last_seen_at),
            mac: n.mac.unwrap_or_else(|| "—".into()),
            hardware: n.hardware_model,
            battery_text: n
                .battery_percent
                .map(|b| format!("{b:.0}%"))
                .unwrap_or_else(|| "—".into()),
            battery_class: battery_class_s,
            battery_width: width,
            has_battery: n.battery_percent.is_some(),
            power_label,
            power_class,
            has_power,
            panel_id_text: n.panel_id.map(|v| format!("ID {v:02}")).unwrap_or_default(),
            has_panel_meta: is_panel && n.panel_id.is_some(),
            grafana_url,
        });
    }
    let pair_opts: Vec<PairOption> = pairs
        .iter()
        .map(|(id, (pname, _pslug, sname, _sslug))| PairOption {
            id: id.to_string(),
            label: format!("{pname} · {sname}"),
        })
        .collect();
    render(NodesTemplate {
        user: (&auth).into(),
        active: "nodes",
        page_title: "Node",
        notice,
        error,
        has_nodes: !nodes.is_empty(),
        nodes,
        has_pairs: !pair_opts.is_empty(),
        pairs: pair_opts,
        is_admin: auth.is_admin(),
    })
}

// ============================================================================
// Entity detail (gateway or node)
// ============================================================================

#[derive(Template)]
#[template(path = "entity_detail.html")]
pub struct EntityDetailTemplate {
    pub user: UserView,
    pub active: &'static str,
    pub page_title: String,
    pub notice: Option<String>,
    pub error: Option<String>,
    pub back_href: String,
    pub back_label: &'static str,
    pub entity_id: String,
    pub is_node: bool,
    pub entity_name: String,
    pub kind_label: &'static str,
    pub kind_short: &'static str,
    pub kind: String,
    pub pair_name: String,
    pub site_name: String,
    pub online: bool,
    pub status_label: &'static str,
    pub badge_class: &'static str,
    pub firmware: String,
    pub version_code: i64,
    pub config_revision: i32,
    pub hardware: String,
    pub mac: String,
    pub last_seen_full: String,
    pub last_seen_ago: String,
    pub has_battery: bool,
    pub battery_text: String,
    pub battery_class: &'static str,
    pub battery_width: i32,
    pub has_power: bool,
    pub power_label: &'static str,
    pub power_class: &'static str,
    pub state_pretty: String,
    pub action_url: String,
    pub fields: Vec<ConfigFieldView>,
    pub latest_config_rev: i32,
    pub config_pretty: String,
    pub assignments: Vec<ConfigView>,
    pub has_assignments: bool,
    pub local_only_note: &'static str,
    pub panel_id_input: String,
    pub capacity_kva_input: String,
    pub tariff_input: String,
    pub grafana_url: Option<String>,
}

async fn entity_assignments(pool: &PgPool, target_id: Uuid) -> anyhow::Result<Vec<ConfigView>> {
    let rows: Vec<DeviceConfigRow> = sqlx::query_as(
        "SELECT * FROM device_configs WHERE target_id=$1 ORDER BY created_at DESC LIMIT 20",
    )
    .bind(target_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .iter()
        .map(|c| config_view(c, redact_config(&c.config)))
        .collect())
}

pub async fn latest_plain_config(
    state: &AppState,
    target_id: Uuid,
    kind: DeviceKind,
) -> anyhow::Result<(i32, Value, String)> {
    // The editor starts from the last *applied* configuration (the device's
    // effective state), never from a rejected or rolled-back attempt.
    let latest: Option<DeviceConfigRow> = sqlx::query_as(
        "SELECT * FROM device_configs WHERE target_id=$1 AND target_kind=$2 AND status='applied' ORDER BY revision DESC LIMIT 1",
    )
    .bind(target_id)
    .bind(kind.as_str())
    .fetch_optional(&state.pool)
    .await?;
    match latest {
        Some(row) => {
            let plain = open_config(state, &row.config).unwrap_or_else(|_| row.config.clone());
            let pretty =
                serde_json::to_string_pretty(&redact_config(&row.config)).unwrap_or_default();
            Ok((row.revision, plain, pretty))
        }
        None => Ok((
            0,
            config_defaults(kind),
            "Belum ada konfigurasi yang pernah dikirim.".into(),
        )),
    }
}

const LOCAL_ONLY_NOTE: &str = "Pengaturan lokal-saja (tidak dapat diubah dari UI): kanal ESP-NOW, baud UART, identitas/MAC node, serta mode Ethernet/IP statis dan kredensial WiFi Gateway 2. Perubahan pengaturan tersebut dapat memutus komunikasi radio/serial/jaringan dan hanya dilakukan lewat provisioning USB.";

fn fmt_meta_num(v: f64) -> String {
    if v.fract() == 0.0 {
        format!("{v:.0}")
    } else {
        format!("{v}")
    }
}

async fn active_bucket_name(pool: &PgPool) -> String {
    sqlx::query_scalar::<_, String>("SELECT bucket FROM influx_profiles WHERE is_active LIMIT 1")
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| "powermeter-bucket".to_string())
}

/// Dedicated UI-managed dashboards exist for PANEL-02..PANEL-11
/// (`<base_uid>-panel-02` ...). PANEL-01 keeps the original `gedungCv3` UID;
/// any other panel ID falls back to the shared dashboard with `var-panel`.
fn panel_dashboard_target(base_uid: &str, base_slug: &str, panel_key: &str) -> (String, String) {
    let Some(rest) = panel_key.strip_prefix("PANEL-") else {
        return (base_uid.to_string(), base_slug.to_string());
    };
    let Ok(number) = rest.parse::<u32>() else {
        return (base_uid.to_string(), base_slug.to_string());
    };
    if !(2..=11).contains(&number) {
        return (base_uid.to_string(), base_slug.to_string());
    }
    let suffix = format!("{number:02}");
    (
        format!("{base_uid}-panel-{suffix}"),
        format!("{base_slug}-panel-{suffix}"),
    )
}

fn build_grafana_url(
    state: &AppState,
    bucket: &str,
    site_slug: &str,
    _gateway_slug: &str,
    panel_key: &str,
    capacity_kva: Option<f64>,
    tariff: Option<f64>,
) -> String {
    let cap = capacity_kva.unwrap_or(33.0);
    let tar = tariff.unwrap_or(1444.7);
    let (dash_uid, dash_slug) = panel_dashboard_target(
        &state.cfg.grafana_panel_dashboard_uid,
        &state.cfg.grafana_panel_dashboard_slug,
        panel_key,
    );
    format!(
        "{}/d/{}/{}?orgId=1&from=now-2d&to=now&timezone=Asia%2FJakarta&var-ds={}&var-bucket={}&var-site={}&var-panel={}&var-capacity_kva={}&var-tariff={}&var-gap_s=30&refresh=30s",
        state.cfg.grafana_public_url,
        urlencoding::encode(&dash_uid),
        urlencoding::encode(&dash_slug),
        urlencoding::encode(&state.cfg.grafana_influx_ds_uid),
        urlencoding::encode(bucket),
        urlencoding::encode(site_slug),
        urlencoding::encode(panel_key),
        fmt_meta_num(cap),
        fmt_meta_num(tar),
    )
}

pub async fn get_gateway_detail(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<FlashQuery>,
) -> Result<Html<String>, AppError> {
    let auth = require_page(&state.pool, &headers).await?;
    let (notice, error) = flash(&q);
    let row: Option<GatewayRow> = sqlx::query_as("SELECT * FROM gateways WHERE id=$1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await?;
    let Some(g) = row else {
        return Err(AppError::NotFound("Gateway tidak ditemukan.".into()));
    };
    let labels: Option<(String, String)> = sqlx::query_as(
        "SELECT p.name, s.name FROM gateway_pairs p JOIN sites s ON s.id=p.site_id WHERE p.id=$1",
    )
    .bind(g.pair_id)
    .fetch_optional(&state.pool)
    .await?;
    let (pair_name, site_name) = labels.unwrap_or(("—".into(), "—".into()));
    let kind = if g.role == "uplink" {
        DeviceKind::GatewayUplink
    } else {
        DeviceKind::GatewayRadio
    };
    let (latest_config_rev, mut plain, config_pretty) =
        latest_plain_config(&state, id, kind).await?;
    if kind == DeviceKind::GatewayRadio && latest_config_rev == 0 {
        // Seed the allowlist with enrolled node MACs so the first apply does not
        // silently start from an empty peer list.
        let macs: Vec<(Option<String>,)> = sqlx::query_as(
            "SELECT mac FROM nodes WHERE pair_id=$1 AND archived_at IS NULL AND mac IS NOT NULL",
        )
        .bind(g.pair_id)
        .fetch_all(&state.pool)
        .await?;
        if let Some(obj) = plain.as_object_mut() {
            obj.insert(
                "peer_allowlist".into(),
                Value::Array(
                    macs.into_iter()
                        .filter_map(|m| m.0)
                        .map(Value::String)
                        .collect(),
                ),
            );
        }
    }
    let fields = config_fields(kind, &plain);
    let assignments = entity_assignments(&state.pool, id).await?;
    let (status_label, badge_class) = online_badge(g.online);
    render(EntityDetailTemplate {
        user: (&auth).into(),
        active: "gateways",
        page_title: g.name.clone(),
        notice,
        error,
        back_href: "/gateways".into(),
        back_label: "Kembali ke Gateway",
        entity_id: g.id.to_string(),
        is_node: false,
        entity_name: g.name.clone(),
        kind_label: kind.label(),
        kind_short: kind_short(kind.as_str()),
        kind: kind.as_str().to_string(),
        pair_name,
        site_name,
        online: g.online,
        status_label,
        badge_class,
        firmware: if g.firmware_version.is_empty() {
            "—".into()
        } else {
            g.firmware_version
        },
        version_code: g.version_code,
        config_revision: g.config_revision,
        hardware: g.hardware_model,
        mac: g.mac.unwrap_or_else(|| "—".into()),
        last_seen_full: fmt_wib(g.last_seen_at),
        last_seen_ago: fmt_ago(g.last_seen_at),
        has_battery: false,
        battery_text: "—".into(),
        battery_class: "muted",
        battery_width: 0,
        has_power: false,
        power_label: "—",
        power_class: "muted",
        state_pretty: state_pretty(&g.state),
        action_url: format!("/gateways/{}/config", g.id),
        fields,
        latest_config_rev,
        config_pretty,
        has_assignments: !assignments.is_empty(),
        assignments,
        local_only_note: LOCAL_ONLY_NOTE,
        panel_id_input: String::new(),
        capacity_kva_input: String::new(),
        tariff_input: String::new(),
        grafana_url: None,
    })
}

pub async fn get_node_detail(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<FlashQuery>,
) -> Result<Html<String>, AppError> {
    let auth = require_page(&state.pool, &headers).await?;
    let (notice, error) = flash(&q);
    let row: Option<NodeRow> = sqlx::query_as("SELECT * FROM nodes WHERE id=$1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await?;
    let Some(n) = row else {
        return Err(AppError::NotFound("Node tidak ditemukan.".into()));
    };
    let labels: Option<(String, String, String, String)> = sqlx::query_as(
        "SELECT p.name, s.name, s.slug, p.slug FROM gateway_pairs p JOIN sites s ON s.id=p.site_id WHERE p.id=$1",
    )
    .bind(n.pair_id)
    .fetch_optional(&state.pool)
    .await?;
    let (pair_name, site_name, site_slug, gateway_slug) =
        labels.unwrap_or(("—".into(), "—".into(), "".into(), "".into()));
    let kind = if n.kind == "node-panel" {
        DeviceKind::NodePanel
    } else {
        DeviceKind::NodeAlert
    };
    let (latest_config_rev, plain, config_pretty) = latest_plain_config(&state, id, kind).await?;
    let fields = config_fields(kind, &plain);
    let assignments = entity_assignments(&state.pool, id).await?;
    let (status_label, badge_class) = online_badge(n.online);
    let (bclass, bwidth) = battery_class(n.battery_percent);
    let ps = n.state.get("power_status").and_then(Value::as_i64);
    let (power_label, power_class, has_power) = match ps {
        Some(0) => ("PLN Padam", "danger", true),
        Some(1) => ("PLN Normal", "ok", true),
        _ => ("Belum ada data", "muted", false),
    };
    let active_bucket = active_bucket_name(&state.pool).await;
    let grafana_url = if n.kind == "node-panel" && n.archived_at.is_none() {
        Some(build_grafana_url(
            &state,
            &active_bucket,
            &site_slug,
            &gateway_slug,
            &n.node_id,
            n.capacity_kva,
            n.tariff,
        ))
    } else {
        None
    };
    render(EntityDetailTemplate {
        user: (&auth).into(),
        active: "nodes",
        page_title: n.name.clone(),
        notice,
        error,
        back_href: "/nodes".into(),
        back_label: "Kembali ke Node",
        entity_id: n.id.to_string(),
        is_node: true,
        entity_name: n.name.clone(),
        kind_label: kind.label(),
        kind_short: kind_short(kind.as_str()),
        kind: kind.as_str().to_string(),
        pair_name,
        site_name,
        online: n.online,
        status_label,
        badge_class,
        firmware: if n.firmware_version.is_empty() {
            "—".into()
        } else {
            n.firmware_version
        },
        version_code: n.version_code,
        config_revision: n.config_revision,
        hardware: n.hardware_model,
        mac: n.mac.unwrap_or_else(|| "—".into()),
        last_seen_full: fmt_wib(n.last_seen_at),
        last_seen_ago: fmt_ago(n.last_seen_at),
        has_battery: n.battery_percent.is_some(),
        battery_text: n
            .battery_percent
            .map(|b| format!("{b:.0}%"))
            .unwrap_or_else(|| "—".into()),
        battery_class: bclass,
        battery_width: bwidth,
        has_power,
        power_label,
        power_class,
        state_pretty: state_pretty(&n.state),
        action_url: format!("/nodes/{}/config", n.id),
        fields,
        latest_config_rev,
        config_pretty,
        has_assignments: !assignments.is_empty(),
        assignments,
        local_only_note: LOCAL_ONLY_NOTE,
        panel_id_input: n.panel_id.map(|v| v.to_string()).unwrap_or_default(),
        capacity_kva_input: n.capacity_kva.map(fmt_meta_num).unwrap_or_default(),
        tariff_input: n.tariff.map(fmt_meta_num).unwrap_or_default(),
        grafana_url,
    })
}

// ============================================================================
// MQTT settings
// ============================================================================

#[derive(Debug, Clone, Default)]
pub struct MqttFormView {
    pub name: String,
    pub host: String,
    pub port: String,
    pub tls: bool,
    pub client_id: String,
    pub username: String,
    pub has_password: bool,
    pub keepalive_secs: String,
    pub clean_session: bool,
    pub legacy_topics: bool,
    pub from_note: Option<String>,
    pub base_id: String,
}

#[derive(Debug, Clone)]
pub struct MqttProfileView {
    pub id: String,
    pub name: String,
    pub host: String,
    pub port: i32,
    pub tls_text: &'static str,
    pub username: String,
    pub has_password: bool,
    pub client_id: String,
    pub keepalive: i32,
    pub clean_session: bool,
    pub legacy_topics: bool,
    pub is_active: bool,
    pub active_badge: &'static str,
    pub active_class: &'static str,
    pub created: String,
    pub from_href: String,
}

#[derive(Template)]
#[template(path = "settings_mqtt.html")]
pub struct SettingsMqttTemplate {
    pub user: UserView,
    pub active: &'static str,
    pub page_title: &'static str,
    pub notice: Option<String>,
    pub error: Option<String>,
    pub mqtt_connected: bool,
    pub mqtt_detail: String,
    pub mqtt_profile: String,
    pub mqtt_host: String,
    pub mqtt_last_error: Option<String>,
    pub mqtt_last_change: String,
    pub mqtt_reconnects: u64,
    pub mqtt_last_message: String,
    pub profiles: Vec<MqttProfileView>,
    pub has_profiles: bool,
    pub form: MqttFormView,
    pub is_admin: bool,
}

#[derive(Debug, Deserialize)]
pub struct FromQuery {
    #[serde(default)]
    pub notice: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub from: Option<Uuid>,
}

pub async fn get_settings_mqtt(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<FromQuery>,
) -> Result<Html<String>, AppError> {
    let auth = require_page(&state.pool, &headers).await?;
    let (notice, error) = (
        q.notice.as_ref().map(|s| truncate(s, 600)),
        q.error.as_ref().map(|s| truncate(s, 600)),
    );
    let rows: Vec<MqttProfileRow> =
        sqlx::query_as("SELECT * FROM mqtt_profiles ORDER BY created_at DESC")
            .fetch_all(&state.pool)
            .await?;
    let profiles: Vec<MqttProfileView> = rows
        .iter()
        .map(|p| MqttProfileView {
            id: p.id.to_string(),
            name: p.name.clone(),
            host: p.host.clone(),
            port: p.port,
            tls_text: if p.tls { "TLS" } else { "TCP" },
            username: p.username.clone().unwrap_or_else(|| "—".into()),
            has_password: p
                .password_enc
                .as_deref()
                .map(|s| !s.is_empty())
                .unwrap_or(false),
            client_id: if p.client_id.is_empty() {
                format!("powerd-backend-{}", &p.id.simple().to_string()[..8])
            } else {
                p.client_id.clone()
            },
            keepalive: p.keepalive_secs,
            clean_session: p.clean_session,
            legacy_topics: p.legacy_topics,
            is_active: p.is_active,
            active_badge: if p.is_active { "Aktif" } else { "Cadangan" },
            active_class: if p.is_active { "ok" } else { "muted" },
            created: fmt_wib(Some(p.created_at)),
            from_href: format!("/settings/mqtt?from={}", p.id),
        })
        .collect();

    let form = match q.from.and_then(|id| rows.iter().find(|p| p.id == id)) {
        Some(p) => MqttFormView {
            name: format!("{} (revisi)", p.name),
            host: p.host.clone(),
            port: p.port.to_string(),
            tls: p.tls,
            client_id: p.client_id.clone(),
            username: p.username.clone().unwrap_or_default(),
            has_password: p.password_enc.as_deref().map(|s| !s.is_empty()).unwrap_or(false),
            keepalive_secs: p.keepalive_secs.to_string(),
            clean_session: p.clean_session,
            legacy_topics: p.legacy_topics,
            base_id: p.id.to_string(),
            from_note: Some(format!("Formulir diisi dari profil '{}'. Password lama tidak pernah ditampilkan; kosongkan untuk mempertahankan.", p.name)),
        },
        None => MqttFormView {
            port: "1883".into(),
            keepalive_secs: "60".into(),
            legacy_topics: true,
            base_id: String::new(),
            ..Default::default()
        },
    };
    let mqtt = state.mqtt.snapshot().await;
    render(SettingsMqttTemplate {
        user: (&auth).into(),
        active: "settings_mqtt",
        page_title: "Koneksi MQTT",
        notice,
        error,
        mqtt_connected: mqtt.connected,
        mqtt_detail: mqtt.detail.clone(),
        mqtt_profile: mqtt
            .profile_name
            .clone()
            .unwrap_or_else(|| "Belum ada profil".into()),
        mqtt_host: mqtt
            .host
            .map(|h| format!("{}:{}", h, mqtt.port.unwrap_or(0)))
            .unwrap_or_else(|| "—".into()),
        mqtt_last_error: mqtt.last_error.clone(),
        mqtt_last_change: fmt_wib(mqtt.last_change),
        mqtt_reconnects: mqtt.reconnects,
        mqtt_last_message: fmt_ago(mqtt.last_message_at),
        has_profiles: !profiles.is_empty(),
        profiles,
        form,
        is_admin: auth.is_admin(),
    })
}

// ============================================================================
// InfluxDB settings
// ============================================================================

#[derive(Debug, Clone, Default)]
pub struct InfluxFormView {
    pub name: String,
    pub url: String,
    pub org: String,
    pub bucket: String,
    pub timeout_ms: String,
    pub batch_size: String,
    pub has_token_placeholder: bool,
    pub from_note: Option<String>,
}

#[derive(Debug, Clone)]
pub struct InfluxProfileView {
    pub id: String,
    pub name: String,
    pub url: String,
    pub org: String,
    pub bucket: String,
    pub is_active: bool,
    pub active_badge: &'static str,
    pub active_class: &'static str,
    pub created: String,
    pub from_href: String,
}

#[derive(Debug, Clone)]
pub struct BucketView {
    pub name: String,
    pub retention_text: String,
    pub is_write_target: bool,
}

#[derive(Template)]
#[template(path = "settings_influx.html")]
pub struct SettingsInfluxTemplate {
    pub user: UserView,
    pub active: &'static str,
    pub page_title: &'static str,
    pub notice: Option<String>,
    pub error: Option<String>,
    pub profiles: Vec<InfluxProfileView>,
    pub has_profiles: bool,
    pub form: InfluxFormView,
    pub active_name: Option<String>,
    pub active_bucket: Option<String>,
    pub has_active: bool,
    pub bucket_error: Option<String>,
    pub buckets: Vec<BucketView>,
    pub has_buckets: bool,
    pub outbox_total: i64,
    pub outbox_alert: i64,
    pub outbox_oldest: Option<String>,
    pub outbox_last_error: Option<String>,
    pub pending_switch: Option<String>,
    pub panel_dual_write: bool,
    pub is_admin: bool,
}

pub async fn get_settings_influx(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<FromQuery>,
) -> Result<Html<String>, AppError> {
    let auth = require_page(&state.pool, &headers).await?;
    let (notice, error) = (
        q.notice.as_ref().map(|s| truncate(s, 600)),
        q.error.as_ref().map(|s| truncate(s, 600)),
    );
    let rows: Vec<InfluxProfileRow> =
        sqlx::query_as("SELECT * FROM influx_profiles ORDER BY created_at DESC")
            .fetch_all(&state.pool)
            .await?;
    let profiles: Vec<InfluxProfileView> = rows
        .iter()
        .map(|p| InfluxProfileView {
            id: p.id.to_string(),
            name: p.name.clone(),
            url: p.url.clone(),
            org: p.org.clone(),
            bucket: p.bucket.clone(),
            is_active: p.is_active,
            active_badge: if p.is_active { "Aktif" } else { "Cadangan" },
            active_class: if p.is_active { "ok" } else { "muted" },
            created: fmt_wib(Some(p.created_at)),
            from_href: format!("/settings/influx?from={}", p.id),
        })
        .collect();
    let active = rows.iter().find(|p| p.is_active);
    let mut buckets = Vec::new();
    let mut bucket_error = None;
    if let Some(a) = active {
        let token = state
            .keys
            .decrypt_secret(Some(&a.token_enc))
            .unwrap_or_default();
        let creds = InfluxCredentials {
            url: a.url.clone(),
            org: a.org.clone(),
            token,
            timeout_ms: 10_000,
        };
        match list_buckets(&state.http, &creds).await {
            Ok((_, list)) => {
                buckets = list
                    .into_iter()
                    .map(|b| BucketView {
                        is_write_target: b.name == a.bucket,
                        name: b.name,
                        retention_text: match b.retention_seconds {
                            Some(s) if s > 0 => format!("Retensi {} hari", s / 86_400),
                            _ => "Retensi tak terbatas".into(),
                        },
                    })
                    .collect();
            }
            Err(e) => bucket_error = Some(e),
        }
    }
    let form = match q.from.and_then(|id| rows.iter().find(|p| p.id == id)) {
        Some(p) => InfluxFormView {
            name: format!("{} (revisi)", p.name),
            url: p.url.clone(),
            org: p.org.clone(),
            bucket: p.bucket.clone(),
            timeout_ms: p.timeout_ms.to_string(),
            batch_size: p.batch_size.to_string(),
            has_token_placeholder: true,
            from_note: Some(format!("Formulir diisi dari profil '{}'. Token tidak pernah ditampilkan; isi token baru untuk membuat revisi.", p.name)),
        },
        None => InfluxFormView {
            org: "powermeter-org".into(),
            timeout_ms: "10000".into(),
            batch_size: "200".into(),
            ..Default::default()
        },
    };
    let (outbox_total, outbox_alert, outbox_oldest): (i64, i64, Option<DateTime<Utc>>) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER (WHERE kind='alert'), min(created_at) FROM telemetry_outbox",
    )
    .fetch_one(&state.pool)
    .await?;
    let outbox_last_error: Option<String> = sqlx::query_scalar(
        "SELECT last_error FROM telemetry_outbox WHERE last_error IS NOT NULL ORDER BY id DESC LIMIT 1",
    )
    .fetch_optional(&state.pool)
    .await?;
    let pending_switch: Option<String> = sqlx::query_scalar(
        "SELECT i.name FROM settings s JOIN influx_profiles i ON i.id::text = s.value->>'profile_id' WHERE s.key='influx_pending_activate' LIMIT 1",
    )
    .fetch_optional(&state.pool)
    .await?;
    let panel_dual_write = match db::setting_str(&state.pool, "panel_dual_write").await {
        Ok(Some(v)) => v != "false",
        _ => true,
    };
    render(SettingsInfluxTemplate {
        user: (&auth).into(),
        active: "settings_influx",
        page_title: "InfluxDB & Bucket",
        notice,
        error,
        has_profiles: !profiles.is_empty(),
        profiles,
        form,
        active_name: active.map(|p| p.name.clone()),
        active_bucket: active.map(|p| p.bucket.clone()),
        has_active: active.is_some(),
        bucket_error,
        has_buckets: !buckets.is_empty(),
        buckets,
        outbox_total,
        outbox_alert,
        outbox_oldest: outbox_oldest.map(|d| fmt_wib(Some(d))),
        outbox_last_error,
        pending_switch,
        panel_dual_write,
        is_admin: auth.is_admin(),
    })
}

// ============================================================================
// Telegram bot settings
// ============================================================================

#[derive(Debug, Clone)]
pub struct TelegramEventView {
    pub created: String,
    pub kind_label: &'static str,
    pub kind_class: &'static str,
    pub chat_id: String,
    pub ok: bool,
    pub status_label: &'static str,
    pub status_class: &'static str,
    pub detail: String,
}

fn telegram_event_kind(kind: &str) -> (&'static str, &'static str) {
    match kind {
        "outage" => ("Pemadaman listrik", "danger"),
        "outage_restore" => ("Listrik kembali", "ok"),
        "power_failure" => ("Power failure / lampu mati", "danger"),
        "power_restore" => ("Nyala kembali (panel)", "ok"),
        "test" => ("Pesan uji", "info"),
        "command" => ("Perintah chat", "info"),
        _ => ("Notifikasi", "muted"),
    }
}

#[derive(Template)]
#[template(path = "settings_telegram.html")]
pub struct SettingsTelegramTemplate {
    pub user: UserView,
    pub active: &'static str,
    pub page_title: &'static str,
    pub notice: Option<String>,
    pub error: Option<String>,
    pub enabled: bool,
    pub has_token: bool,
    pub bot_username: String,
    pub chat_ids: String,
    pub notify_outage: bool,
    pub notify_power_failure: bool,
    pub notify_restore: bool,
    pub status_label: &'static str,
    pub status_class: &'static str,
    pub status_detail: String,
    pub last_checked_at: String,
    pub updated_at: String,
    pub events: Vec<TelegramEventView>,
    pub has_events: bool,
    pub is_admin: bool,
}

pub async fn get_settings_telegram(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<FlashQuery>,
) -> Result<Html<String>, AppError> {
    let auth = require_page(&state.pool, &headers).await?;
    let (notice, error) = flash(&q);
    let cfg = crate::telegram::load_config(&state.pool).await?;
    type TelegramEventRow = (String, String, bool, String, DateTime<Utc>);
    let rows: Vec<TelegramEventRow> = sqlx::query_as(
        "SELECT kind, chat_id, ok, detail, created_at FROM telegram_events ORDER BY id DESC LIMIT 30",
    )
    .fetch_all(&state.pool)
    .await?;
    let events: Vec<TelegramEventView> = rows
        .into_iter()
        .map(|(kind, chat_id, ok, detail, created_at)| {
            let (kind_label, kind_class) = telegram_event_kind(&kind);
            TelegramEventView {
                created: fmt_wib(Some(created_at)),
                kind_label,
                kind_class,
                chat_id: if chat_id.is_empty() {
                    "—".into()
                } else {
                    chat_id
                },
                ok,
                status_label: if ok { "Terkirim" } else { "Gagal" },
                status_class: if ok { "ok" } else { "danger" },
                detail: truncate(&detail, 220),
            }
        })
        .collect();
    let has_token = !cfg.token_enc.is_empty();
    let (status_label, status_class, status_detail) = if !cfg.enabled {
        (
            "Nonaktif",
            "muted",
            "Bot dinonaktifkan. Aktifkan untuk mulai polling perintah dan mengirim alert."
                .to_string(),
        )
    } else if !has_token {
        (
            "Belum ada token",
            "warn",
            "Isi token bot dari BotFather lalu simpan untuk menghubungkan.".to_string(),
        )
    } else if let Some(err) = &cfg.last_error {
        ("Error", "danger", truncate(err, 240))
    } else if cfg.last_checked_at.is_some() {
        let bot = if cfg.bot_username.is_empty() {
            "bot".to_string()
        } else {
            format!("@{}", cfg.bot_username)
        };
        (
            "Terhubung",
            "ok",
            format!("Bot {bot} aktif dan melakukan polling pesan/command."),
        )
    } else {
        (
            "Menunggu koneksi",
            "warn",
            "Pengaturan tersimpan; worker akan menghubungi Telegram pada siklus berikutnya."
                .to_string(),
        )
    };
    render(SettingsTelegramTemplate {
        user: (&auth).into(),
        active: "settings_telegram",
        page_title: "Bot Telegram",
        notice,
        error,
        enabled: cfg.enabled,
        has_token,
        bot_username: cfg.bot_username.clone(),
        chat_ids: cfg.chat_ids.clone(),
        notify_outage: cfg.notify_outage,
        notify_power_failure: cfg.notify_power_failure,
        notify_restore: cfg.notify_restore,
        status_label,
        status_class,
        status_detail,
        last_checked_at: fmt_wib(cfg.last_checked_at),
        updated_at: fmt_wib(Some(cfg.updated_at)),
        has_events: !events.is_empty(),
        events,
        is_admin: auth.is_admin(),
    })
}

// ============================================================================
// Firmware / OTA
// ============================================================================

#[derive(Debug, Clone)]
pub struct TargetOption {
    pub value: String,
    pub label: String,
}

#[derive(Template)]
#[template(path = "firmware.html")]
pub struct FirmwareTemplate {
    pub user: UserView,
    pub active: &'static str,
    pub page_title: &'static str,
    pub notice: Option<String>,
    pub error: Option<String>,
    pub artifacts: Vec<ArtifactView>,
    pub has_artifacts: bool,
    pub released: Vec<ArtifactView>,
    pub has_released: bool,
    pub targets: Vec<TargetOption>,
    pub has_targets: bool,
    pub jobs: Vec<JobView>,
    pub has_jobs: bool,
    pub is_admin: bool,
    pub key_id: String,
    pub public_key: String,
}

pub async fn get_firmware(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<FlashQuery>,
) -> Result<Html<String>, AppError> {
    let auth = require_page(&state.pool, &headers).await?;
    let (notice, error) = flash(&q);
    let rows: Vec<FirmwareArtifactRow> =
        sqlx::query_as("SELECT * FROM firmware_artifacts ORDER BY created_at DESC LIMIT 100")
            .fetch_all(&state.pool)
            .await?;
    let artifacts: Vec<ArtifactView> = rows.iter().map(artifact_view).collect();
    let released: Vec<ArtifactView> = artifacts
        .iter()
        .filter(|a| a.status == "released")
        .cloned()
        .collect();

    let mut targets = Vec::new();
    let gws: Vec<(Uuid, String, Uuid, String, String)> = sqlx::query_as(
        "SELECT g.id, g.name, p.id, p.name, g.role FROM gateways g JOIN gateway_pairs p ON p.id=g.pair_id ORDER BY p.name, g.role",
    )
    .fetch_all(&state.pool)
    .await?;
    for (id, name, pair_id, pair_name, role) in gws {
        let kind = if role == "uplink" {
            DeviceKind::GatewayUplink
        } else {
            DeviceKind::GatewayRadio
        };
        targets.push(TargetOption {
            value: format!("{}|{}|{}|{}", kind.as_str(), id, pair_id, name),
            label: format!("{} · {} ({})", kind_short(kind.as_str()), name, pair_name),
        });
    }
    let nds: Vec<(Uuid, String, Uuid, String, String)> = sqlx::query_as(
        "SELECT n.id, n.name, p.id, p.name, n.kind FROM nodes n JOIN gateway_pairs p ON p.id=n.pair_id WHERE n.archived_at IS NULL ORDER BY p.name, n.kind, n.name",
    )
    .fetch_all(&state.pool)
    .await?;
    for (id, name, pair_id, pair_name, kind) in nds {
        targets.push(TargetOption {
            value: format!("{}|{}|{}|{}", kind, id, pair_id, name),
            label: format!("{} · {} ({})", kind_short(&kind), name, pair_name),
        });
    }
    let jobs = load_job_views(&state.pool, 10).await?;
    render(FirmwareTemplate {
        user: (&auth).into(),
        active: "firmware",
        page_title: "Firmware & OTA",
        notice,
        error,
        has_artifacts: !artifacts.is_empty(),
        artifacts,
        has_released: !released.is_empty(),
        released,
        has_targets: !targets.is_empty(),
        targets,
        has_jobs: !jobs.is_empty(),
        jobs,
        is_admin: auth.is_admin(),
        key_id: state.keys.ota_key_id.clone(),
        public_key: state.keys.ota_public_hex.clone(),
    })
}

#[derive(Template)]
#[template(path = "ota_list.html")]
pub struct OtaListTemplate {
    pub user: UserView,
    pub active: &'static str,
    pub page_title: &'static str,
    pub notice: Option<String>,
    pub error: Option<String>,
    pub jobs: Vec<JobView>,
    pub has_jobs: bool,
}

pub async fn get_ota_list(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<FlashQuery>,
) -> Result<Html<String>, AppError> {
    let auth = require_page(&state.pool, &headers).await?;
    let (notice, error) = flash(&q);
    let jobs = load_job_views(&state.pool, 100).await?;
    render(OtaListTemplate {
        user: (&auth).into(),
        active: "ota",
        page_title: "Riwayat OTA",
        notice,
        error,
        has_jobs: !jobs.is_empty(),
        jobs,
    })
}

#[derive(Debug, Clone)]
pub struct OtaEventView {
    pub state: String,
    pub state_label: &'static str,
    pub badge_class: &'static str,
    pub message: String,
    pub created: String,
}

#[derive(Template)]
#[template(path = "ota_detail.html")]
pub struct OtaDetailTemplate {
    pub user: UserView,
    pub active: &'static str,
    pub page_title: String,
    pub notice: Option<String>,
    pub error: Option<String>,
    pub job: JobView,
    pub artifact: ArtifactView,
    pub deployment_name: String,
    pub deployment_status_label: &'static str,
    pub deployment_badge_class: &'static str,
    pub max_attempts: i32,
    pub failure_threshold: i32,
    pub events: Vec<OtaEventView>,
    pub has_events: bool,
    pub manifest_pretty: String,
    pub target_id: String,
    pub pair_id: String,
    pub is_admin: bool,
    pub active_state: String,
}

pub async fn get_ota_detail(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<FlashQuery>,
) -> Result<Html<String>, AppError> {
    let auth = require_page(&state.pool, &headers).await?;
    let (notice, error) = flash(&q);
    let row: Option<OtaJobRow> = sqlx::query_as("SELECT * FROM ota_jobs WHERE id=$1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await?;
    let Some(job) = row else {
        return Err(AppError::NotFound("Job OTA tidak ditemukan.".into()));
    };
    let artifact =
        sqlx::query_as::<_, FirmwareArtifactRow>("SELECT * FROM firmware_artifacts WHERE id=$1")
            .bind(job.artifact_id)
            .fetch_one(&state.pool)
            .await?;
    let dep: Option<OtaDeploymentRow> = sqlx::query_as("SELECT * FROM ota_deployments WHERE id=$1")
        .bind(job.deployment_id)
        .fetch_optional(&state.pool)
        .await?;
    let pair_name: Option<String> =
        sqlx::query_scalar("SELECT name FROM gateway_pairs WHERE id=$1")
            .bind(job.pair_id)
            .fetch_optional(&state.pool)
            .await?;
    let job_view = job_view(&job, &artifact.version, pair_name.as_deref().unwrap_or("-"));
    let artifact_view = artifact_view(&artifact);
    let events: Vec<(String, String, DateTime<Utc>)> = sqlx::query_as(
        "SELECT state, message, created_at FROM ota_job_events WHERE job_id=$1 ORDER BY id DESC LIMIT 100",
    )
    .bind(id)
    .fetch_all(&state.pool)
    .await?;
    let events: Vec<OtaEventView> = events
        .into_iter()
        .map(|(state, message, created_at)| {
            let st = power_core::ota::OtaState::parse(&state)
                .unwrap_or(power_core::ota::OtaState::Failed);
            OtaEventView {
                state,
                state_label: st.label(),
                badge_class: st.badge_class(),
                message,
                created: fmt_wib(Some(created_at)),
            }
        })
        .collect();
    let (d_label, d_class) = dep
        .as_ref()
        .map(|d| deployment_status_view(&d.status))
        .unwrap_or(("—", "muted"));
    render(OtaDetailTemplate {
        user: (&auth).into(),
        active: "ota",
        page_title: format!("Job OTA {}", job_view.short_id),
        notice,
        error,
        manifest_pretty: serde_json::to_string_pretty(&artifact.manifest).unwrap_or_default(),
        events,
        has_events: true,
        deployment_name: dep
            .as_ref()
            .map(|d| d.name.clone())
            .unwrap_or_else(|| "—".into()),
        deployment_status_label: d_label,
        deployment_badge_class: d_class,
        max_attempts: dep.as_ref().map(|d| d.max_attempts).unwrap_or(1),
        failure_threshold: dep.as_ref().map(|d| d.failure_threshold).unwrap_or(1),
        target_id: job_view.target_kind.clone(),
        pair_id: job.pair_id.to_string(),
        is_admin: auth.is_admin(),
        active_state: job_view.state.clone(),
        artifact: artifact_view,
        job: job_view,
    })
}

// ============================================================================
// Reports
// ============================================================================

#[derive(Debug, Clone)]
pub struct ReportView {
    pub id: String,
    pub week_start: String,
    pub week_end: String,
    pub panel_key: String,
    pub filename: String,
    pub created: String,
    pub created_by: String,
    pub download_href: String,
}

#[derive(Template)]
#[template(path = "reports.html")]
pub struct ReportsTemplate {
    pub user: UserView,
    pub active: &'static str,
    pub page_title: &'static str,
    pub notice: Option<String>,
    pub error: Option<String>,
    pub reports: Vec<ReportView>,
    pub has_reports: bool,
    pub default_week_start: String,
    pub panels: Vec<PanelOption>,
    pub has_panels: bool,
    pub is_admin: bool,
}

pub async fn get_reports(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<FlashQuery>,
) -> Result<Html<String>, AppError> {
    let auth = require_page(&state.pool, &headers).await?;
    let (notice, error) = flash(&q);
    type ReportQueryRow = (
        Uuid,
        chrono::NaiveDate,
        String,
        DateTime<Utc>,
        Option<String>,
        Option<String>,
    );
    let rows: Vec<ReportQueryRow> = sqlx::query_as(
        "SELECT r.id, r.week_start, r.filename, r.created_at, u.email, r.panel_key
         FROM reports r LEFT JOIN users u ON u.id=r.created_by ORDER BY r.created_at DESC LIMIT 50",
    )
    .fetch_all(&state.pool)
    .await?;
    let reports: Vec<ReportView> = rows
        .into_iter()
        .map(
            |(id, week_start, filename, created_at, email, panel_key)| ReportView {
                id: id.to_string(),
                week_start: week_start.format("%d %b %Y").to_string(),
                week_end: (week_start + chrono::Duration::days(6))
                    .format("%d %b %Y")
                    .to_string(),
                panel_key: panel_key.unwrap_or_else(|| "PANEL-01 (legacy)".into()),
                filename: filename.clone(),
                created: fmt_wib(Some(created_at)),
                created_by: email.unwrap_or_else(|| "Sistem (jadwal)".into()),
                download_href: format!("/reports/{id}/download"),
            },
        )
        .collect();
    let panel_rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT n.node_id, n.name FROM nodes n WHERE n.kind='node-panel' AND n.archived_at IS NULL ORDER BY n.node_id",
    )
    .fetch_all(&state.pool)
    .await?;
    let panels: Vec<PanelOption> = panel_rows
        .iter()
        .map(|(node_id, name)| PanelOption {
            value: node_id.clone(),
            label: format!("{node_id} · {name}"),
            selected: false,
        })
        .collect();
    render(ReportsTemplate {
        user: (&auth).into(),
        active: "reports",
        page_title: "Laporan",
        notice,
        error,
        has_reports: !reports.is_empty(),
        reports,
        default_week_start: local_date_input(previous_monday_wib()),
        has_panels: !panels.is_empty(),
        panels,
        is_admin: auth.is_admin(),
    })
}

// ============================================================================
// Audit & users
// ============================================================================

#[derive(Debug, Clone)]
pub struct AuditView {
    pub id: i64,
    pub created: String,
    pub actor: String,
    pub action: String,
    pub entity: String,
    pub detail_pretty: String,
    pub ip: String,
}

#[derive(Template)]
#[template(path = "audit.html")]
pub struct AuditTemplate {
    pub user: UserView,
    pub active: &'static str,
    pub page_title: &'static str,
    pub notice: Option<String>,
    pub error: Option<String>,
    pub entries: Vec<AuditView>,
    pub has_entries: bool,
}

pub async fn get_audit(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<FlashQuery>,
) -> Result<Html<String>, AppError> {
    let auth = require_page(&state.pool, &headers).await?;
    let (notice, error) = flash(&q);
    let rows: Vec<AuditRow> = sqlx::query_as("SELECT * FROM audit_log ORDER BY id DESC LIMIT 200")
        .fetch_all(&state.pool)
        .await?;
    let entries: Vec<AuditView> = rows
        .into_iter()
        .map(|r| AuditView {
            id: r.id,
            created: fmt_wib_short(Some(r.created_at)),
            actor: r.actor_email,
            action: r.action,
            entity: if r.entity_id.is_empty() {
                r.entity_type
            } else {
                format!("{} · {}", r.entity_type, short_id_or_text(&r.entity_id))
            },
            detail_pretty: serde_json::to_string(&r.detail).unwrap_or_default(),
            ip: r.ip.unwrap_or_else(|| "—".into()),
        })
        .collect();
    render(AuditTemplate {
        user: (&auth).into(),
        active: "audit",
        page_title: "Audit",
        notice,
        error,
        has_entries: !entries.is_empty(),
        entries,
    })
}

fn short_id_or_text(s: &str) -> String {
    if s.len() > 12 && s.contains('-') {
        s.chars().take(8).collect()
    } else {
        s.to_string()
    }
}

#[derive(Debug, Clone)]
pub struct UserRowView {
    pub id: String,
    pub name: String,
    pub email: String,
    pub role: String,
    pub role_label: &'static str,
    pub is_active: bool,
    pub active_label: &'static str,
    pub active_class: &'static str,
    pub created: String,
    pub is_self: bool,
}

#[derive(Debug, Clone)]
pub struct RoleOption {
    pub value: &'static str,
    pub label: &'static str,
}

#[derive(Template)]
#[template(path = "users.html")]
pub struct UsersTemplate {
    pub user: UserView,
    pub active: &'static str,
    pub page_title: &'static str,
    pub notice: Option<String>,
    pub error: Option<String>,
    pub users: Vec<UserRowView>,
    pub roles: Vec<RoleOption>,
    pub is_admin: bool,
}

pub async fn get_users(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<FlashQuery>,
) -> Result<Html<String>, AppError> {
    let auth = require_page(&state.pool, &headers).await?;
    let (notice, error) = flash(&q);
    let rows: Vec<UserRow> = sqlx::query_as("SELECT * FROM users ORDER BY created_at ASC")
        .fetch_all(&state.pool)
        .await?;
    let users = rows
        .into_iter()
        .map(|u| UserRowView {
            id: u.id.to_string(),
            name: u.name,
            email: u.email,
            role_label: match u.role.as_str() {
                "admin" => "Administrator",
                "operator" => "Operator",
                _ => "Viewer",
            },
            role: u.role.clone(),
            is_active: u.is_active,
            active_label: if u.is_active { "Aktif" } else { "Nonaktif" },
            active_class: if u.is_active { "ok" } else { "muted" },
            created: fmt_wib(Some(u.created_at)),
            is_self: u.id == auth.id,
        })
        .collect();
    render(UsersTemplate {
        user: (&auth).into(),
        active: "users",
        page_title: "Pengguna",
        notice,
        error,
        users,
        roles: vec![
            RoleOption {
                value: "viewer",
                label: "Viewer — hanya melihat",
            },
            RoleOption {
                value: "operator",
                label: "Operator — konfigurasi & OTA",
            },
            RoleOption {
                value: "admin",
                label: "Administrator — semua akses",
            },
        ],
        is_admin: auth.is_admin(),
    })
}

// ============================================================================
// Helper for pages to use current user view
// ============================================================================

#[allow(dead_code)]
pub fn user_view(auth: &AuthUser) -> UserView {
    auth.into()
}

#[cfg(test)]
mod tests {
    use super::panel_dashboard_target;

    #[test]
    fn panel_dashboard_target_uses_dedicated_panel_dashboards() {
        let base_uid = "gedungCv3";
        let base_slug = "gedung-c-v3-power-monitoring";
        assert_eq!(
            panel_dashboard_target(base_uid, base_slug, "PANEL-01"),
            (base_uid.to_string(), base_slug.to_string())
        );
        assert_eq!(
            panel_dashboard_target(base_uid, base_slug, "PANEL-02"),
            (
                "gedungCv3-panel-02".to_string(),
                "gedung-c-v3-power-monitoring-panel-02".to_string()
            )
        );
        assert_eq!(
            panel_dashboard_target(base_uid, base_slug, "PANEL-11"),
            (
                "gedungCv3-panel-11".to_string(),
                "gedung-c-v3-power-monitoring-panel-11".to_string()
            )
        );
        // Unknown/future panel IDs stay on the shared dashboard with var-panel.
        assert_eq!(
            panel_dashboard_target(base_uid, base_slug, "PANEL-12"),
            (base_uid.to_string(), base_slug.to_string())
        );
        assert_eq!(
            panel_dashboard_target(base_uid, base_slug, "CUSTOM-PANEL"),
            (base_uid.to_string(), base_slug.to_string())
        );
    }
}

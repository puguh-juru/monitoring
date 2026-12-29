use crate::auth::{client_ip, require_page, require_role, verify_csrf};
use crate::configs::{create_assignment, NewAssignment};
use crate::db;
use crate::error::AppError;
use crate::influx::{self, InfluxCredentials};
use crate::models::{GatewayRow, NodeRow};
use crate::mqtt::{test_connection, MqttConnectParams};
use crate::ota::{self, NewArtifact, NewDeployment, OtaTarget};
use crate::reports;
use crate::state::AppState;
use crate::telegram;
use crate::web::common::{redirect_flash, redirect_to};
use crate::web::forms::parse_config_form;
use crate::web::pages::latest_plain_config;
use axum::body::Body;
use axum::extract::{Multipart, Path, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Form;
use chrono::{Duration, NaiveDate, Utc};
use power_core::config::{merge_config, DeviceKind};
use serde::Deserialize;
use serde_json::json;
use sqlx::PgPool;
use std::collections::HashMap;
use uuid::Uuid;

fn csrf_from(form: &HashMap<String, String>) -> &str {
    form.get("_csrf").map(String::as_str).unwrap_or("")
}

fn ip_opt(headers: &HeaderMap) -> Option<String> {
    client_ip(headers)
}

// ============================================================================
// Device configuration
// ============================================================================

pub async fn post_gateway_config(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let back = format!("/gateways/{id}");
    let auth = match require_page(&state.pool, &headers).await {
        Ok(a) => a,
        Err(_) => return redirect_to("/login"),
    };
    if let Err(e) = require_role(&auth, "operator") {
        return e.into_response();
    }
    if let Err(e) = verify_csrf(&auth, csrf_from(&form)) {
        return redirect_flash(&back, "error", &format!("{e:?}"));
    }
    let gw: Option<GatewayRow> = match sqlx::query_as("SELECT * FROM gateways WHERE id=$1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
    {
        Ok(v) => v,
        Err(e) => return redirect_flash(&back, "error", &format!("Gagal memuat gateway: {e}")),
    };
    let Some(gw) = gw else {
        return redirect_flash("/gateways", "error", "Gateway tidak ditemukan.");
    };
    let kind = if gw.role == "uplink" {
        DeviceKind::GatewayUplink
    } else {
        DeviceKind::GatewayRadio
    };
    let (_rev, existing, _) = match latest_plain_config(&state, id, kind).await {
        Ok(v) => v,
        Err(e) => return redirect_flash(&back, "error", &format!("Gagal memuat konfigurasi: {e}")),
    };
    let patch = match parse_config_form(kind, &form) {
        Ok(v) => v,
        Err(e) => return redirect_flash(&back, "error", &e),
    };
    let merged = match merge_config(kind, &existing, &patch) {
        Ok(v) => v,
        Err(issues) => {
            let msg = issues
                .iter()
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join("; ");
            return redirect_flash(&back, "error", &format!("Konfigurasi tidak valid: {msg}"));
        }
    };
    let note = format!("Dikirim dari UI oleh {}", auth.email);
    match create_assignment(
        &state,
        NewAssignment {
            pair_id: gw.pair_id,
            kind,
            target_id: id,
            config: merged,
            note,
            created_by: Some(auth.id),
        },
    )
    .await
    {
        Ok(aid) => {
            let _ = db::audit(
                &state.pool,
                Some(auth.id),
                &auth.email,
                "config.assign",
                "device_config",
                &aid.to_string(),
                json!({"target_kind": kind.as_str(), "target_id": id, "gateway": gw.name}),
                ip_opt(&headers).as_deref(),
            )
            .await;
            redirect_flash(&back, "notice", "Konfigurasi masuk antrean pengiriman. Status akan berubah setelah perangkat mengonfirmasi.")
        }
        Err(e) => redirect_flash(&back, "error", &format!("Gagal membuat assignment: {e}")),
    }
}

pub async fn post_node_config(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let back = format!("/nodes/{id}");
    let auth = match require_page(&state.pool, &headers).await {
        Ok(a) => a,
        Err(_) => return redirect_to("/login"),
    };
    if let Err(e) = require_role(&auth, "operator") {
        return e.into_response();
    }
    if let Err(e) = verify_csrf(&auth, csrf_from(&form)) {
        return redirect_flash(&back, "error", &format!("{e:?}"));
    }
    let node: Option<NodeRow> = match sqlx::query_as("SELECT * FROM nodes WHERE id=$1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
    {
        Ok(v) => v,
        Err(e) => return redirect_flash(&back, "error", &format!("Gagal memuat node: {e}")),
    };
    let Some(node) = node else {
        return redirect_flash("/nodes", "error", "Node tidak ditemukan.");
    };
    let kind = if node.kind == "node-panel" {
        DeviceKind::NodePanel
    } else {
        DeviceKind::NodeAlert
    };
    let (_rev, existing, _) = match latest_plain_config(&state, id, kind).await {
        Ok(v) => v,
        Err(e) => return redirect_flash(&back, "error", &format!("Gagal memuat konfigurasi: {e}")),
    };
    let patch = match parse_config_form(kind, &form) {
        Ok(v) => v,
        Err(e) => return redirect_flash(&back, "error", &e),
    };
    let merged = match merge_config(kind, &existing, &patch) {
        Ok(v) => v,
        Err(issues) => {
            let msg = issues
                .iter()
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join("; ");
            return redirect_flash(&back, "error", &format!("Konfigurasi tidak valid: {msg}"));
        }
    };
    let note = format!("Dikirim dari UI oleh {}", auth.email);
    match create_assignment(
        &state,
        NewAssignment {
            pair_id: node.pair_id,
            kind,
            target_id: id,
            config: merged,
            note,
            created_by: Some(auth.id),
        },
    )
    .await
    {
        Ok(aid) => {
            let _ = db::audit(
                &state.pool,
                Some(auth.id),
                &auth.email,
                "config.assign",
                "device_config",
                &aid.to_string(),
                json!({"target_kind": kind.as_str(), "target_id": id, "node": node.name}),
                ip_opt(&headers).as_deref(),
            )
            .await;
            redirect_flash(&back, "notice", "Konfigurasi masuk antrean. Node akan menerapkannya saat kontak berikutnya dan mengirim ACK.")
        }
        Err(e) => redirect_flash(&back, "error", &format!("Gagal membuat assignment: {e}")),
    }
}

// ============================================================================
// MQTT profiles
// ============================================================================

type ParsedMqttForm = (
    String,
    String,
    i32,
    bool,
    String,
    Option<String>,
    Option<String>,
    i32,
    bool,
    bool,
    String,
);

fn parse_mqtt_form(form: &HashMap<String, String>) -> Result<ParsedMqttForm, String> {
    let name = form
        .get("name")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let host = form
        .get("host")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let port: i32 = form
        .get("port")
        .and_then(|s| s.trim().parse().ok())
        .ok_or("Port MQTT tidak valid")?;
    let tls = form.get("tls").map(String::as_str) == Some("on");
    let client_id = form
        .get("client_id")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let username = form
        .get("username")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let password = form
        .get("password")
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty());
    let keepalive: i32 = form
        .get("keepalive_secs")
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(60);
    let clean_session = form.get("clean_session").map(String::as_str) == Some("on");
    let legacy_topics = form.get("legacy_topics").map(String::as_str) == Some("on");
    let base_id = form
        .get("base_id")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if name.is_empty() || name.len() > 80 {
        return Err("Nama profil wajib diisi (maksimal 80 karakter).".into());
    }
    if host.is_empty() || host.len() > 255 || host.chars().any(|c| c.is_whitespace() || c == '/') {
        return Err("Host MQTT tidak valid.".into());
    }
    if !(1..=65535).contains(&port) {
        return Err("Port MQTT harus 1–65535.".into());
    }
    if !(5..=3600).contains(&keepalive) {
        return Err("Keepalive harus 5–3600 detik.".into());
    }
    if client_id.len() > 128 {
        return Err("Client ID maksimal 128 karakter.".into());
    }
    Ok((
        name,
        host,
        port,
        tls,
        client_id,
        username,
        password,
        keepalive,
        clean_session,
        legacy_topics,
        base_id,
    ))
}

pub async fn post_mqtt_create(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let back = "/settings/mqtt";
    let auth = match require_page(&state.pool, &headers).await {
        Ok(a) => a,
        Err(_) => return redirect_to("/login"),
    };
    if let Err(e) = require_role(&auth, "admin") {
        return e.into_response();
    }
    if let Err(e) = verify_csrf(&auth, csrf_from(&form)) {
        return redirect_flash(back, "error", &format!("{e:?}"));
    }
    let (
        name,
        host,
        port,
        tls,
        client_id,
        username,
        password,
        keepalive,
        clean_session,
        legacy_topics,
        base_id,
    ) = match parse_mqtt_form(&form) {
        Ok(v) => v,
        Err(e) => return redirect_flash(back, "error", &e),
    };
    let id = Uuid::new_v4();
    let pass_enc = match password {
        Some(p) => match state.keys.encrypt_secret(&p) {
            Ok(v) => Some(v),
            Err(e) => {
                return redirect_flash(back, "error", &format!("Gagal mengenkripsi password: {e}"))
            }
        },
        None => {
            // Blank on a revision form keeps the base profile's encrypted password.
            if let Ok(base) = Uuid::parse_str(&base_id) {
                sqlx::query_scalar::<_, Option<String>>(
                    "SELECT password_enc FROM mqtt_profiles WHERE id=$1",
                )
                .bind(base)
                .fetch_optional(&state.pool)
                .await
                .ok()
                .flatten()
                .flatten()
            } else {
                None
            }
        }
    };
    let client_id = if client_id.is_empty() {
        format!("powerd-backend-{}", &id.simple().to_string()[..8])
    } else {
        client_id
    };
    if !clean_session {
        let dup: i64 = sqlx::query_scalar("SELECT count(*) FROM mqtt_profiles WHERE client_id=$1")
            .bind(&client_id)
            .fetch_one(&state.pool)
            .await
            .unwrap_or(0);
        if dup > 0 {
            return redirect_flash(back, "error", "Client ID sudah dipakai profil lain dan clean session nonaktif. Gunakan Client ID unik.");
        }
    }
    match sqlx::query(
        "INSERT INTO mqtt_profiles(id, name, host, port, tls, client_id, username, password_enc, keepalive_secs, clean_session, legacy_topics, is_active, created_by)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,FALSE,$12)",
    )
    .bind(id)
    .bind(&name)
    .bind(&host)
    .bind(port)
    .bind(tls)
    .bind(&client_id)
    .bind(&username)
    .bind(&pass_enc)
    .bind(keepalive)
    .bind(clean_session)
    .bind(legacy_topics)
    .bind(auth.id)
    .execute(&state.pool)
    .await
    {
        Ok(_) => {
            let _ = db::audit(&state.pool, Some(auth.id), &auth.email, "mqtt.create", "mqtt_profile", &id.to_string(), json!({"name": name, "host": host, "port": port, "tls": tls}), ip_opt(&headers).as_deref()).await;
            redirect_flash(back, "notice", "Profil MQTT disimpan sebagai cadangan. Klik 'Uji' atau 'Uji & aktifkan' untuk memakainya.")
        }
        Err(e) => redirect_flash(back, "error", &format!("Gagal menyimpan profil MQTT: {e}")),
    }
}

async fn load_mqtt_params(
    state: &AppState,
    id: Uuid,
) -> Result<(crate::models::MqttProfileRow, MqttConnectParams), String> {
    let row: Option<crate::models::MqttProfileRow> =
        sqlx::query_as("SELECT * FROM mqtt_profiles WHERE id=$1")
            .bind(id)
            .fetch_optional(&state.pool)
            .await
            .map_err(|e| format!("gagal memuat profil: {e}"))?;
    let row = row.ok_or_else(|| "Profil MQTT tidak ditemukan.".to_string())?;
    let password = state
        .keys
        .decrypt_secret(row.password_enc.as_deref())
        .map_err(|e| format!("gagal mendekripsi password: {e}"))?;
    let params = MqttConnectParams::from_row(&row, Some(password).filter(|s| !s.is_empty()));
    Ok((row, params))
}

pub async fn post_mqtt_test(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let back = "/settings/mqtt";
    let auth = match require_page(&state.pool, &headers).await {
        Ok(a) => a,
        Err(_) => return redirect_to("/login"),
    };
    if let Err(e) = require_role(&auth, "admin") {
        return e.into_response();
    }
    if let Err(e) = verify_csrf(&auth, csrf_from(&form)) {
        return redirect_flash(back, "error", &format!("{e:?}"));
    }
    let (row, params) = match load_mqtt_params(&state, id).await {
        Ok(v) => v,
        Err(e) => return redirect_flash(back, "error", &e),
    };
    match test_connection(params).await {
        Ok(msg) => {
            let _ = db::audit(
                &state.pool,
                Some(auth.id),
                &auth.email,
                "mqtt.test.ok",
                "mqtt_profile",
                &id.to_string(),
                json!({"name": row.name}),
                ip_opt(&headers).as_deref(),
            )
            .await;
            redirect_flash(back, "notice", &format!("Uji MQTT '{}': {msg}", row.name))
        }
        Err(e) => {
            let _ = db::audit(
                &state.pool,
                Some(auth.id),
                &auth.email,
                "mqtt.test.fail",
                "mqtt_profile",
                &id.to_string(),
                json!({"name": row.name, "error": e}),
                ip_opt(&headers).as_deref(),
            )
            .await;
            redirect_flash(
                back,
                "error",
                &format!("Uji MQTT '{}' gagal: {e}", row.name),
            )
        }
    }
}

pub async fn post_mqtt_activate(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let back = "/settings/mqtt";
    let auth = match require_page(&state.pool, &headers).await {
        Ok(a) => a,
        Err(_) => return redirect_to("/login"),
    };
    if let Err(e) = require_role(&auth, "admin") {
        return e.into_response();
    }
    if let Err(e) = verify_csrf(&auth, csrf_from(&form)) {
        return redirect_flash(back, "error", &format!("{e:?}"));
    }
    let (row, params) = match load_mqtt_params(&state, id).await {
        Ok(v) => v,
        Err(e) => return redirect_flash(back, "error", &e),
    };
    if let Err(e) = test_connection(params).await {
        return redirect_flash(
            back,
            "error",
            &format!("Profil tidak diaktifkan karena uji koneksi gagal: {e}"),
        );
    }
    let mut tx = match state.pool.begin().await {
        Ok(t) => t,
        Err(e) => return redirect_flash(back, "error", &format!("Database error: {e}")),
    };
    let result = async {
        sqlx::query("UPDATE mqtt_profiles SET is_active=FALSE WHERE is_active")
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE mqtt_profiles SET is_active=TRUE WHERE id=$1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok::<(), sqlx::Error>(())
    }
    .await;
    match result {
        Ok(()) => {
            state.mqtt.request_reload();
            let _ = db::audit(
                &state.pool,
                Some(auth.id),
                &auth.email,
                "mqtt.activate",
                "mqtt_profile",
                &id.to_string(),
                json!({"name": row.name, "host": row.host, "port": row.port}),
                ip_opt(&headers).as_deref(),
            )
            .await;
            redirect_flash(
                back,
                "notice",
                &format!(
                    "Profil MQTT '{}' diaktifkan. Backend sedang beralih koneksi.",
                    row.name
                ),
            )
        }
        Err(e) => redirect_flash(back, "error", &format!("Gagal mengaktifkan profil: {e}")),
    }
}

// ============================================================================
// InfluxDB profiles & buckets
// ============================================================================

#[derive(Debug, Deserialize)]
pub struct InfluxProfileForm {
    pub _csrf: String,
    #[serde(default)]
    pub name: String,
    pub url: String,
    pub org: String,
    pub bucket: String,
    pub token: String,
    #[serde(default)]
    pub timeout_ms: Option<String>,
    #[serde(default)]
    pub batch_size: Option<String>,
}

pub async fn post_influx_create(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<InfluxProfileForm>,
) -> Response {
    let back = "/settings/influx";
    let auth = match require_page(&state.pool, &headers).await {
        Ok(a) => a,
        Err(_) => return redirect_to("/login"),
    };
    if let Err(e) = require_role(&auth, "admin") {
        return e.into_response();
    }
    if let Err(e) = verify_csrf(&auth, &form._csrf) {
        return redirect_flash(back, "error", &format!("{e:?}"));
    }
    let name = form.name.trim().to_string();
    let url = form.url.trim().trim_end_matches('/').to_string();
    let org = form.org.trim().to_string();
    let bucket = form.bucket.trim().to_string();
    if name.is_empty() || name.len() > 80 {
        return redirect_flash(
            back,
            "error",
            "Nama profil wajib diisi (maksimal 80 karakter).",
        );
    }
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return redirect_flash(
            back,
            "error",
            "URL InfluxDB harus diawali http:// atau https://.",
        );
    }
    if org.is_empty() || bucket.is_empty() {
        return redirect_flash(back, "error", "Organisasi dan bucket wajib diisi.");
    }
    if form.token.trim().is_empty() {
        return redirect_flash(back, "error", "API token wajib diisi untuk profil baru.");
    }
    let timeout_ms: i32 = form
        .timeout_ms
        .as_deref()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(10000);
    let batch_size: i32 = form
        .batch_size
        .as_deref()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(200);
    if !(500..=120000).contains(&timeout_ms) || !(1..=1000).contains(&batch_size) {
        return redirect_flash(
            back,
            "error",
            "Timeout harus 500–120000 ms dan ukuran batch 1–1000.",
        );
    }
    let token = form.token.trim();
    let token_enc = match state.keys.encrypt_secret(token) {
        Ok(v) => v,
        Err(e) => return redirect_flash(back, "error", &format!("Gagal mengenkripsi token: {e}")),
    };
    // Pre-flight test: do not save a profile that already fails basic connectivity.
    let creds = InfluxCredentials {
        url: url.clone(),
        org: org.clone(),
        token: token.to_string(),
        timeout_ms: timeout_ms as u64,
    };
    if let Err(e) = influx::probe(&state.http, &creds).await {
        return redirect_flash(
            back,
            "error",
            &format!("Profil tidak disimpan karena uji koneksi gagal: {e}"),
        );
    }
    let id = Uuid::new_v4();
    match sqlx::query(
        "INSERT INTO influx_profiles(id, name, url, org, token_enc, bucket, timeout_ms, batch_size, is_active, created_by)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,FALSE,$9)",
    )
    .bind(id)
    .bind(&name)
    .bind(&url)
    .bind(&org)
    .bind(&token_enc)
    .bind(&bucket)
    .bind(timeout_ms)
    .bind(batch_size)
    .bind(auth.id)
    .execute(&state.pool)
    .await
    {
        Ok(_) => {
            let _ = db::audit(&state.pool, Some(auth.id), &auth.email, "influx.create", "influx_profile", &id.to_string(), json!({"name": name, "url": url, "org": org, "bucket": bucket}), ip_opt(&headers).as_deref()).await;
            redirect_flash(back, "notice", "Profil InfluxDB lolos uji koneksi dan disimpan sebagai cadangan. Pilih cara aktivasi di daftar profil.")
        }
        Err(e) => redirect_flash(back, "error", &format!("Gagal menyimpan profil InfluxDB: {e}")),
    }
}

async fn load_influx_creds(
    state: &AppState,
    id: Uuid,
) -> Result<(crate::models::InfluxProfileRow, InfluxCredentials), String> {
    let row: Option<crate::models::InfluxProfileRow> =
        sqlx::query_as("SELECT * FROM influx_profiles WHERE id=$1")
            .bind(id)
            .fetch_optional(&state.pool)
            .await
            .map_err(|e| format!("gagal memuat profil: {e}"))?;
    let row = row.ok_or_else(|| "Profil InfluxDB tidak ditemukan.".to_string())?;
    let token = state
        .keys
        .decrypt_secret(Some(&row.token_enc))
        .map_err(|e| format!("gagal mendekripsi token: {e}"))?;
    let creds = InfluxCredentials {
        url: row.url.clone(),
        org: row.org.clone(),
        token,
        timeout_ms: row.timeout_ms as u64,
    };
    Ok((row, creds))
}

pub async fn post_influx_test(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let back = "/settings/influx";
    let auth = match require_page(&state.pool, &headers).await {
        Ok(a) => a,
        Err(_) => return redirect_to("/login"),
    };
    if let Err(e) = require_role(&auth, "admin") {
        return e.into_response();
    }
    if let Err(e) = verify_csrf(&auth, csrf_from(&form)) {
        return redirect_flash(back, "error", &format!("{e:?}"));
    }
    let (row, creds) = match load_influx_creds(&state, id).await {
        Ok(v) => v,
        Err(e) => return redirect_flash(back, "error", &e),
    };
    match influx::probe(&state.http, &creds).await {
        Ok(p) => {
            let _ = db::audit(
                &state.pool,
                Some(auth.id),
                &auth.email,
                "influx.test.ok",
                "influx_profile",
                &id.to_string(),
                json!({"name": row.name}),
                ip_opt(&headers).as_deref(),
            )
            .await;
            redirect_flash(
                back,
                "notice",
                &format!(
                    "Uji InfluxDB '{}': {} ({} bucket).",
                    row.name,
                    p.message,
                    p.buckets.len()
                ),
            )
        }
        Err(e) => {
            let _ = db::audit(
                &state.pool,
                Some(auth.id),
                &auth.email,
                "influx.test.fail",
                "influx_profile",
                &id.to_string(),
                json!({"name": row.name, "error": e}),
                ip_opt(&headers).as_deref(),
            )
            .await;
            redirect_flash(
                back,
                "error",
                &format!("Uji InfluxDB '{}' gagal: {e}", row.name),
            )
        }
    }
}

pub async fn post_influx_activate(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let back = "/settings/influx";
    let auth = match require_page(&state.pool, &headers).await {
        Ok(a) => a,
        Err(_) => return redirect_to("/login"),
    };
    if let Err(e) = require_role(&auth, "admin") {
        return e.into_response();
    }
    if let Err(e) = verify_csrf(&auth, csrf_from(&form)) {
        return redirect_flash(back, "error", &format!("{e:?}"));
    }
    let mode = form.get("mode").map(String::as_str).unwrap_or("drain");
    let (row, creds) = match load_influx_creds(&state, id).await {
        Ok(v) => v,
        Err(e) => return redirect_flash(back, "error", &e),
    };
    if let Err(e) = influx::probe(&state.http, &creds).await {
        return redirect_flash(
            back,
            "error",
            &format!("Profil tidak diaktifkan karena uji koneksi gagal: {e}"),
        );
    }
    let pending: i64 = sqlx::query_scalar("SELECT count(*) FROM telemetry_outbox")
        .fetch_one(&state.pool)
        .await
        .unwrap_or(0);
    if mode == "drain" && pending > 0 {
        let value = json!({"profile_id": id.to_string(), "name": row.name});
        if let Err(e) = db::set_setting(&state.pool, "influx_pending_activate", value).await {
            return redirect_flash(
                back,
                "error",
                &format!("Gagal menyimpan perpindahan tertunda: {e}"),
            );
        }
        let _ = db::audit(
            &state.pool,
            Some(auth.id),
            &auth.email,
            "influx.activate_pending",
            "influx_profile",
            &id.to_string(),
            json!({"name": row.name, "outbox": pending}),
            ip_opt(&headers).as_deref(),
        )
        .await;
        return redirect_flash(back, "notice", &format!("Perpindahan ke '{}' dijadwalkan setelah {pending} titik di antrean selesai ditulis ke profil lama.", row.name));
    }
    match activate_influx_now(&state.pool, id).await {
        Ok(()) => {
            let _ = db::audit(&state.pool, Some(auth.id), &auth.email, "influx.activate", "influx_profile", &id.to_string(), json!({"name": row.name, "bucket": row.bucket, "mode": mode, "outbox_at_switch": pending}), ip_opt(&headers).as_deref()).await;
            redirect_flash(back, "notice", &format!("Profil InfluxDB '{}' aktif. Titik baru ditulis ke bucket '{}'; data lama tetap di bucket sebelumnya.", row.name, row.bucket))
        }
        Err(e) => redirect_flash(back, "error", &format!("Gagal mengaktifkan profil: {e}")),
    }
}

pub async fn activate_influx_now(pool: &PgPool, id: Uuid) -> anyhow::Result<()> {
    let mut tx = pool.begin().await?;
    sqlx::query("UPDATE influx_profiles SET is_active=FALSE WHERE is_active")
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE influx_profiles SET is_active=TRUE WHERE id=$1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM settings WHERE key='influx_pending_activate'")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

#[derive(Debug, Deserialize)]
pub struct BucketForm {
    pub _csrf: String,
    pub bucket_name: String,
    #[serde(default)]
    pub retention_days: Option<String>,
}

pub async fn post_bucket_create(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<BucketForm>,
) -> Response {
    let back = "/settings/influx";
    let auth = match require_page(&state.pool, &headers).await {
        Ok(a) => a,
        Err(_) => return redirect_to("/login"),
    };
    if let Err(e) = require_role(&auth, "admin") {
        return e.into_response();
    }
    if let Err(e) = verify_csrf(&auth, &form._csrf) {
        return redirect_flash(back, "error", &format!("{e:?}"));
    }
    let active: Option<(Uuid, String, String, String, i32)> = match sqlx::query_as(
        "SELECT id, url, org, token_enc, timeout_ms FROM influx_profiles WHERE is_active LIMIT 1",
    )
    .fetch_optional(&state.pool)
    .await
    {
        Ok(v) => v,
        Err(e) => return redirect_flash(back, "error", &format!("Gagal memuat profil aktif: {e}")),
    };
    let Some((pid, url, org, token_enc, timeout_ms)) = active else {
        return redirect_flash(
            back,
            "error",
            "Tidak ada profil InfluxDB aktif untuk membuat bucket.",
        );
    };
    let token = match state.keys.decrypt_secret(Some(&token_enc)) {
        Ok(t) => t,
        Err(e) => return redirect_flash(back, "error", &format!("Gagal mendekripsi token: {e}")),
    };
    let creds = InfluxCredentials {
        url,
        org,
        token,
        timeout_ms: timeout_ms as u64,
    };
    let retention: i64 = form
        .retention_days
        .as_deref()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);
    if !(0..=36500).contains(&retention) {
        return redirect_flash(back, "error", "Retensi harus 0–36500 hari.");
    }
    let days = if retention == 0 {
        None
    } else {
        Some(retention)
    };
    match influx::create_bucket(&state.http, &creds, &form.bucket_name, days).await {
        Ok(b) => {
            let _ = db::audit(
                &state.pool,
                Some(auth.id),
                &auth.email,
                "influx.bucket.create",
                "influx_bucket",
                &b.id,
                json!({"name": b.name, "retention_days": retention, "profile_id": pid}),
                ip_opt(&headers).as_deref(),
            )
            .await;
            redirect_flash(back, "notice", &format!("Bucket '{}' berhasil dibuat. Buat revisi profil dengan bucket tersebut untuk menjadikannya tujuan tulis.", b.name))
        }
        Err(e) => redirect_flash(back, "error", &format!("Gagal membuat bucket: {e}")),
    }
}

/// Toggle legacy `panel_data` dual-write. Multi-panel dashboards read
/// `panel_data_v2`; keeping dual-write on preserves old dashboards/rollback.
pub async fn post_panel_dual_write(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let back = "/settings/influx";
    let auth = match require_page(&state.pool, &headers).await {
        Ok(a) => a,
        Err(_) => return redirect_to("/login"),
    };
    if let Err(e) = require_role(&auth, "admin") {
        return e.into_response();
    }
    if let Err(e) = verify_csrf(&auth, csrf_from(&form)) {
        return redirect_flash(back, "error", &format!("{e:?}"));
    }
    let enabled = matches!(
        form.get("panel_dual_write").map(String::as_str),
        Some("on" | "true" | "1")
    );
    if let Err(e) = db::set_setting(
        &state.pool,
        "panel_dual_write",
        json!(if enabled { "true" } else { "false" }),
    )
    .await
    {
        return redirect_flash(back, "error", &format!("Gagal menyimpan pengaturan: {e}"));
    }
    let _ = db::audit(
        &state.pool,
        Some(auth.id),
        &auth.email,
        "influx.panel_dual_write",
        "setting",
        "panel_dual_write",
        json!({"enabled": enabled}),
        ip_opt(&headers).as_deref(),
    )
    .await;
    redirect_flash(
        back,
        "notice",
        if enabled {
            "Dual-write aktif: titik baru ditulis ke panel_data_v2 (tag) dan panel_data (legacy)."
        } else {
            "Dual-write legacy dimatikan: titik baru hanya ditulis ke panel_data_v2 (tag)."
        },
    )
}

// ============================================================================
// Telegram bot settings
// ============================================================================

fn form_checked(form: &HashMap<String, String>, key: &str) -> bool {
    matches!(form.get(key).map(String::as_str), Some("on" | "true" | "1"))
}

pub async fn post_telegram_save(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let back = "/settings/telegram";
    let auth = match require_page(&state.pool, &headers).await {
        Ok(a) => a,
        Err(_) => return redirect_to("/login"),
    };
    if let Err(e) = require_role(&auth, "admin") {
        return e.into_response();
    }
    if let Err(e) = verify_csrf(&auth, csrf_from(&form)) {
        return redirect_flash(back, "error", &format!("{e:?}"));
    }
    let cfg = match telegram::load_config(&state.pool).await {
        Ok(c) => c,
        Err(e) => {
            return redirect_flash(back, "error", &format!("Gagal memuat konfigurasi bot: {e}"))
        }
    };
    let enabled = form_checked(&form, "enabled");
    let notify_outage = form_checked(&form, "notify_outage");
    let notify_power_failure = form_checked(&form, "notify_power_failure");
    let notify_restore = form_checked(&form, "notify_restore");
    let chat_ids_raw = form.get("chat_ids").cloned().unwrap_or_default();
    let chat_ids = match telegram::normalize_chat_ids(&chat_ids_raw) {
        Ok(v) => v,
        Err(e) => return redirect_flash(back, "error", &e),
    };
    let token_input = form
        .get("token")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let mut token_enc = cfg.token_enc.clone();
    let mut bot_username = cfg.bot_username.clone();
    let mut token_changed = false;
    if !token_input.is_empty() {
        let token = match telegram::validate_token(&token_input) {
            Ok(v) => v,
            Err(e) => return redirect_flash(back, "error", &e),
        };
        let info = match telegram::get_me(&state.http, &state.cfg.telegram_api_base, &token).await {
            Ok(v) => v,
            Err(e) => {
                return redirect_flash(
                    back,
                    "error",
                    &format!("Token bot tidak disimpan karena uji koneksi gagal: {e}"),
                )
            }
        };
        token_enc = match state.keys.encrypt_secret(&token) {
            Ok(v) => v,
            Err(e) => {
                return redirect_flash(back, "error", &format!("Gagal mengenkripsi token bot: {e}"))
            }
        };
        bot_username = info
            .username
            .clone()
            .unwrap_or_else(|| format!("bot-{}", info.id));
        token_changed = true;
    } else if token_enc.is_empty() {
        return redirect_flash(
            back,
            "error",
            "Token bot wajib diisi untuk koneksi pertama.",
        );
    }
    let res = sqlx::query(
        "UPDATE telegram_config
         SET enabled=$1, token_enc=$2, bot_username=$3, chat_ids=$4,
             notify_outage=$5, notify_power_failure=$6, notify_restore=$7,
             last_error=NULL,
             last_update_id=CASE WHEN $8 THEN 0 ELSE last_update_id END,
             last_checked_at=NULL,
             updated_at=now()
         WHERE id=1",
    )
    .bind(enabled)
    .bind(&token_enc)
    .bind(&bot_username)
    .bind(&chat_ids)
    .bind(notify_outage)
    .bind(notify_power_failure)
    .bind(notify_restore)
    .bind(token_changed)
    .execute(&state.pool)
    .await;
    match res {
        Ok(_) => {
            let _ = db::audit(
                &state.pool,
                Some(auth.id),
                &auth.email,
                "telegram.config",
                "telegram_config",
                "1",
                json!({
                    "enabled": enabled,
                    "token_changed": token_changed,
                    "bot_username": bot_username,
                    "chat_ids": chat_ids,
                    "notify_outage": notify_outage,
                    "notify_power_failure": notify_power_failure,
                    "notify_restore": notify_restore,
                }),
                ip_opt(&headers).as_deref(),
            )
            .await;
            let msg = if enabled {
                "Pengaturan bot Telegram disimpan. Worker akan terhubung dan mulai polling perintah/alert."
            } else {
                "Pengaturan bot Telegram disimpan; koneksi bot dinonaktifkan."
            };
            redirect_flash(back, "notice", msg)
        }
        Err(e) => redirect_flash(
            back,
            "error",
            &format!("Gagal menyimpan pengaturan bot: {e}"),
        ),
    }
}

pub async fn post_telegram_test(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let back = "/settings/telegram";
    let auth = match require_page(&state.pool, &headers).await {
        Ok(a) => a,
        Err(_) => return redirect_to("/login"),
    };
    if let Err(e) = require_role(&auth, "admin") {
        return e.into_response();
    }
    if let Err(e) = verify_csrf(&auth, csrf_from(&form)) {
        return redirect_flash(back, "error", &format!("{e:?}"));
    }
    let cfg = match telegram::load_config(&state.pool).await {
        Ok(c) => c,
        Err(e) => {
            return redirect_flash(back, "error", &format!("Gagal memuat konfigurasi bot: {e}"))
        }
    };
    let token = match state.keys.decrypt_secret(Some(&cfg.token_enc)) {
        Ok(t) if !t.is_empty() => t,
        Ok(_) => return redirect_flash(back, "error", "Token bot belum diisi."),
        Err(e) => {
            return redirect_flash(back, "error", &format!("Gagal mendekripsi token bot: {e}"))
        }
    };
    match telegram::get_me(&state.http, &state.cfg.telegram_api_base, &token).await {
        Ok(info) => {
            let username = info
                .username
                .clone()
                .unwrap_or_else(|| format!("bot-{}", info.id));
            let _ = sqlx::query(
                "UPDATE telegram_config SET bot_username=$1, last_error=NULL, last_checked_at=now(), updated_at=now() WHERE id=1",
            )
            .bind(&username)
            .execute(&state.pool)
            .await;
            let _ = db::audit(
                &state.pool,
                Some(auth.id),
                &auth.email,
                "telegram.test",
                "telegram_config",
                "1",
                json!({"ok": true, "bot_username": username}),
                ip_opt(&headers).as_deref(),
            )
            .await;
            redirect_flash(
                back,
                "notice",
                &format!("Koneksi bot berhasil: @{username}"),
            )
        }
        Err(e) => {
            let msg = e.chars().take(400).collect::<String>();
            let _ = sqlx::query(
                "UPDATE telegram_config SET last_error=$1, last_checked_at=now(), updated_at=now() WHERE id=1",
            )
            .bind(&msg)
            .execute(&state.pool)
            .await;
            let _ = db::audit(
                &state.pool,
                Some(auth.id),
                &auth.email,
                "telegram.test",
                "telegram_config",
                "1",
                json!({"ok": false, "error": msg}),
                ip_opt(&headers).as_deref(),
            )
            .await;
            redirect_flash(back, "error", &format!("Uji koneksi bot gagal: {msg}"))
        }
    }
}

pub async fn post_telegram_test_message(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let back = "/settings/telegram";
    let auth = match require_page(&state.pool, &headers).await {
        Ok(a) => a,
        Err(_) => return redirect_to("/login"),
    };
    if let Err(e) = require_role(&auth, "admin") {
        return e.into_response();
    }
    if let Err(e) = verify_csrf(&auth, csrf_from(&form)) {
        return redirect_flash(back, "error", &format!("{e:?}"));
    }
    let text =
        "✅ Tes pesan bot Power Monitoring berhasil. Gunakan /help untuk melihat perintah chat.";
    match telegram::send_test_message(&state, text).await {
        Ok(count) => {
            let _ = db::audit(
                &state.pool,
                Some(auth.id),
                &auth.email,
                "telegram.test_message",
                "telegram_config",
                "1",
                json!({"ok": true, "sent": count}),
                ip_opt(&headers).as_deref(),
            )
            .await;
            redirect_flash(
                back,
                "notice",
                &format!("Pesan uji terkirim ke {count} chat."),
            )
        }
        Err(e) => redirect_flash(back, "error", &format!("Gagal mengirim pesan uji: {e}")),
    }
}

// ============================================================================
// Firmware & OTA
// ============================================================================

pub async fn post_firmware_upload(
    State(state): State<AppState>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> Response {
    let back = "/firmware";
    let auth = match require_page(&state.pool, &headers).await {
        Ok(a) => a,
        Err(_) => return redirect_to("/login"),
    };
    if let Err(e) = require_role(&auth, "admin") {
        return e.into_response();
    }

    let mut fields: HashMap<String, String> = HashMap::new();
    let mut file_bytes: Option<Vec<u8>> = None;
    let mut file_name = "firmware.bin".to_string();
    loop {
        match multipart.next_field().await {
            Ok(Some(field)) => {
                let name = field.name().unwrap_or("").to_string();
                if name == "file" {
                    if let Some(fname) = field.file_name() {
                        file_name = fname
                            .chars()
                            .rev()
                            .take(128)
                            .collect::<String>()
                            .chars()
                            .rev()
                            .collect::<String>();
                        file_name = file_name
                            .rsplit(['/', '\\'])
                            .next()
                            .unwrap_or("firmware.bin")
                            .to_string();
                    }
                    match field.bytes().await {
                        Ok(b) => file_bytes = Some(b.to_vec()),
                        Err(e) => {
                            return redirect_flash(
                                back,
                                "error",
                                &format!("Gagal membaca file firmware: {e}"),
                            )
                        }
                    }
                } else {
                    match field.text().await {
                        Ok(t) => {
                            fields.insert(name, t);
                        }
                        Err(e) => {
                            return redirect_flash(
                                back,
                                "error",
                                &format!("Gagal membaca field '{name}': {e}"),
                            )
                        }
                    }
                }
            }
            Ok(None) => break,
            Err(e) => {
                return redirect_flash(back, "error", &format!("Form upload tidak valid: {e}"))
            }
        }
    }
    let csrf = fields.get("_csrf").map(String::as_str).unwrap_or("");
    if let Err(e) = verify_csrf(&auth, csrf) {
        return redirect_flash(back, "error", &format!("{e:?}"));
    }
    let Some(bytes) = file_bytes else {
        return redirect_flash(back, "error", "File firmware wajib dipilih.");
    };
    if bytes.is_empty() {
        return redirect_flash(back, "error", "File firmware kosong.");
    }
    let kind = match DeviceKind::parse(fields.get("kind").map(String::as_str).unwrap_or("")) {
        Some(k) => k,
        None => return redirect_flash(back, "error", "Jenis perangkat tidak valid."),
    };
    let version = fields.get("version").map(|s| s.trim()).unwrap_or("");
    let version_code: i64 = match fields
        .get("version_code")
        .and_then(|s| s.trim().parse().ok())
    {
        Some(v) if v > 0 => v,
        _ => return redirect_flash(back, "error", "Version code harus bilangan bulat > 0."),
    };
    let hardware_model = fields
        .get("hardware_model")
        .map(|s| s.trim())
        .unwrap_or("esp32");
    let hardware_revision = fields
        .get("hardware_revision")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let anti_rollback: i64 = match fields
        .get("anti_rollback")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match raw.parse::<i64>() {
            Ok(v) if v >= 0 => v,
            _ => return redirect_flash(back, "error", "Anti-rollback counter tidak valid."),
        },
        None => version_code,
    };
    let release_notes = fields.get("release_notes").map(|s| s.trim()).unwrap_or("");

    let input = NewArtifact {
        kind,
        version,
        version_code,
        hardware_model,
        hardware_revision,
        anti_rollback,
        release_notes,
        filename: &file_name,
        bytes: &bytes,
        uploaded_by: Some(auth.id),
    };
    match ota::store_artifact(&state, input).await {
        Ok(a) => {
            let _ = db::audit(&state.pool, Some(auth.id), &auth.email, "artifact.upload", "firmware_artifact", &a.id.to_string(), json!({"kind": a.kind, "version": a.version, "sha256": a.sha256, "size": a.size_bytes}), ip_opt(&headers).as_deref()).await;
            redirect_flash(back, "notice", &format!("Firmware {} v{} lolos validasi dan disimpan sebagai draft ({}). Rilis artefak untuk menjadwalkan OTA.", kind_short(kind), version, crate::web::common::fmt_bytes(bytes.len() as i64)))
        }
        Err(e) => redirect_flash(back, "error", &format!("Firmware ditolak: {e}")),
    }
}

fn kind_short(kind: DeviceKind) -> &'static str {
    crate::web::views::kind_short(kind.as_str())
}

pub async fn post_artifact_release(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let back = "/firmware";
    let auth = match require_page(&state.pool, &headers).await {
        Ok(a) => a,
        Err(_) => return redirect_to("/login"),
    };
    if let Err(e) = require_role(&auth, "admin") {
        return e.into_response();
    }
    if let Err(e) = verify_csrf(&auth, csrf_from(&form)) {
        return redirect_flash(back, "error", &format!("{e:?}"));
    }
    match ota::set_artifact_status(
        &state,
        id,
        "released",
        Some(auth.id),
        &auth.email,
        ip_opt(&headers).as_deref(),
    )
    .await
    {
        Ok(()) => redirect_flash(
            back,
            "notice",
            "Artefak dirilis. Sekarang dapat dipilih dalam deployment OTA.",
        ),
        Err(e) => redirect_flash(back, "error", &format!("Gagal merilis artefak: {e}")),
    }
}

pub async fn post_artifact_revoke(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let back = "/firmware";
    let auth = match require_page(&state.pool, &headers).await {
        Ok(a) => a,
        Err(_) => return redirect_to("/login"),
    };
    if let Err(e) = require_role(&auth, "admin") {
        return e.into_response();
    }
    if let Err(e) = verify_csrf(&auth, csrf_from(&form)) {
        return redirect_flash(back, "error", &format!("{e:?}"));
    }
    match ota::set_artifact_status(
        &state,
        id,
        "revoked",
        Some(auth.id),
        &auth.email,
        ip_opt(&headers).as_deref(),
    )
    .await
    {
        Ok(()) => {
            // Cancel queued jobs for revoked artifacts immediately.
            let jobs: Vec<(Uuid,)> = sqlx::query_as(
                "SELECT id FROM ota_jobs WHERE artifact_id=$1 AND state IN ('queued','offered')",
            )
            .bind(id)
            .fetch_all(&state.pool)
            .await
            .unwrap_or_default();
            for (jid,) in jobs {
                let _ = sqlx::query("UPDATE ota_jobs SET state='canceled', error_code='artifact_revoked', finished_at=now(), updated_at=now() WHERE id=$1 AND state IN ('queued','offered')")
                    .bind(jid)
                    .execute(&state.pool)
                    .await;
                let _ = sqlx::query("INSERT INTO ota_job_events(job_id, state, message) VALUES ($1,'canceled','artefak dicabut (revoked)')")
                    .bind(jid)
                    .execute(&state.pool)
                    .await;
            }
            redirect_flash(back, "notice", "Artefak dicabut. Job antrean yang memakai artefak ini dibatalkan; perangkat yang sudah selesai tidak diubah.")
        }
        Err(e) => redirect_flash(back, "error", &format!("Gagal mencabut artefak: {e}")),
    }
}

#[derive(Debug, Deserialize)]
pub struct DeployForm {
    pub _csrf: String,
    pub artifact_id: Uuid,
    pub target: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub max_attempts: Option<String>,
    #[serde(default)]
    pub failure_threshold: Option<String>,
}

pub async fn post_deploy(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<DeployForm>,
) -> Response {
    let back = "/firmware";
    let auth = match require_page(&state.pool, &headers).await {
        Ok(a) => a,
        Err(_) => return redirect_to("/login"),
    };
    if let Err(e) = require_role(&auth, "operator") {
        return e.into_response();
    }
    if let Err(e) = verify_csrf(&auth, &form._csrf) {
        return redirect_flash(back, "error", &format!("{e:?}"));
    }
    let parts: Vec<&str> = form.target.splitn(4, '|').collect();
    if parts.len() != 4 {
        return redirect_flash(
            back,
            "error",
            "Target perangkat tidak valid. Muat ulang halaman lalu coba lagi.",
        );
    }
    let Some(kind) = DeviceKind::parse(parts[0]) else {
        return redirect_flash(back, "error", "Jenis target tidak dikenal.");
    };
    let (Ok(target_id), Ok(pair_id)) = (Uuid::parse_str(parts[1]), Uuid::parse_str(parts[2]))
    else {
        return redirect_flash(back, "error", "ID target/pair tidak valid.");
    };
    let max_attempts: i32 = form
        .max_attempts
        .as_deref()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(3);
    let failure_threshold: i32 = form
        .failure_threshold
        .as_deref()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(1);
    let input = NewDeployment {
        artifact_id: form.artifact_id,
        name: form.name.trim().to_string(),
        max_attempts,
        failure_threshold,
        targets: vec![OtaTarget {
            kind,
            target_id,
            target_name: parts[3].to_string(),
            pair_id,
        }],
        created_by: Some(auth.id),
    };
    match ota::create_deployment(&state, input).await {
        Ok(dep_id) => {
            let _ = db::audit(&state.pool, Some(auth.id), &auth.email, "ota.deploy", "ota_deployment", &dep_id.to_string(), json!({"artifact_id": form.artifact_id, "target_kind": kind.as_str(), "target_id": target_id, "target_name": parts[3]}), ip_opt(&headers).as_deref()).await;
            redirect_flash("/ota", "notice", "Deployment OTA dibuat. Job akan dikirim saat backend MQTT terhubung dan gateway pair siap.")
        }
        Err(e) => redirect_flash(back, "error", &format!("Gagal membuat deployment: {e}")),
    }
}

pub async fn post_ota_cancel(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let back = format!("/ota/{id}");
    let auth = match require_page(&state.pool, &headers).await {
        Ok(a) => a,
        Err(_) => return redirect_to("/login"),
    };
    if let Err(e) = require_role(&auth, "operator") {
        return e.into_response();
    }
    if let Err(e) = verify_csrf(&auth, csrf_from(&form)) {
        return redirect_flash(&back, "error", &format!("{e:?}"));
    }
    match ota::cancel_job(
        &state,
        id,
        Some(auth.id),
        &auth.email,
        ip_opt(&headers).as_deref(),
    )
    .await
    {
        Ok(()) => redirect_flash(&back, "notice", "Job OTA dibatalkan."),
        Err(e) => redirect_flash(&back, "error", &format!("Tidak dapat membatalkan job: {e}")),
    }
}

pub async fn post_ota_retry(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let back = format!("/ota/{id}");
    let auth = match require_page(&state.pool, &headers).await {
        Ok(a) => a,
        Err(_) => return redirect_to("/login"),
    };
    if let Err(e) = require_role(&auth, "operator") {
        return e.into_response();
    }
    if let Err(e) = verify_csrf(&auth, csrf_from(&form)) {
        return redirect_flash(&back, "error", &format!("{e:?}"));
    }
    match ota::retry_job(
        &state,
        id,
        Some(auth.id),
        &auth.email,
        ip_opt(&headers).as_deref(),
    )
    .await
    {
        Ok(()) => redirect_flash(&back, "notice", "Job dijadwalkan ulang."),
        Err(e) => redirect_flash(
            &back,
            "error",
            &format!("Tidak dapat mencoba ulang job: {e}"),
        ),
    }
}

// ============================================================================
// Reports
// ============================================================================

#[derive(Debug, Deserialize)]
pub struct ReportForm {
    pub _csrf: String,
    #[serde(default)]
    pub week_start: String,
    #[serde(default)]
    pub panel: String,
}

pub async fn post_report_generate(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<ReportForm>,
) -> Response {
    let back = "/reports";
    let auth = match require_page(&state.pool, &headers).await {
        Ok(a) => a,
        Err(_) => return redirect_to("/login"),
    };
    if let Err(e) = require_role(&auth, "operator") {
        return e.into_response();
    }
    if let Err(e) = verify_csrf(&auth, &form._csrf) {
        return redirect_flash(back, "error", &format!("{e:?}"));
    }
    let week_start = if form.week_start.trim().is_empty() {
        crate::web::common::previous_monday_wib()
    } else {
        match crate::web::common::naive_date_from_str(&form.week_start) {
            Some(d) => d,
            None => {
                return redirect_flash(back, "error", "Tanggal tidak valid (format YYYY-MM-DD).")
            }
        }
    };
    if week_start > Utc::now().date_naive() + Duration::days(1) {
        return redirect_flash(back, "error", "Tanggal laporan tidak boleh di masa depan.");
    }
    if chrono::Datelike::weekday(&week_start) != chrono::Weekday::Mon {
        return redirect_flash(
            back,
            "error",
            "Tanggal harus hari Senin (awal minggu laporan).",
        );
    }
    let panel = form.panel.trim();
    if panel.is_empty() {
        return redirect_flash(back, "error", "Pilih panel untuk laporan mingguan.");
    }
    match reports::generate_weekly_report(&state, week_start, Some(auth.id), panel).await {
        Ok((id, filename)) => redirect_flash(
            back,
            "notice",
            &format!(
                "Laporan {filename} berhasil dibuat (ID {}).",
                &id.simple().to_string()[..8]
            ),
        ),
        Err(e) => redirect_flash(back, "error", &format!("Gagal membuat laporan: {e}")),
    }
}

pub async fn get_report_download(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Response, AppError> {
    let _auth = require_page(&state.pool, &headers).await?;
    let row: Option<(String, chrono::NaiveDate)> =
        sqlx::query_as("SELECT filename, week_start FROM reports WHERE id=$1")
            .bind(id)
            .fetch_optional(&state.pool)
            .await?;
    let Some((filename, _)) = row else {
        return Err(AppError::NotFound("Laporan tidak ditemukan.".into()));
    };
    let safe_name: String = filename
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .collect();
    if safe_name.is_empty() || !safe_name.ends_with(".xlsx") {
        return Err(AppError::NotFound("Nama file laporan tidak valid.".into()));
    }
    let path = state
        .cfg
        .artifact_dir
        .join("reports")
        .join(format!("{id}.xlsx"));
    let bytes = tokio::fs::read(&path)
        .await
        .map_err(|_| AppError::NotFound("File laporan tidak ditemukan di penyimpanan.".into()))?;
    Response::builder()
        .status(StatusCode::OK)
        .header(
            header::CONTENT_TYPE,
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        )
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{safe_name}\""),
        )
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(bytes))
        .map_err(|e| AppError::Internal(e.into()))
}

// ============================================================================
// Users
// ============================================================================

#[derive(Debug, Deserialize)]
pub struct NewUserForm {
    pub _csrf: String,
    pub name: String,
    pub email: String,
    pub role: String,
    pub password: String,
}

pub async fn post_user_create(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<NewUserForm>,
) -> Response {
    let back = "/users";
    let auth = match require_page(&state.pool, &headers).await {
        Ok(a) => a,
        Err(_) => return redirect_to("/login"),
    };
    if let Err(e) = require_role(&auth, "admin") {
        return e.into_response();
    }
    if let Err(e) = verify_csrf(&auth, &form._csrf) {
        return redirect_flash(back, "error", &format!("{e:?}"));
    }
    let name = form.name.trim().to_string();
    let email = form.email.trim().to_lowercase();
    if name.is_empty() || name.len() > 100 {
        return redirect_flash(back, "error", "Nama wajib diisi (maksimal 100 karakter).");
    }
    if !email.contains('@') || email.len() > 254 {
        return redirect_flash(back, "error", "Email tidak valid.");
    }
    if !["viewer", "operator", "admin"].contains(&form.role.as_str()) {
        return redirect_flash(back, "error", "Peran tidak dikenal.");
    }
    if form.password.chars().count() < 10 {
        return redirect_flash(back, "error", "Kata sandi minimal 10 karakter.");
    }
    let exists: i64 = sqlx::query_scalar("SELECT count(*) FROM users WHERE lower(email)=$1")
        .bind(&email)
        .fetch_one(&state.pool)
        .await
        .unwrap_or(0);
    if exists > 0 {
        return redirect_flash(back, "error", "Email sudah terdaftar.");
    }
    let hash = match crate::crypto::hash_password(&form.password) {
        Ok(h) => h,
        Err(e) => {
            return redirect_flash(
                back,
                "error",
                &format!("Gagal membuat hash kata sandi: {e}"),
            )
        }
    };
    let id = Uuid::new_v4();
    match sqlx::query(
        "INSERT INTO users(id, email, name, password_hash, role) VALUES ($1,$2,$3,$4,$5)",
    )
    .bind(id)
    .bind(&email)
    .bind(&name)
    .bind(&hash)
    .bind(&form.role)
    .execute(&state.pool)
    .await
    {
        Ok(_) => {
            let _ = db::audit(
                &state.pool,
                Some(auth.id),
                &auth.email,
                "user.create",
                "user",
                &id.to_string(),
                json!({"email": email, "role": form.role}),
                ip_opt(&headers).as_deref(),
            )
            .await;
            redirect_flash(
                back,
                "notice",
                &format!("Pengguna {email} dibuat dengan peran {}.", form.role),
            )
        }
        Err(e) => redirect_flash(back, "error", &format!("Gagal membuat pengguna: {e}")),
    }
}

// ============================================================================
// Inventory enrollment (sites, gateway pairs, nodes)
// ============================================================================

fn valid_slug(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 40
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

fn valid_mac_opt(s: &str) -> Option<bool> {
    let t = s.trim();
    if t.is_empty() {
        return Some(true);
    }
    let parts: Vec<&str> = t.split(':').collect();
    Some(
        parts.len() == 6
            && parts
                .iter()
                .all(|p| p.len() == 2 && p.chars().all(|c| c.is_ascii_hexdigit())),
    )
}

fn normalize_mac(s: &str) -> Option<String> {
    let t = s.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.to_ascii_uppercase())
    }
}

pub async fn post_pair_create(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let back = "/gateways";
    let auth = match require_page(&state.pool, &headers).await {
        Ok(a) => a,
        Err(_) => return redirect_to("/login"),
    };
    if let Err(e) = require_role(&auth, "admin") {
        return e.into_response();
    }
    if let Err(e) = verify_csrf(&auth, csrf_from(&form)) {
        return redirect_flash(back, "error", &format!("{e:?}"));
    }
    let get = |k: &str| {
        form.get(k)
            .map(|v| v.trim().to_string())
            .unwrap_or_default()
    };
    let site_name = get("site_name");
    let site_slug = get("site_slug").to_ascii_lowercase();
    let pair_name = get("pair_name");
    let pair_slug = get("pair_slug").to_ascii_lowercase();
    let uplink_name = get("uplink_name");
    let uplink_model = if get("uplink_model").is_empty() {
        "esp32-eth01".into()
    } else {
        get("uplink_model")
    };
    let uplink_mac = get("uplink_mac");
    let radio_name = get("radio_name");
    let radio_model = if get("radio_model").is_empty() {
        "esp32".into()
    } else {
        get("radio_model")
    };
    let radio_mac = get("radio_mac");
    if site_name.is_empty()
        || pair_name.is_empty()
        || uplink_name.is_empty()
        || radio_name.is_empty()
    {
        return redirect_flash(
            back,
            "error",
            "Nama situs, pair, Gateway 2, dan Gateway 1 wajib diisi.",
        );
    }
    if !valid_slug(&site_slug) || !valid_slug(&pair_slug) {
        return redirect_flash(back, "error", "Slug situs/pair hanya boleh huruf kecil, angka, '-' atau '_' (maks 40). Slug dipakai di topik MQTT.");
    }
    if valid_mac_opt(&uplink_mac) != Some(true) || valid_mac_opt(&radio_mac) != Some(true) {
        return redirect_flash(
            back,
            "error",
            "Format MAC harus AA:BB:CC:DD:EE:FF (boleh kosong).",
        );
    }
    let mut tx = match state.pool.begin().await {
        Ok(t) => t,
        Err(e) => return redirect_flash(back, "error", &format!("Database error: {e}")),
    };
    let result: Result<(Uuid, Uuid), sqlx::Error> = async {
        let existing_site: Option<Uuid> = sqlx::query_scalar("SELECT id FROM sites WHERE slug=$1")
            .bind(&site_slug)
            .fetch_optional(&mut *tx)
            .await?;
        let site_id = match existing_site {
            Some(id) => id,
            None => {
                let id = Uuid::new_v4();
                sqlx::query("INSERT INTO sites(id, slug, name) VALUES ($1,$2,$3)")
                    .bind(id)
                    .bind(&site_slug)
                    .bind(&site_name)
                    .execute(&mut *tx)
                    .await?;
                id
            }
        };
        let pair_exists: i64 = sqlx::query_scalar("SELECT count(*) FROM gateway_pairs WHERE site_id=$1 AND slug=$2")
            .bind(site_id)
            .bind(&pair_slug)
            .fetch_one(&mut *tx)
            .await?;
        if pair_exists > 0 {
            return Err(sqlx::Error::Protocol("PAIR_EXISTS".into()));
        }
        let pair_id = Uuid::new_v4();
        let any_legacy: i64 = sqlx::query_scalar("SELECT count(*) FROM gateway_pairs WHERE legacy_source=TRUE")
            .fetch_one(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO gateway_pairs(id, site_id, slug, name, legacy_source) VALUES ($1,$2,$3,$4,$5)")
            .bind(pair_id)
            .bind(site_id)
            .bind(&pair_slug)
            .bind(&pair_name)
            .bind(any_legacy == 0)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO gateways(id, pair_id, role, name, hardware_model, mac) VALUES ($1,$2,'uplink',$3,$4,$5), ($6,$2,'radio',$7,$8,$9)",
        )
        .bind(Uuid::new_v4())
        .bind(pair_id)
        .bind(&uplink_name)
        .bind(&uplink_model)
        .bind(normalize_mac(&uplink_mac))
        .bind(Uuid::new_v4())
        .bind(&radio_name)
        .bind(&radio_model)
        .bind(normalize_mac(&radio_mac))
        .execute(&mut *tx)
        .await?;
        Ok((site_id, pair_id))
    }
    .await;
    match result {
        Ok((site_id, pair_id)) => {
            if let Err(e) = tx.commit().await {
                return redirect_flash(back, "error", &format!("Gagal menyimpan: {e}"));
            }
            let _ = db::audit(
                &state.pool,
                Some(auth.id),
                &auth.email,
                "inventory.pair.create",
                "gateway_pair",
                &pair_id.to_string(),
                json!({"site_id": site_id, "site_slug": site_slug, "pair_slug": pair_slug, "pair_name": pair_name}),
                ip_opt(&headers).as_deref(),
            )
            .await;
            redirect_flash(
                back,
                "notice",
                &format!(
                    "Gateway pair '{pair_name}' terdaftar di topik pm/{site_slug}/{pair_slug}/#."
                ),
            )
        }
        Err(sqlx::Error::Protocol(ref m)) if m == "PAIR_EXISTS" => redirect_flash(
            back,
            "error",
            "Gateway pair dengan slug tersebut sudah ada pada situs ini.",
        ),
        Err(e) => redirect_flash(
            back,
            "error",
            &format!("Gagal mendaftarkan gateway pair: {e}"),
        ),
    }
}

pub async fn post_node_create(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let back = "/nodes";
    let auth = match require_page(&state.pool, &headers).await {
        Ok(a) => a,
        Err(_) => return redirect_to("/login"),
    };
    if let Err(e) = require_role(&auth, "operator") {
        return e.into_response();
    }
    if let Err(e) = verify_csrf(&auth, csrf_from(&form)) {
        return redirect_flash(back, "error", &format!("{e:?}"));
    }
    let get = |k: &str| {
        form.get(k)
            .map(|v| v.trim().to_string())
            .unwrap_or_default()
    };
    let pair_id = match Uuid::parse_str(&get("pair_id")) {
        Ok(id) => id,
        Err(_) => return redirect_flash(back, "error", "Pilih gateway pair yang valid."),
    };
    let kind = match DeviceKind::parse(&get("kind")) {
        Some(k @ (DeviceKind::NodePanel | DeviceKind::NodeAlert)) => k,
        _ => {
            return redirect_flash(
                back,
                "error",
                "Jenis node harus node-panel atau node-alert.",
            )
        }
    };
    let node_id = get("node_id");
    let name = get("name");
    let mac = get("mac");
    let model = if get("hardware_model").is_empty() {
        "esp32".into()
    } else {
        get("hardware_model")
    };
    if node_id.is_empty()
        || node_id.len() > 32
        || node_id.chars().any(|c| c.is_whitespace() || c == '/')
    {
        return redirect_flash(
            back,
            "error",
            "Node ID wajib diisi, maksimal 32 karakter tanpa spasi atau '/'.",
        );
    }
    if name.is_empty() || name.len() > 80 {
        return redirect_flash(
            back,
            "error",
            "Nama node wajib diisi (maksimal 80 karakter).",
        );
    }
    if valid_mac_opt(&mac) != Some(true) {
        return redirect_flash(
            back,
            "error",
            "Format MAC harus AA:BB:CC:DD:EE:FF (boleh kosong, tetapi OTA node membutuhkannya).",
        );
    }
    let pair_exists: i64 = sqlx::query_scalar("SELECT count(*) FROM gateway_pairs WHERE id=$1")
        .bind(pair_id)
        .fetch_one(&state.pool)
        .await
        .unwrap_or(0);
    if pair_exists == 0 {
        return redirect_flash(back, "error", "Gateway pair tidak ditemukan.");
    }
    // Panel metadata: required for node-panel, absent for alert nodes.
    let (panel_id, capacity_kva, tariff): (Option<i32>, Option<f64>, Option<f64>) =
        if kind == DeviceKind::NodePanel {
            let pid_raw = get("panel_id");
            let pid: i32 = match pid_raw.parse::<i32>() {
                Ok(v) if (1..=65535).contains(&v) => v,
                _ => {
                    return redirect_flash(
                        back,
                        "error",
                        "panel_id untuk node panel wajib berupa bilangan bulat 1–65535.",
                    )
                }
            };
            let cap_raw = get("capacity_kva");
            let cap: f64 = if cap_raw.is_empty() {
                33.0
            } else {
                match cap_raw.parse::<f64>() {
                    Ok(v) if v.is_finite() && v > 0.0 && v <= 1_000_000.0 => v,
                    _ => return redirect_flash(back, "error", "capacity_kva harus angka > 0."),
                }
            };
            let tariff_raw = get("tariff");
            let tariff: f64 = if tariff_raw.is_empty() {
                1444.7
            } else {
                match tariff_raw.parse::<f64>() {
                    Ok(v) if v.is_finite() && (0.0..=1_000_000_000.0).contains(&v) => v,
                    _ => return redirect_flash(back, "error", "tariff harus angka >= 0."),
                }
            };
            (Some(pid), Some(cap), Some(tariff))
        } else {
            (None, None, None)
        };
    let id = Uuid::new_v4();
    let mac_opt = normalize_mac(&mac);
    match sqlx::query(
        "INSERT INTO nodes(id, pair_id, kind, node_id, name, mac, hardware_model, panel_id, capacity_kva, tariff)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)",
    )
    .bind(id)
    .bind(pair_id)
    .bind(kind.as_str())
    .bind(&node_id)
    .bind(&name)
    .bind(&mac_opt)
    .bind(&model)
    .bind(panel_id)
    .bind(capacity_kva)
    .bind(tariff)
    .execute(&state.pool)
    .await
    {
        Ok(_) => {
            let _ = db::audit(
                &state.pool,
                Some(auth.id),
                &auth.email,
                "inventory.node.create",
                "node",
                &id.to_string(),
                json!({"pair_id": pair_id, "kind": kind.as_str(), "node_id": node_id, "mac": mac_opt, "name": name, "panel_id": panel_id, "capacity_kva": capacity_kva, "tariff": tariff}),
                ip_opt(&headers).as_deref(),
            )
            .await;
            redirect_flash(back, "notice", &format!("Node {name} ({node_id}) terdaftar. Atur konfigurasi atau jadwalkan OTA dari halaman detail node."))
        }
        Err(e) => {
            let msg = e.to_string();
            if msg.contains("duplicate key") || msg.contains("unique") {
                redirect_flash(back, "error", "Node ID (tag panel harus unik di bucket), panel_id, atau MAC sudah dipakai.")
            } else {
                redirect_flash(back, "error", &format!("Gagal mendaftarkan node: {msg}"))
            }
        }
    }
}

/// Update editable panel metadata (name, panel_id, capacity_kva, tariff).
/// Node ID / MAC stay immutable after enrollment; replace + enroll instead.
pub async fn post_node_metadata(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let back = format!("/nodes/{id}");
    let auth = match require_page(&state.pool, &headers).await {
        Ok(a) => a,
        Err(_) => return redirect_to("/login"),
    };
    if let Err(e) = require_role(&auth, "operator") {
        return e.into_response();
    }
    if let Err(e) = verify_csrf(&auth, csrf_from(&form)) {
        return redirect_flash(&back, "error", &format!("{e:?}"));
    }
    let node: Option<crate::models::NodeRow> =
        match sqlx::query_as("SELECT * FROM nodes WHERE id=$1")
            .bind(id)
            .fetch_optional(&state.pool)
            .await
        {
            Ok(v) => v,
            Err(e) => return redirect_flash(&back, "error", &format!("Gagal memuat node: {e}")),
        };
    let Some(node) = node else {
        return redirect_flash("/nodes", "error", "Node tidak ditemukan.");
    };
    let get = |k: &str| {
        form.get(k)
            .map(|v| v.trim().to_string())
            .unwrap_or_default()
    };
    let name = get("name");
    if name.is_empty() || name.len() > 80 {
        return redirect_flash(
            &back,
            "error",
            "Nama node wajib diisi (maksimal 80 karakter).",
        );
    }
    let mut panel_id = node.panel_id;
    let mut capacity_kva = node.capacity_kva;
    let mut tariff = node.tariff;
    if node.kind == "node-panel" {
        let pid: i32 = match get("panel_id").parse::<i32>() {
            Ok(v) if (1..=65535).contains(&v) => v,
            _ => return redirect_flash(&back, "error", "panel_id harus bilangan bulat 1–65535."),
        };
        let cap: f64 = match get("capacity_kva").parse::<f64>() {
            Ok(v) if v.is_finite() && v > 0.0 && v <= 1_000_000.0 => v,
            _ => return redirect_flash(&back, "error", "capacity_kva harus angka > 0."),
        };
        let tar: f64 = match get("tariff").parse::<f64>() {
            Ok(v) if v.is_finite() && (0.0..=1_000_000_000.0).contains(&v) => v,
            _ => return redirect_flash(&back, "error", "tariff harus angka >= 0."),
        };
        panel_id = Some(pid);
        capacity_kva = Some(cap);
        tariff = Some(tar);
    }
    match sqlx::query(
        "UPDATE nodes SET name=$2, panel_id=$3, capacity_kva=$4, tariff=$5 WHERE id=$1 AND archived_at IS NULL",
    )
    .bind(id)
    .bind(&name)
    .bind(panel_id)
    .bind(capacity_kva)
    .bind(tariff)
    .execute(&state.pool)
    .await
    {
        Ok(r) if r.rows_affected() > 0 => {
            let _ = db::audit(
                &state.pool,
                Some(auth.id),
                &auth.email,
                "inventory.node.metadata",
                "node",
                &id.to_string(),
                json!({"name": name, "panel_id": panel_id, "capacity_kva": capacity_kva, "tariff": tariff}),
                ip_opt(&headers).as_deref(),
            )
            .await;
            redirect_flash(&back, "notice", "Metadata node diperbarui. Link dashboard dan laporan memakai nilai terbaru.")
        }
        Ok(_) => redirect_flash("/nodes", "error", "Node tidak ditemukan atau sudah diarsipkan."),
        Err(e) => {
            let msg = e.to_string();
            if msg.contains("duplicate key") || msg.contains("unique") {
                redirect_flash(&back, "error", "panel_id sudah dipakai node panel lain pada gateway pair ini.")
            } else {
                redirect_flash(&back, "error", &format!("Gagal memperbarui metadata: {msg}"))
            }
        }
    }
}

pub async fn post_node_archive(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let back = format!("/nodes/{id}");
    let auth = match require_page(&state.pool, &headers).await {
        Ok(a) => a,
        Err(_) => return redirect_to("/login"),
    };
    if let Err(e) = require_role(&auth, "operator") {
        return e.into_response();
    }
    if let Err(e) = verify_csrf(&auth, csrf_from(&form)) {
        return redirect_flash(&back, "error", &format!("{e:?}"));
    }
    let active: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM ota_jobs WHERE target_id=$1 AND state NOT IN ('healthy','rolled_back','failed','canceled','expired')",
    )
    .bind(id)
    .fetch_one(&state.pool)
    .await
    .unwrap_or(0);
    if active > 0 {
        return redirect_flash(
            &back,
            "error",
            "Node masih memiliki job OTA aktif; selesaikan atau batalkan job terlebih dahulu.",
        );
    }
    match sqlx::query(
        "UPDATE nodes SET archived_at=now(), online=FALSE WHERE id=$1 AND archived_at IS NULL",
    )
    .bind(id)
    .execute(&state.pool)
    .await
    {
        Ok(r) if r.rows_affected() > 0 => {
            let _ = db::audit(
                &state.pool,
                Some(auth.id),
                &auth.email,
                "inventory.node.archive",
                "node",
                &id.to_string(),
                json!({}),
                ip_opt(&headers).as_deref(),
            )
            .await;
            redirect_flash("/nodes", "notice", "Node diarsipkan dan tidak lagi muncul di daftar aktif. Riwayat OTA/audit tetap tersimpan.")
        }
        Ok(_) => redirect_flash(
            "/nodes",
            "error",
            "Node tidak ditemukan atau sudah diarsipkan.",
        ),
        Err(e) => redirect_flash(&back, "error", &format!("Gagal mengarsipkan node: {e}")),
    }
}

#[allow(dead_code)]
fn _keep_date(_: NaiveDate) {}

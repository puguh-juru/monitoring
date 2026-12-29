use crate::auth::require_api;
use crate::error::AppError;
use crate::models::{FirmwareArtifactRow, GatewayRow, NodeRow, OtaJobRow};
use crate::ota::artifact_path;
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::Utc;
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

pub async fn health(State(_state): State<AppState>) -> Json<serde_json::Value> {
    Json(json!({"status": "ok", "service": "powerd", "version": env!("CARGO_PKG_VERSION")}))
}

pub async fn ready(State(state): State<AppState>) -> Response {
    let db_ok = sqlx::query_scalar::<_, i32>("SELECT 1")
        .fetch_one(&state.pool)
        .await
        .is_ok();
    let mqtt = state.mqtt.snapshot().await;
    let body = json!({
        "status": if db_ok { "ready" } else { "not_ready" },
        "database": db_ok,
        "mqtt_connected": mqtt.connected,
        "mqtt_detail": mqtt.detail,
        "time": Utc::now(),
    });
    let code = if db_ok {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (code, Json(body)).into_response()
}

pub async fn me(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, AppError> {
    let user = require_api(&state.pool, &headers).await?;
    Ok(Json(json!({
        "id": user.id, "email": user.email, "name": user.name, "role": user.role, "role_label": user.role_label(),
        "permissions": {"view": true, "operate": user.can_operate(), "admin": user.is_admin()}
    })))
}

pub async fn gateways(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, AppError> {
    require_api(&state.pool, &headers).await?;
    let pairs = crate::web::pages::load_topology(&state.pool).await?;
    Ok(Json(json!({"pairs": pairs})))
}

pub async fn gateway(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<GatewayRow>, AppError> {
    require_api(&state.pool, &headers).await?;
    let row: Option<GatewayRow> = sqlx::query_as("SELECT * FROM gateways WHERE id=$1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await?;
    row.map(Json)
        .ok_or_else(|| AppError::NotFound("Gateway tidak ditemukan.".into()))
}

pub async fn nodes(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<NodeRow>>, AppError> {
    require_api(&state.pool, &headers).await?;
    let rows: Vec<NodeRow> =
        sqlx::query_as("SELECT * FROM nodes WHERE archived_at IS NULL ORDER BY name")
            .fetch_all(&state.pool)
            .await?;
    Ok(Json(rows))
}

pub async fn ota_jobs(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<OtaJobRow>>, AppError> {
    require_api(&state.pool, &headers).await?;
    let rows: Vec<OtaJobRow> =
        sqlx::query_as("SELECT * FROM ota_jobs ORDER BY created_at DESC LIMIT 200")
            .fetch_all(&state.pool)
            .await?;
    Ok(Json(rows))
}

pub async fn ota_job(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_api(&state.pool, &headers).await?;
    let job: Option<OtaJobRow> = sqlx::query_as("SELECT * FROM ota_jobs WHERE id=$1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await?;
    let Some(job) = job else {
        return Err(AppError::NotFound("Job OTA tidak ditemukan.".into()));
    };
    let events: Vec<(String, String, chrono::DateTime<Utc>)> = sqlx::query_as(
        "SELECT state, message, created_at FROM ota_job_events WHERE job_id=$1 ORDER BY id ASC",
    )
    .bind(id)
    .fetch_all(&state.pool)
    .await?;
    let events: Vec<serde_json::Value> = events
        .into_iter()
        .map(|(state, message, created_at)| json!({"state": state, "message": message, "created_at": created_at}))
        .collect();
    Ok(Json(json!({"job": job, "events": events})))
}

#[derive(Debug, Deserialize)]
pub struct DownloadQuery {
    pub exp: i64,
    pub token: String,
}

/// Short-lived, device-facing artifact download. Authentication is the signed
/// URL (no session cookie); the device independently verifies SHA-256 and the
/// Ed25519 manifest before writing any OTA slot.
pub async fn artifact_download(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Query(q): Query<DownloadQuery>,
) -> Result<Response, AppError> {
    if q.exp < Utc::now().timestamp() {
        return Err(AppError::BadRequest(
            "Tautan unduhan firmware telah kedaluwarsa.".into(),
        ));
    }
    if !state
        .keys
        .verify_download_token(&id.to_string(), q.exp, &q.token)
    {
        return Err(AppError::BadRequest(
            "Token unduhan firmware tidak valid.".into(),
        ));
    }
    let art: Option<FirmwareArtifactRow> =
        sqlx::query_as("SELECT * FROM firmware_artifacts WHERE id=$1")
            .bind(id)
            .fetch_optional(&state.pool)
            .await?;
    let Some(art) = art else {
        return Err(AppError::NotFound("Artefak tidak ditemukan.".into()));
    };
    if art.status == "revoked" {
        return Err(AppError::Conflict("Artefak telah dicabut.".into()));
    }
    let path = artifact_path(&state, id);
    let bytes = tokio::fs::read(&path)
        .await
        .map_err(|_| AppError::NotFound("File artefak tidak ditemukan di penyimpanan.".into()))?;
    // Defense in depth: file must still match the signed hash.
    if crate::crypto::sha256_hex(&bytes) != art.sha256 {
        return Err(AppError::Internal(anyhow::anyhow!(
            "artifact file hash mismatch on disk"
        )));
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_LENGTH, bytes.len().to_string())
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(bytes))
        .map_err(|e| AppError::Internal(e.into()))
}

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::FromRow;
use uuid::Uuid;

#[derive(Debug, Clone, FromRow, Serialize)]
pub struct UserRow {
    pub id: Uuid,
    pub email: String,
    pub name: String,
    #[serde(skip_serializing)]
    pub password_hash: String,
    pub role: String,
    pub is_active: bool,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, FromRow)]
pub struct SessionUserRow {
    pub id: Uuid,
    pub email: String,
    pub name: String,
    pub role: String,
    pub csrf_token: String,
    pub token_hash: String,
}

#[derive(Debug, Clone, FromRow, Serialize)]
pub struct SiteRow {
    pub id: Uuid,
    pub slug: String,
    pub name: String,
    pub timezone: String,
    pub capacity_kva: f64,
    pub tariff: f64,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, FromRow, Serialize)]
pub struct PairRow {
    pub id: Uuid,
    pub site_id: Uuid,
    pub slug: String,
    pub name: String,
    pub legacy_source: bool,
    pub notes: String,
    pub created_at: DateTime<Utc>,
    #[sqlx(default)]
    pub site_slug: String,
    #[sqlx(default)]
    pub site_name: String,
}

#[derive(Debug, Clone, FromRow, Serialize)]
pub struct GatewayRow {
    pub id: Uuid,
    pub pair_id: Uuid,
    pub role: String,
    pub name: String,
    pub hardware_model: String,
    pub hardware_revision: String,
    pub mac: Option<String>,
    pub firmware_version: String,
    pub version_code: i64,
    pub config_revision: i32,
    pub last_seen_at: Option<DateTime<Utc>>,
    pub online: bool,
    pub state: Value,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, FromRow, Serialize)]
pub struct NodeRow {
    pub id: Uuid,
    pub pair_id: Uuid,
    pub kind: String,
    pub node_id: String,
    pub name: String,
    pub mac: Option<String>,
    pub hardware_model: String,
    pub hardware_revision: String,
    pub firmware_version: String,
    pub version_code: i64,
    pub config_revision: i32,
    pub last_seen_at: Option<DateTime<Utc>>,
    pub online: bool,
    pub battery_percent: Option<f64>,
    pub state: Value,
    pub archived_at: Option<DateTime<Utc>>,
    pub panel_id: Option<i32>,
    pub capacity_kva: Option<f64>,
    pub tariff: Option<f64>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, FromRow, Serialize)]
pub struct MqttProfileRow {
    pub id: Uuid,
    pub name: String,
    pub host: String,
    pub port: i32,
    pub tls: bool,
    pub client_id: String,
    pub username: Option<String>,
    #[serde(skip_serializing)]
    pub password_enc: Option<String>,
    pub keepalive_secs: i32,
    pub clean_session: bool,
    pub legacy_topics: bool,
    pub is_active: bool,
    pub created_by: Option<Uuid>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, FromRow, Serialize)]
pub struct InfluxProfileRow {
    pub id: Uuid,
    pub name: String,
    pub url: String,
    pub org: String,
    #[serde(skip_serializing)]
    pub token_enc: String,
    pub bucket: String,
    pub timeout_ms: i32,
    pub batch_size: i32,
    pub is_active: bool,
    pub created_by: Option<Uuid>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, FromRow, Serialize)]
pub struct TelegramConfigRow {
    pub id: i32,
    pub enabled: bool,
    #[serde(skip_serializing)]
    pub token_enc: String,
    pub bot_username: String,
    pub chat_ids: String,
    pub notify_outage: bool,
    pub notify_power_failure: bool,
    pub notify_restore: bool,
    pub last_update_id: i64,
    pub last_error: Option<String>,
    pub last_checked_at: Option<DateTime<Utc>>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, FromRow, Serialize)]
pub struct DeviceConfigRow {
    pub id: Uuid,
    pub pair_id: Uuid,
    pub target_kind: String,
    pub target_id: Uuid,
    pub target_name: String,
    pub revision: i32,
    pub config: Value,
    pub status: String,
    pub nonce: String,
    pub note: String,
    pub status_reason: Option<String>,
    pub last_dispatched_at: Option<DateTime<Utc>>,
    pub created_by: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, FromRow, Serialize)]
pub struct FirmwareArtifactRow {
    pub id: Uuid,
    pub kind: String,
    pub version: String,
    pub version_code: i64,
    pub hardware_model: String,
    pub hardware_revision: Option<String>,
    pub anti_rollback: i64,
    pub filename: String,
    pub size_bytes: i64,
    pub sha256: String,
    pub manifest: Value,
    #[serde(skip_serializing)]
    pub signature: String,
    pub public_key: String,
    pub key_id: String,
    pub status: String,
    pub release_notes: String,
    pub embedded_version: Option<String>,
    pub embedded_project: Option<String>,
    pub uploaded_by: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub released_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, FromRow, Serialize)]
pub struct OtaDeploymentRow {
    pub id: Uuid,
    pub artifact_id: Uuid,
    pub name: String,
    pub max_attempts: i32,
    pub failure_threshold: i32,
    pub status: String,
    pub created_by: Option<Uuid>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, FromRow, Serialize)]
pub struct OtaJobRow {
    pub id: Uuid,
    pub deployment_id: Uuid,
    pub artifact_id: Uuid,
    pub pair_id: Uuid,
    pub target_kind: String,
    pub target_id: Uuid,
    pub target_name: String,
    pub state: String,
    pub progress: i32,
    pub bytes_done: i64,
    pub bytes_total: i64,
    pub attempt: i32,
    pub error_code: Option<String>,
    pub details: Value,
    pub last_dispatched_at: Option<DateTime<Utc>>,
    pub created_by: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, FromRow, Serialize)]
pub struct AuditRow {
    pub id: i64,
    pub actor_user_id: Option<Uuid>,
    pub actor_email: String,
    pub action: String,
    pub entity_type: String,
    pub entity_id: String,
    pub detail: Value,
    pub ip: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OtaProgressMessage {
    pub job_id: Uuid,
    pub state: String,
    #[serde(default)]
    pub progress: Option<i32>,
    #[serde(default)]
    pub bytes_done: Option<i64>,
    #[serde(default)]
    pub bytes_total: Option<i64>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigAckMessage {
    pub assignment_id: Uuid,
    pub target_id: Option<Uuid>,
    pub revision: i32,
    pub status: String,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub nonce: Option<String>,
}

/// One canonical device status/heartbeat, accepted from `pm/.../status`.
/// Unknown fields are ignored; all fields optional except `online` handling.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StatusMessage {
    #[serde(default)]
    pub online: Option<bool>,
    #[serde(default)]
    pub firmware_version: Option<String>,
    #[serde(default)]
    pub version_code: Option<i64>,
    #[serde(default)]
    pub config_revision: Option<i32>,
    #[serde(default)]
    pub hardware_model: Option<String>,
    #[serde(default)]
    pub radio: Option<GatewayStatusPart>,
    #[serde(default)]
    pub nodes: Vec<NodeStatusPart>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(flatten)]
    pub extra: std::collections::BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct GatewayStatusPart {
    #[serde(default)]
    pub firmware_version: Option<String>,
    #[serde(default)]
    pub version_code: Option<i64>,
    #[serde(default)]
    pub config_revision: Option<i32>,
    #[serde(default)]
    pub online: Option<bool>,
    #[serde(default)]
    pub mac: Option<String>,
    #[serde(flatten)]
    pub extra: std::collections::BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct NodeStatusPart {
    pub node_id: String,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub mac: Option<String>,
    #[serde(default)]
    pub firmware_version: Option<String>,
    #[serde(default)]
    pub version_code: Option<i64>,
    #[serde(default)]
    pub config_revision: Option<i32>,
    #[serde(default)]
    pub battery_percent: Option<f64>,
    #[serde(default)]
    pub online: Option<bool>,
    #[serde(flatten)]
    pub extra: std::collections::BTreeMap<String, Value>,
}

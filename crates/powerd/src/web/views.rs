use crate::models::{DeviceConfigRow, FirmwareArtifactRow, OtaJobRow};
use crate::web::common::{fmt_bytes, fmt_wib, fmt_wib_short, short_hash, short_uuid};
use power_core::config::DeviceKind;
use power_core::ota::OtaState;

pub fn kind_label(kind: &str) -> &'static str {
    DeviceKind::parse(kind)
        .map(|k| k.label())
        .unwrap_or("Perangkat")
}

pub fn kind_short(kind: &str) -> &'static str {
    match kind {
        "gateway-uplink" => "Gateway 2",
        "gateway-radio" => "Gateway 1",
        "node-panel" => "Panel",
        "node-alert" => "Alert",
        _ => "Perangkat",
    }
}

pub fn config_status_view(status: &str) -> (&'static str, &'static str) {
    match status {
        "pending" => ("Menunggu", "muted"),
        "delivered" => ("Terkirim", "info"),
        "applied" => ("Diterapkan", "ok"),
        "rejected" => ("Ditolak", "danger"),
        "rolled_back" => ("Dikembalikan", "warn"),
        "expired" => ("Kedaluwarsa", "muted"),
        _ => ("Tidak diketahui", "muted"),
    }
}

pub fn artifact_status_view(status: &str) -> (&'static str, &'static str) {
    match status {
        "draft" => ("Draft", "muted"),
        "released" => ("Dirilis", "ok"),
        "deprecated" => ("Usang", "warn"),
        "revoked" => ("Dicabut", "danger"),
        _ => ("Tidak diketahui", "muted"),
    }
}

pub fn deployment_status_view(status: &str) -> (&'static str, &'static str) {
    match status {
        "active" => ("Aktif", "info"),
        "paused" => ("Dijeda", "warn"),
        "completed" => ("Selesai", "ok"),
        "canceled" => ("Dibatalkan", "muted"),
        _ => ("—", "muted"),
    }
}

#[derive(Debug, Clone)]
pub struct JobView {
    pub id: String,
    pub short_id: String,
    pub target_name: String,
    pub kind_short: &'static str,
    pub kind_label: &'static str,
    pub target_kind: String,
    pub pair_name: String,
    pub version: String,
    pub state: String,
    pub state_label: &'static str,
    pub badge_class: &'static str,
    pub progress: i32,
    pub progress_class: &'static str,
    pub attempt: i32,
    pub error: Option<String>,
    pub defer_reason: Option<String>,
    pub bytes_text: String,
    pub created: String,
    pub updated: String,
    pub updated_short: String,
    pub can_cancel: bool,
    pub can_retry: bool,
    pub artifact_id: String,
}

pub fn job_view(job: &OtaJobRow, version: &str, pair_name: &str) -> JobView {
    let st = OtaState::parse(&job.state).unwrap_or(OtaState::Failed);
    let progress_class = match st {
        OtaState::Healthy => "ok",
        OtaState::Failed | OtaState::RolledBack => "danger",
        OtaState::RollingBack => "warn",
        _ => "",
    };
    let defer_reason = job
        .details
        .get("defer_reason")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    JobView {
        id: job.id.to_string(),
        short_id: short_uuid(job.id),
        target_name: if job.target_name.is_empty() {
            kind_short(&job.target_kind).to_string()
        } else {
            job.target_name.clone()
        },
        kind_short: kind_short(&job.target_kind),
        kind_label: kind_label(&job.target_kind),
        target_kind: job.target_kind.clone(),
        pair_name: pair_name.to_string(),
        version: version.to_string(),
        state: st.as_str().to_string(),
        state_label: st.label(),
        badge_class: st.badge_class(),
        progress: job.progress,
        progress_class,
        attempt: job.attempt,
        error: job.error_code.clone(),
        defer_reason,
        bytes_text: format!(
            "{} / {}",
            fmt_bytes(job.bytes_done),
            fmt_bytes(job.bytes_total)
        ),
        created: fmt_wib(Some(job.created_at)),
        updated: fmt_wib(Some(job.updated_at)),
        updated_short: fmt_wib_short(Some(job.updated_at)),
        can_cancel: matches!(st, OtaState::Queued | OtaState::Offered),
        can_retry: matches!(
            st,
            OtaState::Failed | OtaState::RolledBack | OtaState::Canceled
        ),
        artifact_id: job.artifact_id.to_string(),
    }
}

#[derive(Debug, Clone)]
pub struct ConfigView {
    pub id: String,
    pub target_name: String,
    pub kind_short: &'static str,
    pub kind_label: &'static str,
    pub revision: i32,
    pub status: String,
    pub status_label: &'static str,
    pub badge_class: &'static str,
    pub reason: Option<String>,
    pub note: String,
    pub created: String,
    pub finished: Option<String>,
    pub config_pretty: String,
}

pub fn config_view(row: &DeviceConfigRow, redacted: serde_json::Value) -> ConfigView {
    let (status_label, badge_class) = config_status_view(&row.status);
    ConfigView {
        id: row.id.to_string(),
        target_name: row.target_name.clone(),
        kind_short: kind_short(&row.target_kind),
        kind_label: kind_label(&row.target_kind),
        revision: row.revision,
        status: row.status.clone(),
        status_label,
        badge_class,
        reason: row.status_reason.clone(),
        note: row.note.clone(),
        created: fmt_wib(Some(row.created_at)),
        finished: row.finished_at.map(|d| fmt_wib(Some(d))),
        config_pretty: serde_json::to_string_pretty(&redacted).unwrap_or_else(|_| "{}".into()),
    }
}

#[derive(Debug, Clone)]
pub struct ArtifactView {
    pub id: String,
    pub short_id: String,
    pub kind: String,
    pub kind_short: &'static str,
    pub kind_label: &'static str,
    pub version: String,
    pub version_code: i64,
    pub hardware_model: String,
    pub hardware_revision: String,
    pub filename: String,
    pub size_text: String,
    pub sha_full: String,
    pub sha_short: String,
    pub key_id: String,
    pub embedded_version: String,
    pub embedded_project: String,
    pub release_notes: String,
    pub status: String,
    pub status_label: &'static str,
    pub badge_class: &'static str,
    pub created: String,
    pub can_release: bool,
    pub can_revoke: bool,
    pub public_key_short: String,
}

pub fn artifact_view(a: &FirmwareArtifactRow) -> ArtifactView {
    let (status_label, badge_class) = artifact_status_view(&a.status);
    ArtifactView {
        id: a.id.to_string(),
        short_id: short_uuid(a.id),
        kind: a.kind.clone(),
        kind_short: kind_short(&a.kind),
        kind_label: kind_label(&a.kind),
        version: a.version.clone(),
        version_code: a.version_code,
        hardware_model: a.hardware_model.clone(),
        hardware_revision: a.hardware_revision.clone().unwrap_or_default(),
        filename: a.filename.clone(),
        size_text: fmt_bytes(a.size_bytes),
        sha_full: a.sha256.clone(),
        sha_short: short_hash(&a.sha256),
        key_id: a.key_id.clone(),
        embedded_version: a.embedded_version.clone().unwrap_or_default(),
        embedded_project: a.embedded_project.clone().unwrap_or_default(),
        release_notes: a.release_notes.clone(),
        status: a.status.clone(),
        status_label,
        badge_class,
        created: fmt_wib(Some(a.created_at)),
        can_release: a.status == "draft",
        can_revoke: matches!(a.status.as_str(), "draft" | "released" | "deprecated"),
        public_key_short: short_hash(&a.public_key),
    }
}

pub fn config_json_preview_pretty(payload: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(payload) {
        Ok(v) => serde_json::to_string_pretty(&v).unwrap_or_else(|_| payload.to_string()),
        Err(_) => payload.to_string(),
    }
}

use crate::crypto::{random_uuid, sha256_hex};
use crate::db;
use crate::models::{FirmwareArtifactRow, OtaJobRow, OtaProgressMessage};
use crate::state::AppState;
use anyhow::{anyhow, Context};
use chrono::{Duration as ChronoDuration, Utc};
use power_core::config::DeviceKind;
use power_core::ota::{validate_esp_image, OtaManifest, OtaState, MANIFEST_VERSION};
use power_core::topic::cmd_ota_topic;
use rumqttc::QoS;
use serde_json::json;
use sqlx::PgPool;
use std::path::PathBuf;
use uuid::Uuid;

pub struct NewArtifact<'a> {
    pub kind: DeviceKind,
    pub version: &'a str,
    pub version_code: i64,
    pub hardware_model: &'a str,
    pub hardware_revision: Option<String>,
    pub anti_rollback: i64,
    pub release_notes: &'a str,
    pub filename: &'a str,
    pub bytes: &'a [u8],
    pub uploaded_by: Option<Uuid>,
}

pub fn artifact_path(state: &AppState, id: Uuid) -> PathBuf {
    state.cfg.artifact_dir.join(format!("{id}.bin"))
}

pub fn artifact_download_url(state: &AppState, artifact_id: Uuid, ttl_secs: i64) -> (String, i64) {
    let exp = Utc::now().timestamp() + ttl_secs;
    let token = state.keys.download_token(&artifact_id.to_string(), exp);
    (
        format!(
            "{}/api/v1/ota/artifacts/{}/download?exp={}&token={}",
            state.cfg.public_base_url, artifact_id, exp, token
        ),
        exp,
    )
}

/// Validate, sign, store on disk and record a draft artifact.
pub async fn store_artifact(
    state: &AppState,
    input: NewArtifact<'_>,
) -> anyhow::Result<FirmwareArtifactRow> {
    let version = input.version.trim();
    if version.is_empty() || version.len() > 32 || version.contains(char::is_whitespace) {
        anyhow::bail!("versi firmware tidak valid (1–32 karakter tanpa spasi)");
    }
    if input.version_code <= 0 {
        anyhow::bail!("version code harus lebih besar dari 0");
    }
    if input.anti_rollback < 0 {
        anyhow::bail!("anti-rollback counter tidak valid");
    }
    if input.bytes.is_empty() {
        anyhow::bail!("file firmware kosong");
    }
    if input.bytes.len() > 8 * 1024 * 1024 {
        anyhow::bail!("file firmware melebihi batas 8 MiB");
    }
    let info = validate_esp_image(input.bytes, input.hardware_model).map_err(|e| anyhow!(e))?;
    if info.app_version != version {
        anyhow::bail!(
            "versi di dalam image ('{}') tidak sama dengan versi yang diisi ('{}')",
            info.app_version,
            version
        );
    }
    let size = input.bytes.len() as u64;
    let sha256 = sha256_hex(input.bytes);
    let id = random_uuid();
    let manifest = OtaManifest {
        manifest_version: MANIFEST_VERSION,
        artifact_id: id.to_string(),
        kind: input.kind,
        version: version.to_string(),
        version_code: input.version_code as u64,
        hardware_model: input.hardware_model.to_string(),
        hardware_revision: input.hardware_revision.clone(),
        anti_rollback: input.anti_rollback as u64,
        size,
        sha256: sha256.clone(),
        key_id: state.keys.ota_key_id.clone(),
    };
    let signature = manifest
        .sign(&state.keys.ota_signing)
        .map_err(|e| anyhow!(e))?;
    let manifest_value = serde_json::to_value(&manifest)?;

    tokio::fs::create_dir_all(&state.cfg.artifact_dir)
        .await
        .context("membuat direktori artefak")?;
    let path = artifact_path(state, id);
    let tmp = path.with_extension("bin.tmp");
    tokio::fs::write(&tmp, input.bytes)
        .await
        .context("menulis file artefak")?;
    tokio::fs::rename(&tmp, &path)
        .await
        .context("memindahkan file artefak")?;

    let insert = sqlx::query_as::<_, FirmwareArtifactRow>(
        "INSERT INTO firmware_artifacts(id, kind, version, version_code, hardware_model, hardware_revision,
            anti_rollback, filename, size_bytes, sha256, manifest, signature, public_key, key_id, status,
            release_notes, embedded_version, embedded_project, uploaded_by)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,'draft',$15,$16,$17,$18)
         RETURNING *",
    )
    .bind(id)
    .bind(input.kind.as_str())
    .bind(version)
    .bind(input.version_code)
    .bind(input.hardware_model)
    .bind(&input.hardware_revision)
    .bind(input.anti_rollback)
    .bind(input.filename)
    .bind(size as i64)
    .bind(&sha256)
    .bind(&manifest_value)
    .bind(&signature)
    .bind(&state.keys.ota_public_hex)
    .bind(&state.keys.ota_key_id)
    .bind(input.release_notes)
    .bind(&info.app_version)
    .bind(&info.project_name)
    .bind(input.uploaded_by)
    .fetch_one(&state.pool)
    .await;

    match insert {
        Ok(row) => Ok(row),
        Err(e) => {
            let _ = tokio::fs::remove_file(&path).await;
            Err(e.into())
        }
    }
}

pub async fn set_artifact_status(
    state: &AppState,
    id: Uuid,
    new_status: &str,
    actor_id: Option<Uuid>,
    actor_email: &str,
    ip: Option<&str>,
) -> anyhow::Result<()> {
    let row: Option<(String,)> =
        sqlx::query_as("SELECT status FROM firmware_artifacts WHERE id = $1")
            .bind(id)
            .fetch_optional(&state.pool)
            .await?;
    let Some((current,)) = row else {
        anyhow::bail!("artefak tidak ditemukan");
    };
    let allowed = matches!(
        (current.as_str(), new_status),
        ("draft", "released")
            | ("released", "deprecated")
            | ("draft" | "released" | "deprecated", "revoked")
    );
    if !allowed {
        anyhow::bail!("transisi status artefak {current} → {new_status} tidak diizinkan");
    }
    sqlx::query("UPDATE firmware_artifacts SET status = $2, released_at = CASE WHEN $2 = 'released' THEN now() ELSE released_at END WHERE id = $1")
        .bind(id)
        .bind(new_status)
        .execute(&state.pool)
        .await?;
    db::audit(
        &state.pool,
        actor_id,
        actor_email,
        &format!("artifact.{new_status}"),
        "firmware_artifact",
        &id.to_string(),
        json!({"from": current, "to": new_status}),
        ip,
    )
    .await?;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct OtaTarget {
    pub kind: DeviceKind,
    pub target_id: Uuid,
    pub target_name: String,
    pub pair_id: Uuid,
}

#[derive(Debug, Clone)]
pub struct NewDeployment {
    pub artifact_id: Uuid,
    pub name: String,
    pub max_attempts: i32,
    pub failure_threshold: i32,
    pub targets: Vec<OtaTarget>,
    pub created_by: Option<Uuid>,
}

pub async fn create_deployment(state: &AppState, input: NewDeployment) -> anyhow::Result<Uuid> {
    let artifact =
        sqlx::query_as::<_, FirmwareArtifactRow>("SELECT * FROM firmware_artifacts WHERE id = $1")
            .bind(input.artifact_id)
            .fetch_optional(&state.pool)
            .await?
            .ok_or_else(|| anyhow!("artefak tidak ditemukan"))?;
    if artifact.status != "released" {
        anyhow::bail!("artefak harus berstatus 'released' sebelum deployment dibuat");
    }
    if input.targets.is_empty() {
        anyhow::bail!("pilih minimal satu target");
    }
    if !(1..=10).contains(&input.max_attempts) || !(1..=100).contains(&input.failure_threshold) {
        anyhow::bail!("max_attempts harus 1–10 dan failure_threshold 1–100");
    }
    let artifact_kind =
        DeviceKind::parse(&artifact.kind).ok_or_else(|| anyhow!("jenis artefak tidak dikenal"))?;
    let mut seen_pairs = std::collections::HashSet::new();
    for target in &input.targets {
        if target.kind != artifact_kind {
            anyhow::bail!(
                "target {} tidak cocok dengan jenis artefak {}",
                target.target_name,
                artifact.kind
            );
        }
        if !seen_pairs.insert(target.pair_id) {
            anyhow::bail!(
                "hanya satu target per gateway pair dalam satu deployment (relay bersifat serial)"
            );
        }
        let busy: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM ota_jobs WHERE pair_id = $1 AND state NOT IN ('healthy','rolled_back','failed','canceled','expired')",
        )
        .bind(target.pair_id)
        .fetch_one(&state.pool)
        .await?;
        if busy > 0 {
            anyhow::bail!(
                "gateway pair {} masih memiliki job OTA aktif",
                target.pair_id
            );
        }
    }

    let mut tx = state.pool.begin().await?;
    let deployment_id = random_uuid();
    let name = if input.name.trim().is_empty() {
        format!("{} v{}", artifact.kind, artifact.version)
    } else {
        input.name.trim().to_string()
    };
    sqlx::query(
        "INSERT INTO ota_deployments(id, artifact_id, name, max_attempts, failure_threshold, status, created_by)
         VALUES ($1,$2,$3,$4,$5,'active',$6)",
    )
    .bind(deployment_id)
    .bind(artifact.id)
    .bind(&name)
    .bind(input.max_attempts)
    .bind(input.failure_threshold)
    .bind(input.created_by)
    .execute(&mut *tx)
    .await?;

    for target in &input.targets {
        let job_id = random_uuid();
        sqlx::query(
            "INSERT INTO ota_jobs(id, deployment_id, artifact_id, pair_id, target_kind, target_id, target_name,
                state, bytes_total, created_by)
             VALUES ($1,$2,$3,$4,$5,$6,$7,'queued',$8,$9)",
        )
        .bind(job_id)
        .bind(deployment_id)
        .bind(artifact.id)
        .bind(target.pair_id)
        .bind(target.kind.as_str())
        .bind(target.target_id)
        .bind(&target.target_name)
        .bind(artifact.size_bytes)
        .bind(input.created_by)
        .execute(&mut *tx)
        .await?;
        sqlx::query("INSERT INTO ota_job_events(job_id, state, message) VALUES ($1,'queued',$2)")
            .bind(job_id)
            .bind("job dibuat dan menunggu dijadwalkan")
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    state.notify_command_worker().await;
    Ok(deployment_id)
}

pub async fn dispatch_job(state: &AppState, job: &OtaJobRow) -> anyhow::Result<()> {
    let deployment: Option<(String, i32, i32)> = sqlx::query_as(
        "SELECT status, max_attempts, failure_threshold FROM ota_deployments WHERE id = $1",
    )
    .bind(job.deployment_id)
    .fetch_optional(&state.pool)
    .await?;
    let Some((deploy_status, _, _)) = deployment else {
        return Ok(());
    };
    if deploy_status != "active" {
        return Ok(());
    }
    let artifact =
        sqlx::query_as::<_, FirmwareArtifactRow>("SELECT * FROM firmware_artifacts WHERE id = $1")
            .bind(job.artifact_id)
            .fetch_optional(&state.pool)
            .await?
            .ok_or_else(|| anyhow!("artefak hilang"))?;
    let pair: Option<(String, String, String)> = sqlx::query_as(
        "SELECT s.slug, p.slug, p.name FROM gateway_pairs p JOIN sites s ON s.id = p.site_id WHERE p.id = $1",
    )
    .bind(job.pair_id)
    .fetch_optional(&state.pool)
    .await?;
    let Some((site_slug, gateway_slug, _)) = pair else {
        return Ok(());
    };

    if artifact.status == "revoked" {
        sqlx::query("UPDATE ota_jobs SET state='canceled', error_code='artifact_revoked', finished_at=now(), updated_at=now() WHERE id=$1 AND state='queued'")
            .bind(job.id)
            .execute(&state.pool)
            .await?;
        append_event(
            &state.pool,
            job.id,
            "canceled",
            "artefak telah dicabut (revoked)",
        )
        .await?;
        return Ok(());
    }

    let (url, expires_at) = artifact_download_url(state, artifact.id, 1800);
    // Relay targets need the ESP-NOW MAC / logical node id so Gateway 1 can
    // address the node without guessing from display names.
    let (target_mac, node_id): (String, String) = if job.target_kind.starts_with("node-") {
        let row: Option<(Option<String>, String)> =
            sqlx::query_as("SELECT mac, node_id FROM nodes WHERE id=$1")
                .bind(job.target_id)
                .fetch_optional(&state.pool)
                .await?;
        match row {
            Some((mac, nid)) => (mac.unwrap_or_default(), nid),
            None => (String::new(), String::new()),
        }
    } else {
        (String::new(), String::new())
    };
    let payload = json!({
        "job_id": job.id,
        "artifact_id": artifact.id,
        "kind": artifact.kind,
        "target_kind": job.target_kind,
        "target_id": job.target_id,
        "target_name": job.target_name,
        "target_mac": target_mac,
        "node_id": node_id,
        "version": artifact.version,
        "version_code": artifact.version_code,
        "manifest": artifact.manifest,
        "signature": artifact.signature,
        "signature_alg": "ed25519",
        "public_key": artifact.public_key,
        "key_id": artifact.key_id,
        "url": url,
        "expires_at": expires_at,
        "attempt": job.attempt,
    });
    let topic = cmd_ota_topic(&site_slug, &gateway_slug);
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
    sqlx::query("UPDATE ota_jobs SET last_dispatched_at = now(), updated_at = now() WHERE id = $1 AND state = 'queued'")
        .bind(job.id)
        .execute(&state.pool)
        .await?;
    tracing::info!(job_id = %job.id, topic = %topic, "OTA command dispatched");
    Ok(())
}

pub async fn dispatcher_loop(state: AppState) {
    loop {
        if let Err(e) = dispatch_due_jobs(&state).await {
            tracing::warn!(error = %e, "OTA dispatcher error");
        }
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            state.command_notify.notified(),
        )
        .await;
    }
}

pub async fn dispatch_due_jobs(state: &AppState) -> anyhow::Result<()> {
    let jobs = sqlx::query_as::<_, OtaJobRow>(
        "SELECT * FROM ota_jobs
         WHERE state = 'queued'
           AND (last_dispatched_at IS NULL OR last_dispatched_at < now() - interval '20 seconds')
         ORDER BY created_at ASC LIMIT 10",
    )
    .fetch_all(&state.pool)
    .await?;
    for job in jobs {
        if let Err(e) = dispatch_job(state, &job).await {
            // Leave last_dispatched_at unchanged so it retries after the next
            // notification. Stop the batch while MQTT is offline.
            tracing::debug!(job_id = %job.id, error = %e, "OTA command not dispatched yet");
            if !state.mqtt.snapshot().await.connected {
                break;
            }
        }
    }
    Ok(())
}

async fn append_event(
    pool: &PgPool,
    job_id: Uuid,
    state: &str,
    message: &str,
) -> anyhow::Result<()> {
    sqlx::query("INSERT INTO ota_job_events(job_id, state, message) VALUES ($1,$2,$3)")
        .bind(job_id)
        .bind(state)
        .bind(message)
        .execute(pool)
        .await?;
    Ok(())
}

fn is_permanent_error(code: &str) -> bool {
    matches!(
        code,
        "bad_signature"
            | "invalid_signature"
            | "bad_hash"
            | "sha256_mismatch"
            | "wrong_hardware"
            | "wrong_kind"
            | "version_too_old"
            | "anti_rollback"
            | "revoked"
            | "unsupported_image"
            | "bad_image"
    )
}

/// Apply a progress/result message from a gateway. Returns Ok(false) when the
/// message was stale/duplicate for an already-terminal job.
pub async fn apply_progress(state: &AppState, msg: OtaProgressMessage) -> anyhow::Result<bool> {
    let Some(job) = sqlx::query_as::<_, OtaJobRow>("SELECT * FROM ota_jobs WHERE id = $1")
        .bind(msg.job_id)
        .fetch_optional(&state.pool)
        .await?
    else {
        anyhow::bail!("job OTA {} tidak ditemukan", msg.job_id);
    };
    let Some(new_state) = OtaState::parse(&msg.state) else {
        anyhow::bail!("state OTA tidak dikenal: {}", msg.state);
    };
    let current = OtaState::parse(&job.state).unwrap_or(OtaState::Failed);
    if current.is_terminal() {
        return Ok(false);
    }
    if !power_core::ota::can_transition(current, new_state) {
        tracing::warn!(job_id = %job.id, from = ?current, to = ?new_state, "ignoring invalid OTA state transition");
        return Ok(false);
    }

    let artifact =
        sqlx::query_as::<_, FirmwareArtifactRow>("SELECT * FROM firmware_artifacts WHERE id = $1")
            .bind(job.artifact_id)
            .fetch_optional(&state.pool)
            .await?;
    let deployment: Option<(i32, i32)> =
        sqlx::query_as("SELECT max_attempts, failure_threshold FROM ota_deployments WHERE id = $1")
            .bind(job.deployment_id)
            .fetch_optional(&state.pool)
            .await?;
    let (max_attempts, failure_threshold) = deployment.unwrap_or((3, 1));

    // Deferral (preempted by alert, low battery, asleep, busy): return to queued
    // without consuming an attempt, and briefly delay re-dispatch.
    if new_state == OtaState::Queued {
        let reason = msg
            .reason
            .clone()
            .or(msg.error.clone())
            .unwrap_or_else(|| "deferred".into());
        sqlx::query(
            "UPDATE ota_jobs SET state='queued', error_code=NULL,
                details = details || $2::jsonb,
                last_dispatched_at = now() - interval '15 seconds', updated_at = now()
             WHERE id = $1",
        )
        .bind(job.id)
        .bind(json!({"defer_reason": reason}))
        .execute(&state.pool)
        .await?;
        append_event(&state.pool, job.id, "queued", &format!("ditunda: {reason}")).await?;
        return Ok(true);
    }

    // Retry transient failures while attempts remain.
    if new_state == OtaState::Failed {
        let code = msg.error.clone().unwrap_or_else(|| "failed".into());
        if job.attempt < max_attempts && !is_permanent_error(&code) {
            let next_attempt = job.attempt + 1;
            sqlx::query(
                "UPDATE ota_jobs SET state='queued', attempt=$2, progress=0, bytes_done=0, error_code=NULL,
                    details = details || $3::jsonb, last_dispatched_at=NULL, updated_at=now()
                 WHERE id=$1",
            )
            .bind(job.id)
            .bind(next_attempt)
            .bind(json!({"last_error": code}))
            .execute(&state.pool)
            .await?;
            append_event(
                &state.pool,
                job.id,
                "queued",
                &format!(
                    "percobaan {} gagal ({code}); mencoba lagi (attempt {next_attempt})",
                    job.attempt
                ),
            )
            .await?;
            state.notify_command_worker().await;
            return Ok(true);
        }
    }

    let progress = msg
        .progress
        .unwrap_or(if new_state == OtaState::Healthy {
            100
        } else {
            job.progress
        })
        .clamp(0, 100);
    let bytes_done = msg.bytes_done.unwrap_or(job.bytes_done).max(0);
    let error_code = if matches!(
        new_state,
        OtaState::Failed | OtaState::RolledBack | OtaState::RollingBack
    ) {
        msg.error
            .clone()
            .or(msg.reason.clone())
            .or_else(|| Some(new_state.as_str().to_string()))
    } else {
        None
    };
    let details_patch = json!({
        "reason": msg.reason,
        "error": msg.error,
    });

    let mut tx = state.pool.begin().await?;
    sqlx::query(
        "UPDATE ota_jobs SET state=$2, progress=$3, bytes_done=$4, error_code=$5,
            details = details || $6::jsonb, updated_at=now(),
            finished_at = CASE WHEN $7 THEN now() ELSE finished_at END,
            last_dispatched_at = CASE WHEN $2 = 'queued' THEN NULL ELSE last_dispatched_at END
         WHERE id=$1",
    )
    .bind(job.id)
    .bind(new_state.as_str())
    .bind(progress)
    .bind(bytes_done)
    .bind(&error_code)
    .bind(&details_patch)
    .bind(new_state.is_terminal())
    .execute(&mut *tx)
    .await?;
    let message = msg
        .reason
        .clone()
        .or(msg.error.clone())
        .unwrap_or_else(|| format!("{} ({}%)", new_state.as_str(), progress));
    sqlx::query("INSERT INTO ota_job_events(job_id, state, message) VALUES ($1,$2,$3)")
        .bind(job.id)
        .bind(new_state.as_str())
        .bind(&message)
        .execute(&mut *tx)
        .await?;

    // On success, update the target's reported firmware.
    if new_state == OtaState::Healthy {
        if let Some(art) = &artifact {
            match job.target_kind.as_str() {
                "gateway-uplink" | "gateway-radio" => {
                    sqlx::query("UPDATE gateways SET firmware_version=$2, version_code=$3, last_seen_at=now(), online=TRUE WHERE id=$1")
                        .bind(job.target_id)
                        .bind(&art.version)
                        .bind(art.version_code)
                        .execute(&mut *tx)
                        .await?;
                }
                _ => {
                    sqlx::query("UPDATE nodes SET firmware_version=$2, version_code=$3, last_seen_at=now(), online=TRUE WHERE id=$1")
                        .bind(job.target_id)
                        .bind(&art.version)
                        .bind(art.version_code)
                        .execute(&mut *tx)
                        .await?;
                }
            }
        }
    }
    tx.commit().await?;

    // Pause/complete the deployment based on terminal jobs.
    if new_state.is_terminal() {
        let rows: Vec<(String,)> =
            sqlx::query_as("SELECT state FROM ota_jobs WHERE deployment_id = $1")
                .bind(job.deployment_id)
                .fetch_all(&state.pool)
                .await?;
        let states: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
        let failed = states
            .iter()
            .filter(|s| matches!(**s, "failed" | "rolled_back"))
            .count() as i32;
        let remaining = states
            .iter()
            .filter(|s| {
                !matches!(
                    **s,
                    "healthy" | "failed" | "rolled_back" | "canceled" | "expired"
                )
            })
            .count();
        let healthy = states.iter().filter(|s| **s == "healthy").count();
        if failed >= failure_threshold {
            sqlx::query(
                "UPDATE ota_deployments SET status='paused' WHERE id=$1 AND status='active'",
            )
            .bind(job.deployment_id)
            .execute(&state.pool)
            .await?;
            tracing::warn!(deployment_id = %job.deployment_id, failed, threshold = failure_threshold, "OTA deployment auto-paused");
        } else if remaining == 0 {
            let new_status = if failed == 0 && healthy == states.len() {
                "completed"
            } else if failed > 0 {
                "paused"
            } else {
                "completed"
            };
            sqlx::query("UPDATE ota_deployments SET status=$2 WHERE id=$1 AND status='active'")
                .bind(job.deployment_id)
                .bind(new_status)
                .execute(&state.pool)
                .await?;
        }
    }
    Ok(true)
}

pub async fn cancel_job(
    state: &AppState,
    job_id: Uuid,
    actor_id: Option<Uuid>,
    actor_email: &str,
    ip: Option<&str>,
) -> anyhow::Result<()> {
    let job = sqlx::query_as::<_, OtaJobRow>("SELECT * FROM ota_jobs WHERE id = $1")
        .bind(job_id)
        .fetch_optional(&state.pool)
        .await?
        .ok_or_else(|| anyhow!("job tidak ditemukan"))?;
    if !matches!(job.state.as_str(), "queued" | "offered") {
        anyhow::bail!("job hanya dapat dibatalkan saat berstatus queued/offered; proses flash yang berjalan tidak dihentikan paksa");
    }
    sqlx::query("UPDATE ota_jobs SET state='canceled', error_code='canceled_by_operator', finished_at=now(), updated_at=now() WHERE id=$1 AND state IN ('queued','offered')")
        .bind(job_id)
        .execute(&state.pool)
        .await?;
    append_event(&state.pool, job_id, "canceled", "dibatalkan oleh operator").await?;
    db::audit(
        &state.pool,
        actor_id,
        actor_email,
        "ota.cancel",
        "ota_job",
        &job_id.to_string(),
        json!({}),
        ip,
    )
    .await?;
    Ok(())
}

pub async fn retry_job(
    state: &AppState,
    job_id: Uuid,
    actor_id: Option<Uuid>,
    actor_email: &str,
    ip: Option<&str>,
) -> anyhow::Result<()> {
    let job = sqlx::query_as::<_, OtaJobRow>("SELECT * FROM ota_jobs WHERE id = $1")
        .bind(job_id)
        .fetch_optional(&state.pool)
        .await?
        .ok_or_else(|| anyhow!("job tidak ditemukan"))?;
    if !matches!(job.state.as_str(), "failed" | "rolled_back" | "canceled") {
        anyhow::bail!("hanya job gagal/rollback/dibatalkan yang dapat dicoba ulang");
    }
    let dep: Option<(String,)> = sqlx::query_as("SELECT status FROM ota_deployments WHERE id=$1")
        .bind(job.deployment_id)
        .fetch_optional(&state.pool)
        .await?;
    if dep.as_ref().map(|d| d.0.as_str()) == Some("canceled") {
        anyhow::bail!("deployment telah dibatalkan");
    }
    let busy: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM ota_jobs WHERE pair_id=$1 AND id<>$2 AND state NOT IN ('healthy','rolled_back','failed','canceled','expired')",
    )
    .bind(job.pair_id)
    .bind(job.id)
    .fetch_one(&state.pool)
    .await?;
    if busy > 0 {
        anyhow::bail!("gateway pair masih memiliki job OTA aktif lain");
    }
    let mut tx = state.pool.begin().await?;
    sqlx::query(
        "UPDATE ota_jobs SET state='queued', progress=0, bytes_done=0, error_code=NULL, attempt=attempt+1,
            details = details || '{\"manual_retry\":true}'::jsonb, last_dispatched_at=NULL, finished_at=NULL, updated_at=now()
         WHERE id=$1",
    )
    .bind(job_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE ota_deployments SET status='active' WHERE id=$1 AND status='paused'")
        .bind(job.deployment_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO ota_job_events(job_id, state, message) VALUES ($1,'queued','dicoba ulang oleh operator')")
        .bind(job_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    db::audit(
        &state.pool,
        actor_id,
        actor_email,
        "ota.retry",
        "ota_job",
        &job_id.to_string(),
        json!({}),
        ip,
    )
    .await?;
    state.notify_command_worker().await;
    Ok(())
}

/// Mark stale queued jobs expired after 7 days (never auto-expire a job that
/// may already be mid-flash).
pub async fn expire_stale_jobs(pool: &PgPool) -> anyhow::Result<()> {
    let rows: Vec<(Uuid,)> = sqlx::query_as(
        "UPDATE ota_jobs SET state='expired', error_code='expired', finished_at=now(), updated_at=now()
         WHERE state='queued' AND created_at < now() - interval '7 days' RETURNING id",
    )
    .fetch_all(pool)
    .await?;
    for (id,) in rows {
        append_event(
            pool,
            id,
            "expired",
            "kedaluwarsa setelah 7 hari tanpa kontak",
        )
        .await?;
    }
    Ok(())
}

/// Used by CLI/test helpers to load an artifact row.
pub async fn get_artifact(pool: &PgPool, id: Uuid) -> anyhow::Result<FirmwareArtifactRow> {
    sqlx::query_as::<_, FirmwareArtifactRow>("SELECT * FROM firmware_artifacts WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .map_err(|e| e.into())
}

/// Sign a URL expiry as RFC3339 for UI display.
pub fn expires_at_rfc3339(exp: i64) -> String {
    chrono::DateTime::from_timestamp(exp, 0)
        .unwrap_or_else(Utc::now)
        .to_rfc3339()
}

pub fn default_rollback_counter(version_code: i64) -> i64 {
    version_code
}

pub fn _unused_duration() -> ChronoDuration {
    ChronoDuration::seconds(0)
}

//! Telegram bot integration (UI-managed).
//!
//! - Sends power-outage / restoration alerts from `alert_data` transitions.
//! - Sends power-failure / recovery alerts from panel telemetry transitions.
//! - Long-polls Telegram `getUpdates` for read-only chat commands (`/status`,
//!   `/panel`, `/data`, `/alerts`, `/id`, `/help`).
//! - The token is stored encrypted in `telegram_config` and is never logged or
//!   returned to the UI. Chat commands are restricted by `chat_ids`.

use crate::influx::{query_latest_panel, InfluxCredentials};
use crate::models::TelegramConfigRow;
use crate::state::AppState;
use crate::web::common::{fmt_ago, fmt_wib};
use chrono::{DateTime, Utc};
use reqwest::Client;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::HashMap;
use std::time::Duration;

/// Panel-side blackout criterion: all reported phase voltages below 5 V, or
/// no voltage data sent at all (including telemetry timeout in presence_loop).
pub const POWER_FAILURE_VOLTAGE_V: f64 = 5.0;
const MAX_MESSAGE_CHARS: usize = 4000;
const MAX_UPDATE_AGE_SECS: i64 = 300;

type AlertNodeInfo = (
    String,
    String,
    Value,
    bool,
    Option<f64>,
    Option<DateTime<Utc>>,
);
type PanelListRow = (String, String, bool, Option<f64>);

#[derive(Debug, Clone, Deserialize)]
pub struct BotInfo {
    pub id: i64,
    #[serde(default)]
    pub is_bot: bool,
    #[serde(default)]
    pub first_name: String,
    #[serde(default)]
    pub username: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TgResponse<T> {
    ok: bool,
    result: Option<T>,
    #[serde(default)]
    description: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawUpdate {
    update_id: i64,
    #[serde(default)]
    message: Option<RawMessage>,
}

#[derive(Debug, Deserialize)]
struct RawMessage {
    #[serde(default)]
    date: Option<i64>,
    chat: RawChat,
    #[serde(default)]
    from: Option<RawUser>,
    #[serde(default)]
    text: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawChat {
    id: i64,
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    username: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawUser {
    #[serde(default)]
    username: Option<String>,
}

fn redact(text: &str, token: &str) -> String {
    let mut out = text.replace(token, "[redacted]");
    if let Some((_, secret)) = token.split_once(':') {
        if secret.len() >= 8 {
            out = out.replace(secret, "[redacted]");
        }
    }
    out.chars().take(400).collect()
}

/// Validate a Telegram BotFather token format without exposing it anywhere.
pub fn validate_token(input: &str) -> Result<String, String> {
    let token = input.trim();
    let Some((id, secret)) = token.split_once(':') else {
        return Err("Format token bot tidak valid (contoh 123456:ABC...).".into());
    };
    let id_ok = id.len() >= 5 && id.chars().all(|c| c.is_ascii_digit());
    let secret_ok = secret.len() >= 20
        && secret
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if !id_ok || !secret_ok || token.chars().any(char::is_whitespace) {
        return Err("Format token bot tidak valid (contoh 123456:ABC...).".into());
    }
    Ok(token.to_string())
}

/// Parse a comma/space-separated list of numeric chat IDs or `@channelusername`.
pub fn parse_chat_ids(input: &str) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for raw in input.split(|c: char| c == ',' || c == ';' || c.is_whitespace()) {
        let token = raw.trim();
        if token.is_empty() {
            continue;
        }
        let normalized = if let Some(name) = token.strip_prefix('@') {
            let valid = !name.is_empty()
                && name.len() <= 64
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            if !valid {
                return Err(format!(
                    "Chat ID tidak valid: '{token}'. Gunakan angka (grup negatif) atau @username."
                ));
            }
            format!("@{name}")
        } else {
            match token.parse::<i64>() {
                Ok(n) => n.to_string(),
                Err(_) => {
                    return Err(format!(
                    "Chat ID tidak valid: '{token}'. Gunakan angka (grup negatif) atau @username."
                ))
                }
            }
        };
        if !out.iter().any(|x| x.eq_ignore_ascii_case(&normalized)) {
            out.push(normalized);
        }
    }
    Ok(out)
}

pub fn normalize_chat_ids(input: &str) -> Result<String, String> {
    Ok(parse_chat_ids(input)?.join(","))
}

pub fn chat_allowed(chat_ids: &str, chat_id: i64, username: Option<&str>) -> bool {
    let Ok(ids) = parse_chat_ids(chat_ids) else {
        return false;
    };
    let chat_num = chat_id.to_string();
    let uname = username
        .unwrap_or("")
        .trim_start_matches('@')
        .to_ascii_lowercase();
    ids.iter().any(|entry| {
        if let Some(channel) = entry.strip_prefix('@') {
            !uname.is_empty() && channel.eq_ignore_ascii_case(&uname)
        } else {
            entry == &chat_num
        }
    })
}

/// Detect a panel-side blackout from a telemetry payload: no voltage values
/// sent at all, or every reported phase voltage is below 5 V. L-N voltages
/// (`v1/v2/v3`) are preferred; L-L (`v12/v23/v31`) is used only if L-N is absent.
pub fn is_power_failure(payload: &Value) -> bool {
    let read = |keys: &[&str]| -> Vec<f64> {
        keys.iter()
            .filter_map(|key| {
                payload
                    .get("voltage")
                    .and_then(|v| v.get(*key))
                    .and_then(Value::as_f64)
            })
            .collect()
    };
    let phases = read(&["v1", "v2", "v3"]);
    let values = if phases.is_empty() {
        read(&["v12", "v23", "v31"])
    } else {
        phases
    };
    if values.is_empty() {
        return true;
    }
    values.iter().all(|v| *v < POWER_FAILURE_VOLTAGE_V)
}

pub fn format_duration(secs: i64) -> String {
    let secs = secs.max(0);
    let hours = secs / 3600;
    let minutes = (secs % 3600) / 60;
    let seconds = secs % 60;
    if hours > 0 {
        format!("{hours} jam {minutes} menit {seconds} detik")
    } else if minutes > 0 {
        format!("{minutes} menit {seconds} detik")
    } else {
        format!("{seconds} detik")
    }
}

pub fn power_failure_summary(payload: &Value) -> String {
    let val = |group: &str, key: &str| -> Option<f64> {
        payload
            .get(group)
            .and_then(|g| g.get(key))
            .and_then(Value::as_f64)
    };
    let voltages: Vec<String> = ["v1", "v2", "v3"]
        .iter()
        .filter_map(|key| val("voltage", key).map(|v| format!("{v:.1} V")))
        .collect();
    let voltage_line = if voltages.is_empty() {
        "Tegangan: data tegangan tidak terkirim".to_string()
    } else {
        format!("Tegangan: {}", voltages.join(" · "))
    };
    let power = val("power", "total")
        .map(|p| format!("{:.2} kW", p / 100.0))
        .unwrap_or_else(|| "—".into());
    format!("{voltage_line}\nDaya aktif: {power}")
}

pub fn parse_command(text: &str) -> Option<(String, &str)> {
    let trimmed = text.trim();
    if !trimmed.starts_with('/') {
        return None;
    }
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let first = parts.next()?.trim();
    let cmd = first
        .trim_start_matches('/')
        .split('@')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if cmd.is_empty() {
        return None;
    }
    Some((cmd, parts.next().unwrap_or("").trim()))
}

fn normalize_panel_arg(input: &str) -> String {
    let s = input.trim();
    if let Ok(n) = s.parse::<u32>() {
        return format!("PANEL-{n:02}");
    }
    let rest = s
        .strip_prefix("PANEL-")
        .or_else(|| s.strip_prefix("panel-"));
    if let Some(r) = rest {
        if let Ok(n) = r.parse::<u32>() {
            return format!("PANEL-{n:02}");
        }
    }
    s.to_uppercase()
}

async fn api_call<T: DeserializeOwned>(
    http: &Client,
    base: &str,
    token: &str,
    method: &str,
    body: Value,
) -> Result<T, String> {
    let url = format!("{}/bot{}/{}", base.trim_end_matches('/'), token, method);
    let resp = http
        .post(&url)
        .timeout(Duration::from_secs(35))
        .json(&body)
        .send()
        .await
        .map_err(|e| redact(&format!("Telegram {method} gagal: {e}"), token))?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    let parsed: TgResponse<T> = serde_json::from_str(&text).map_err(|_| {
        let detail = if text.trim_start().starts_with('<') {
            "server mengembalikan HTML".to_string()
        } else {
            text.chars().take(160).collect::<String>()
        };
        redact(
            &format!(
                "Telegram {method} HTTP {}: respons tidak valid ({detail})",
                status.as_u16()
            ),
            token,
        )
    })?;
    if !parsed.ok {
        return Err(redact(
            parsed
                .description
                .as_deref()
                .unwrap_or("permintaan ditolak Telegram"),
            token,
        ));
    }
    parsed
        .result
        .ok_or_else(|| format!("Telegram {method}: result kosong"))
}

pub async fn get_me(http: &Client, base: &str, token: &str) -> Result<BotInfo, String> {
    api_call(http, base, token, "getMe", json!({})).await
}

async fn delete_webhook(http: &Client, base: &str, token: &str) -> Result<bool, String> {
    let v: Value = api_call(
        http,
        base,
        token,
        "deleteWebhook",
        json!({"drop_pending_updates": false}),
    )
    .await?;
    Ok(v.as_bool().unwrap_or(true))
}

async fn send_message(
    http: &Client,
    base: &str,
    token: &str,
    chat_id: &str,
    text: &str,
) -> Result<i64, String> {
    let safe: String = if text.chars().count() > MAX_MESSAGE_CHARS {
        text.chars().take(MAX_MESSAGE_CHARS).collect()
    } else {
        text.to_string()
    };
    let result: Value = api_call(
        http,
        base,
        token,
        "sendMessage",
        json!({"chat_id": chat_id, "text": safe, "disable_web_page_preview": true}),
    )
    .await?;
    Ok(result
        .get("message_id")
        .and_then(Value::as_i64)
        .unwrap_or(0))
}

async fn get_updates(
    http: &Client,
    base: &str,
    token: &str,
    offset: i64,
) -> Result<Vec<RawUpdate>, String> {
    api_call(
        http,
        base,
        token,
        "getUpdates",
        json!({
            "offset": offset,
            "timeout": 10,
            "limit": 20,
            "allowed_updates": ["message"]
        }),
    )
    .await
}

pub async fn load_config(pool: &PgPool) -> anyhow::Result<TelegramConfigRow> {
    if let Some(row) =
        sqlx::query_as::<_, TelegramConfigRow>("SELECT * FROM telegram_config WHERE id=1")
            .fetch_optional(pool)
            .await?
    {
        return Ok(row);
    }
    sqlx::query("INSERT INTO telegram_config(id) VALUES (1) ON CONFLICT (id) DO NOTHING")
        .execute(pool)
        .await?;
    let row = sqlx::query_as::<_, TelegramConfigRow>("SELECT * FROM telegram_config WHERE id=1")
        .fetch_one(pool)
        .await?;
    Ok(row)
}

pub async fn record_event(pool: &PgPool, kind: &str, chat_id: &str, ok: bool, detail: &str) {
    let detail: String = detail.chars().take(600).collect();
    let _ =
        sqlx::query("INSERT INTO telegram_events(kind, chat_id, ok, detail) VALUES ($1,$2,$3,$4)")
            .bind(kind)
            .bind(chat_id)
            .bind(ok)
            .bind(detail)
            .execute(pool)
            .await;
    // Keep the event table bounded; it is a diagnostic log, not an archive.
    let _ = sqlx::query(
        "DELETE FROM telegram_events WHERE id IN (SELECT id FROM telegram_events ORDER BY id DESC OFFSET 1000)",
    )
    .execute(pool)
    .await;
}

async fn update_health(pool: &PgPool, bot_username: Option<&str>, error: Option<&str>) {
    let res = if let Some(username) = bot_username {
        sqlx::query(
            "UPDATE telegram_config SET bot_username=$1, last_error=$2, last_checked_at=now() WHERE id=1",
        )
        .bind(username)
        .bind(error)
        .execute(pool)
        .await
    } else {
        sqlx::query("UPDATE telegram_config SET last_error=$1, last_checked_at=now() WHERE id=1")
            .bind(error)
            .execute(pool)
            .await
    };
    if let Err(e) = res {
        tracing::warn!(error = %e, "failed to update telegram health");
    }
}

async fn send_message_to_chats(
    state: &AppState,
    token: &str,
    chats: &[String],
    kind: &str,
    text: &str,
) -> (usize, Vec<String>) {
    let mut sent = 0usize;
    let mut errors = Vec::new();
    for chat_id in chats {
        match send_message(
            &state.http,
            &state.cfg.telegram_api_base,
            token,
            chat_id,
            text,
        )
        .await
        {
            Ok(message_id) => {
                sent += 1;
                record_event(
                    &state.pool,
                    kind,
                    chat_id,
                    true,
                    &format!("message_id={message_id}"),
                )
                .await;
            }
            Err(e) => {
                errors.push(format!("{chat_id}: {e}"));
                record_event(&state.pool, kind, chat_id, false, &e).await;
            }
        }
    }
    (sent, errors)
}

pub async fn send_test_message(state: &AppState, text: &str) -> Result<usize, String> {
    let cfg = load_config(&state.pool)
        .await
        .map_err(|e| format!("gagal memuat konfigurasi bot: {e}"))?;
    let token = state
        .keys
        .decrypt_secret(Some(&cfg.token_enc))
        .map_err(|e| format!("gagal mendekripsi token bot: {e}"))?;
    if token.is_empty() {
        return Err("Token bot belum diisi.".into());
    }
    let chats = parse_chat_ids(&cfg.chat_ids)?;
    if chats.is_empty() {
        return Err("Belum ada Chat ID penerima. Isi Chat ID di formulir lalu simpan.".into());
    }
    let (sent, errors) = send_message_to_chats(state, &token, &chats, "test", text).await;
    if sent == 0 {
        return Err(format!("Gagal mengirim pesan uji: {}", errors.join("; ")));
    }
    if !errors.is_empty() {
        return Err(format!(
            "Terkirim ke {sent} chat, sebagian gagal: {}",
            errors.join("; ")
        ));
    }
    Ok(sent)
}

async fn alert_channel(state: &AppState, toggle: &str) -> Option<(String, Vec<String>)> {
    let cfg = load_config(&state.pool).await.ok()?;
    if !cfg.enabled {
        return None;
    }
    let allowed = match toggle {
        "outage" => cfg.notify_outage,
        "power_failure" => cfg.notify_power_failure,
        "restore" => cfg.notify_restore,
        _ => false,
    };
    if !allowed {
        return None;
    }
    let token = state.keys.decrypt_secret(Some(&cfg.token_enc)).ok()?;
    if token.is_empty() {
        return None;
    }
    let chats = parse_chat_ids(&cfg.chat_ids).ok()?;
    if chats.is_empty() {
        return None;
    }
    Some((token, chats))
}

async fn dispatch_alert(state: &AppState, toggle: &str, kind: &str, text: &str) {
    let Some((token, chats)) = alert_channel(state, toggle).await else {
        return;
    };
    let (sent, errors) = send_message_to_chats(state, &token, &chats, kind, text).await;
    if !errors.is_empty() {
        tracing::warn!(
            kind,
            sent,
            errors = %errors.join("; "),
            "telegram alert partially failed"
        );
    } else {
        tracing::info!(kind, sent, "telegram alert sent");
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn notify_outage(
    state: &AppState,
    site: &str,
    gateway: &str,
    node_id: &str,
    node_name: &str,
    battery: Option<f64>,
    restored: bool,
    duration_secs: Option<i64>,
    at: DateTime<Utc>,
) {
    let battery_text = battery
        .map(|b| format!("{b:.0}%"))
        .unwrap_or_else(|| "—".into());
    let (toggle, kind, title, status_line) = if restored {
        (
            "restore",
            "outage_restore",
            "✅ LISTRIK KEMBALI (PLN NORMAL)",
            "Status: power_status=1 (PLN kembali menyala)",
        )
    } else {
        (
            "outage",
            "outage",
            "⚠️ ALERT PEMADAMAN LISTRIK",
            "Status: power_status=0 (PLN PADAM)",
        )
    };
    let duration_line = if restored {
        format!(
            "\nDurasi padam: {}",
            duration_secs
                .map(format_duration)
                .unwrap_or_else(|| "tidak diketahui".into())
        )
    } else {
        String::new()
    };
    let text = format!(
        "{title}\nNode: {node_name} ({node_id})\nSite/Gateway: {site} / {gateway}\nBaterai: {battery_text}\nWaktu: {}\n{status_line}{duration_line}",
        fmt_wib(Some(at))
    );
    dispatch_alert(state, toggle, kind, &text).await;
}

pub async fn notify_power_failure(
    state: &AppState,
    site: &str,
    gateway: &str,
    panel_id: &str,
    panel_name: &str,
    summary: &str,
    at: DateTime<Utc>,
) {
    let text = format!(
        "⚠️ ALERT POWER FAILURE / LAMPU MATI (PANEL)\nPanel: {panel_name} ({panel_id})\nSite/Gateway: {site} / {gateway}\nSumber: pembacaan panel\n{summary}\nWaktu: {}\nKriteria: data tegangan tidak terkirim atau semua tegangan fasa < {:.0} V",
        fmt_wib(Some(at)),
        POWER_FAILURE_VOLTAGE_V
    );
    dispatch_alert(state, "power_failure", "power_failure", &text).await;
}

#[allow(clippy::too_many_arguments)]
pub async fn notify_power_restore(
    state: &AppState,
    site: &str,
    gateway: &str,
    panel_id: &str,
    panel_name: &str,
    summary: &str,
    duration_secs: Option<i64>,
    at: DateTime<Utc>,
) {
    let duration_text = duration_secs
        .map(format_duration)
        .unwrap_or_else(|| "tidak diketahui".into());
    let text = format!(
        "✅ LISTRIK NYALA KEMBALI (PANEL)\nPanel: {panel_name} ({panel_id})\nSite/Gateway: {site} / {gateway}\n{summary}\nWaktu: {}\nDurasi padam: {duration_text}",
        fmt_wib(Some(at))
    );
    dispatch_alert(state, "restore", "power_restore", &text).await;
}

async fn active_influx(state: &AppState) -> Result<Option<(InfluxCredentials, String)>, String> {
    let profile: Option<(String, String, String, String, i32)> = sqlx::query_as(
        "SELECT url, org, token_enc, bucket, timeout_ms FROM influx_profiles WHERE is_active LIMIT 1",
    )
    .fetch_optional(&state.pool)
    .await
    .map_err(|e| format!("gagal memuat profil InfluxDB: {e}"))?;
    let Some((url, org, token_enc, bucket, timeout_ms)) = profile else {
        return Ok(None);
    };
    let token = state
        .keys
        .decrypt_secret(Some(&token_enc))
        .map_err(|e| format!("gagal mendekripsi token InfluxDB: {e}"))?;
    if token.is_empty() {
        return Ok(None);
    }
    Ok(Some((
        InfluxCredentials {
            url,
            org,
            token,
            timeout_ms: timeout_ms.max(5_000) as u64,
        },
        bucket,
    )))
}

async fn build_status_text(state: &AppState) -> Result<String, String> {
    let pool = &state.pool;
    let (gw_total, gw_online): (i64, i64) =
        sqlx::query_as("SELECT count(*), count(*) FILTER (WHERE online) FROM gateways")
            .fetch_one(pool)
            .await
            .map_err(|e| e.to_string())?;
    let (node_total, node_online): (i64, i64) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER (WHERE online) FROM nodes WHERE archived_at IS NULL",
    )
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())?;
    let (panel_total, panel_online): (i64, i64) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER (WHERE online) FROM nodes WHERE kind='node-panel' AND archived_at IS NULL",
    )
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())?;
    let outages: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM nodes WHERE kind='node-alert' AND archived_at IS NULL AND state->>'power_status' = '0'",
    )
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())?;
    let failures: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM nodes WHERE kind='node-panel' AND archived_at IS NULL AND state->>'power_failure' = 'true'",
    )
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())?;
    let bucket: Option<String> =
        sqlx::query_scalar("SELECT bucket FROM influx_profiles WHERE is_active LIMIT 1")
            .fetch_optional(pool)
            .await
            .map_err(|e| e.to_string())?;
    let alerts: Vec<AlertNodeInfo> = sqlx::query_as(
        "SELECT node_id, name, state, online, battery_percent, last_seen_at
             FROM nodes WHERE kind='node-alert' AND archived_at IS NULL ORDER BY node_id",
    )
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    let mqtt = state.mqtt.snapshot().await;
    let mut lines = vec![
        "📡 STATUS POWER MONITORING".to_string(),
        format!("Waktu: {}", fmt_wib(Some(Utc::now()))),
        format!(
            "MQTT backend: {}",
            if mqtt.connected {
                "Terhubung"
            } else {
                "Terputus"
            }
        ),
        format!("Gateway online: {gw_online}/{gw_total}"),
        format!("Node online: {node_online}/{node_total} (panel {panel_online}/{panel_total})"),
        format!("Gedung padam: {outages} node"),
        format!("Panel power failure: {failures} panel"),
        format!(
            "Bucket aktif: {}",
            bucket.unwrap_or_else(|| "—".to_string())
        ),
        String::new(),
        "Status alert gedung:".to_string(),
    ];
    if alerts.is_empty() {
        lines.push("- Belum ada node alert terdaftar.".into());
    } else {
        for (node_id, name, st, online, battery, last_seen) in alerts {
            let status = match st.get("power_status").and_then(Value::as_i64) {
                Some(0) => "PLN PADAM",
                Some(1) => "PLN Normal",
                _ => "Belum ada data",
            };
            let battery_text = battery
                .map(|b| format!("{b:.0}%"))
                .unwrap_or_else(|| "—".into());
            lines.push(format!(
                "- {name} ({node_id}): {status} · baterai {battery_text} · {} · terakhir {}",
                if online { "online" } else { "offline" },
                fmt_ago(last_seen)
            ));
        }
    }
    Ok(lines.join("\n"))
}

async fn build_panels_text(state: &AppState) -> Result<String, String> {
    let rows: Vec<PanelListRow> = sqlx::query_as(
        "SELECT node_id, name, online, capacity_kva
         FROM nodes WHERE kind='node-panel' AND archived_at IS NULL ORDER BY node_id",
    )
    .fetch_all(&state.pool)
    .await
    .map_err(|e| e.to_string())?;
    if rows.is_empty() {
        return Ok("Belum ada panel terdaftar.".into());
    }
    let mut lines = vec![format!("📋 DAFTAR PANEL ({})", rows.len())];
    for (node_id, name, online, cap) in rows {
        lines.push(format!(
            "- {node_id} · {name} · {} · {:.0} kVA",
            if online { "Online" } else { "Offline" },
            cap.unwrap_or(33.0),
        ));
    }
    lines.push(String::new());
    lines.push("Ketik /data PANEL-05 untuk data kelistrikan terbaru.".into());
    Ok(lines.join("\n"))
}

async fn build_alerts_text(state: &AppState) -> Result<String, String> {
    let alerts: Vec<AlertNodeInfo> = sqlx::query_as(
        "SELECT node_id, name, state, online, battery_percent, last_seen_at
             FROM nodes WHERE kind='node-alert' AND archived_at IS NULL ORDER BY node_id",
    )
    .fetch_all(&state.pool)
    .await
    .map_err(|e| e.to_string())?;
    let failures: Vec<(String, String, Option<DateTime<Utc>>)> = sqlx::query_as(
        "SELECT node_id, name, last_seen_at FROM nodes
         WHERE kind='node-panel' AND archived_at IS NULL AND state->>'power_failure' = 'true'
         ORDER BY node_id",
    )
    .fetch_all(&state.pool)
    .await
    .map_err(|e| e.to_string())?;
    let mut lines = vec!["🚨 STATUS ALERT".to_string()];
    if alerts.is_empty() {
        lines.push("- Belum ada node alert terdaftar.".into());
    } else {
        for (node_id, name, st, online, battery, last_seen) in alerts {
            let status = match st.get("power_status").and_then(Value::as_i64) {
                Some(0) => "PLN PADAM",
                Some(1) => "PLN Normal",
                _ => "Belum ada data",
            };
            let battery_text = battery
                .map(|b| format!("{b:.0}%"))
                .unwrap_or_else(|| "—".into());
            lines.push(format!(
                "- {name} ({node_id}): {status} · baterai {battery_text} · {} · terakhir {}",
                if online { "online" } else { "offline" },
                fmt_ago(last_seen)
            ));
        }
    }
    lines.push(String::new());
    lines.push("Panel dengan power failure aktif:".into());
    if failures.is_empty() {
        lines.push("- Tidak ada.".into());
    } else {
        for (node_id, name, last_seen) in failures {
            lines.push(format!(
                "- {name} ({node_id}) · terakhir {}",
                fmt_ago(last_seen)
            ));
        }
    }
    Ok(lines.join("\n"))
}

async fn build_panel_data_text(state: &AppState, arg: &str) -> Result<String, String> {
    let wanted = normalize_panel_arg(arg);
    if wanted.is_empty() {
        return build_panels_text(state).await;
    }
    type PanelInfoRow = (
        String,
        String,
        bool,
        Option<f64>,
        Value,
        Option<DateTime<Utc>>,
        String,
        String,
    );
    let row: Option<PanelInfoRow> = sqlx::query_as(
        "SELECT n.node_id, n.name, n.online, n.capacity_kva, n.state, n.last_seen_at,
                s.slug, p.slug
         FROM nodes n JOIN gateway_pairs p ON p.id=n.pair_id JOIN sites s ON s.id=p.site_id
         WHERE n.kind='node-panel' AND n.archived_at IS NULL AND upper(n.node_id)=upper($1)
         LIMIT 1",
    )
    .bind(&wanted)
    .fetch_optional(&state.pool)
    .await
    .map_err(|e| e.to_string())?;
    let Some((node_id, name, online, capacity, node_state, last_seen, site, gateway)) = row else {
        return Ok(format!(
            "Panel '{arg}' tidak ditemukan. Ketik /panels untuk melihat daftar panel."
        ));
    };
    let cap = capacity.unwrap_or(33.0);
    let mut lines = vec![
        format!("📊 DATA KELISTRIKAN {node_id} — {name}"),
        format!("Site/Gateway: {site} / {gateway}"),
        format!(
            "Status perangkat: {} · terakhir {}",
            if online { "Online" } else { "Offline" },
            fmt_ago(last_seen)
        ),
        format!("Kapasitas panel: {:.0} kVA", cap),
    ];
    let failure = node_state.get("power_failure").and_then(Value::as_bool) == Some(true);
    if failure {
        let since = node_state.get("power_outage_since").and_then(Value::as_i64);
        let duration = since
            .map(|s| format_duration(Utc::now().timestamp() - s))
            .unwrap_or_else(|| "—".into());
        lines.push(format!(
            "⚠️ Status kelistrikan: LAMPU MATI / POWER FAILURE (sudah {duration})"
        ));
    } else {
        lines.push("Status kelistrikan: Normal".into());
    }
    let mut latest: HashMap<String, (DateTime<Utc>, f64)> = HashMap::new();
    match active_influx(state).await {
        Err(e) => lines.push(format!("Data InfluxDB tidak tersedia: {e}")),
        Ok(None) => lines.push("Profil InfluxDB aktif belum tersedia.".into()),
        Ok(Some((creds, bucket))) => {
            match query_latest_panel(&state.http, &creds, &bucket, &site, &node_id).await {
                Err(e) => lines.push(format!("Query InfluxDB gagal: {e}")),
                Ok(points) if points.is_empty() => {
                    lines.push("Belum ada data telemetri 24 jam terakhir.".into())
                }
                Ok(points) => {
                    for p in points {
                        let entry = latest.entry(p.field).or_insert((p.time, p.value));
                        if p.time >= entry.0 {
                            *entry = (p.time, p.value);
                        }
                    }
                }
            }
        }
    }
    let val = |field: &str| latest.get(field).map(|(_, v)| *v);
    if let Some(v) = val("power_active_total_w") {
        lines.push(format!("Daya aktif total: {:.2} kW", v / 100.0));
    }
    if let Some(v) = val("power_apparent_total_va") {
        let kva = v / 100.0;
        if cap > 0.0 {
            lines.push(format!(
                "Daya semu: {:.2} kVA (Beban {:.1}%)",
                kva,
                kva / cap * 100.0
            ));
        } else {
            lines.push(format!("Daya semu: {:.2} kVA", kva));
        }
    }
    if let Some(v) = val("power_reactive_total_var") {
        lines.push(format!("Daya reaktif: {:.2} kVAr", v / 100.0));
    }
    let phase_powers = [
        ("L1", val("power_active_l1_w")),
        ("L2", val("power_active_l2_w")),
        ("L3", val("power_active_l3_w")),
    ];
    if phase_powers.iter().any(|(_, v)| v.is_some()) {
        let text = phase_powers
            .iter()
            .map(|(label, v)| {
                format!(
                    "{label} {}",
                    v.map(|x| format!("{:.2} kW", x / 100.0))
                        .unwrap_or_else(|| "—".into())
                )
            })
            .collect::<Vec<_>>()
            .join(" · ");
        lines.push(format!("Daya aktif per fasa: {text}"));
    }
    let pf = val("power_factor").map(|v| format!("{v:.3}"));
    let hz = val("frequency_hz").map(|v| format!("{v:.2} Hz"));
    if pf.is_some() || hz.is_some() {
        lines.push(format!(
            "PF: {} · Frekuensi: {}",
            pf.unwrap_or_else(|| "—".into()),
            hz.unwrap_or_else(|| "—".into())
        ));
    }
    let fmt_v = |x: Option<f64>| x.map(|v| format!("{v:.1} V")).unwrap_or_else(|| "—".into());
    let ln = [
        val("voltage_l1_v"),
        val("voltage_l2_v"),
        val("voltage_l3_v"),
    ];
    if ln.iter().any(|v| v.is_some()) {
        lines.push(format!(
            "Tegangan L-N: L1 {} · L2 {} · L3 {}",
            fmt_v(ln[0]),
            fmt_v(ln[1]),
            fmt_v(ln[2])
        ));
    } else {
        lines.push("Tegangan L-N: data tegangan tidak terkirim".into());
    }
    let ll = [
        val("voltage_l12_v"),
        val("voltage_l23_v"),
        val("voltage_l31_v"),
    ];
    if ll.iter().any(|v| v.is_some()) {
        lines.push(format!(
            "Tegangan L-L: L12 {} · L23 {} · L31 {}",
            fmt_v(ll[0]),
            fmt_v(ll[1]),
            fmt_v(ll[2])
        ));
    }
    let i1 = val("current_l1_a");
    let i2 = val("current_l2_a");
    let i3 = val("current_l3_a");
    let neutral = val("current_neutral_a");
    if i1.is_some() || i2.is_some() || i3.is_some() {
        let fmt_a = |x: Option<f64>| x.map(|v| format!("{v:.1} A")).unwrap_or_else(|| "—".into());
        let mut line = format!(
            "Arus: L1 {} · L2 {} · L3 {}",
            fmt_a(i1),
            fmt_a(i2),
            fmt_a(i3)
        );
        if let Some(n) = neutral {
            line.push_str(&format!(" · N {n:.1} A"));
        }
        lines.push(line);
    }
    if let Some(last) = latest.values().map(|(t, _)| *t).max() {
        lines.push(format!("Waktu data: {}", fmt_wib(Some(last))));
    }
    Ok(lines.join("\n"))
}

fn help_text() -> &'static str {
    "🤖 BOT POWER MONITORING\n\nPerintah yang tersedia:\n/status — ringkasan sistem & status listrik\n/panels — daftar panel\n/data PANEL-05 — data kelistrikan panel (engineering)\n/panel PANEL-05 — alias /data\n/alerts — status pemadaman & power failure\n/id — tampilkan Chat ID chat ini\n/help — bantuan\n\nChat ID harus terdaftar di menu Konfigurasi → Bot Telegram."
}

async fn handle_update(state: &AppState, token: &str, cfg: &TelegramConfigRow, update: RawUpdate) {
    let Some(msg) = update.message.as_ref() else {
        return;
    };
    let Some(text) = msg.text.as_deref() else {
        return;
    };
    let Some((cmd, args)) = parse_command(text) else {
        return;
    };
    if let Some(date) = msg.date {
        if Utc::now().timestamp() - date > MAX_UPDATE_AGE_SECS {
            return;
        }
    }
    let chat_id = msg.chat.id.to_string();
    let username = msg
        .chat
        .username
        .as_deref()
        .or_else(|| msg.from.as_ref().and_then(|u| u.username.as_deref()));
    let reply = if cmd == "id" || cmd == "chatid" {
        let mut line = format!(
            "Chat ID: {}\nTipe: {}",
            msg.chat.id,
            msg.chat.kind.as_deref().unwrap_or("—")
        );
        if let Some(title) = &msg.chat.title {
            line.push_str(&format!("\nJudul: {title}"));
        }
        if let Some(u) = username {
            line.push_str(&format!("\nUsername: @{}", u.trim_start_matches('@')));
        }
        line.push_str("\n\nSalin Chat ID ini ke menu Konfigurasi → Bot Telegram (boleh lebih dari satu, pisahkan koma).");
        line
    } else if matches!(cmd.as_str(), "start" | "help" | "bantuan") {
        help_text().to_string()
    } else if !chat_allowed(&cfg.chat_ids, msg.chat.id, username) {
        format!(
            "⛔ Chat ini belum diizinkan untuk mengakses data.\nChat ID: {}\nMinta administrator menambahkan Chat ID ini di menu Konfigurasi → Bot Telegram.",
            msg.chat.id
        )
    } else {
        match cmd.as_str() {
            "status" | "ringkasan" | "cek" => build_status_text(state)
                .await
                .unwrap_or_else(|e| format!("Gagal mengambil status: {e}")),
            "panels" | "daftar" => build_panels_text(state)
                .await
                .unwrap_or_else(|e| format!("Gagal mengambil daftar panel: {e}")),
            "panel" | "data" => {
                if args.trim().is_empty() {
                    build_panels_text(state)
                        .await
                        .unwrap_or_else(|e| format!("Gagal mengambil daftar panel: {e}"))
                } else {
                    let panel = args.split_whitespace().next().unwrap_or("");
                    build_panel_data_text(state, panel)
                        .await
                        .unwrap_or_else(|e| format!("Gagal mengambil data panel: {e}"))
                }
            }
            "alerts" | "pemadaman" => build_alerts_text(state)
                .await
                .unwrap_or_else(|e| format!("Gagal mengambil status alert: {e}")),
            _ => format!("Perintah tidak dikenal.\n\n{}", help_text()),
        }
    };
    match send_message(
        &state.http,
        &state.cfg.telegram_api_base,
        token,
        &chat_id,
        &reply,
    )
    .await
    {
        Ok(message_id) => {
            record_event(
                &state.pool,
                "command",
                &chat_id,
                true,
                &format!("/{cmd} message_id={message_id}"),
            )
            .await;
        }
        Err(e) => {
            record_event(
                &state.pool,
                "command",
                &chat_id,
                false,
                &format!("/{cmd}: {e}"),
            )
            .await;
        }
    }
}

async fn poll_enabled(state: &AppState, cfg: &TelegramConfigRow) -> Result<(), String> {
    let token = state
        .keys
        .decrypt_secret(Some(&cfg.token_enc))
        .map_err(|e| format!("gagal mendekripsi token bot: {e}"))?;
    if token.is_empty() {
        update_health(&state.pool, None, Some("Token bot belum diisi.")).await;
        return Err("token bot belum diisi".into());
    }
    if cfg.last_checked_at.is_none() {
        // Long polling cannot run while a webhook is active. Best effort: if
        // this fails, getUpdates below returns the actionable Telegram error.
        if let Err(e) = delete_webhook(&state.http, &state.cfg.telegram_api_base, &token).await {
            tracing::debug!(error = %e, "deleteWebhook best-effort failed");
        }
    }
    let mut username = cfg.bot_username.clone();
    if username.is_empty() {
        let info = get_me(&state.http, &state.cfg.telegram_api_base, &token).await?;
        username = info
            .username
            .clone()
            .unwrap_or_else(|| format!("bot-{}", info.id));
        update_health(&state.pool, Some(&username), None).await;
    }
    let offset = cfg.last_update_id.saturating_add(1);
    let updates = get_updates(&state.http, &state.cfg.telegram_api_base, &token, offset).await?;
    update_health(&state.pool, Some(&username), None).await;
    let mut max_update_id = cfg.last_update_id;
    for update in updates {
        max_update_id = max_update_id.max(update.update_id);
        handle_update(state, &token, cfg, update).await;
    }
    if max_update_id > cfg.last_update_id {
        sqlx::query("UPDATE telegram_config SET last_update_id=$1 WHERE id=1")
            .bind(max_update_id)
            .execute(&state.pool)
            .await
            .map_err(|e| format!("gagal menyimpan offset update: {e}"))?;
    }
    Ok(())
}

pub async fn bot_loop(state: AppState) {
    loop {
        let cfg = match load_config(&state.pool).await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(error = %e, "gagal memuat konfigurasi Telegram");
                tokio::time::sleep(Duration::from_secs(3)).await;
                continue;
            }
        };
        if !cfg.enabled {
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        }
        if let Err(e) = poll_enabled(&state, &cfg).await {
            tracing::warn!(error = %e, "telegram bot polling error");
            update_health(&state.pool, None, Some(&e)).await;
            tokio::time::sleep(Duration::from_secs(3)).await;
        } else {
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn token_validation_accepts_botfather_format_and_rejects_bad_values() {
        let token = "123456789:AAFakeSecret_ForTests_Only_1234567890";
        assert_eq!(validate_token(&format!("  {token} ")).unwrap(), token);
        assert!(validate_token("not-a-token").is_err());
        assert!(validate_token("abc:AAFakeSecret_ForTests_Only_1234567890").is_err());
        assert!(validate_token("123456:short").is_err());
        assert!(validate_token("123456:AAFakeSecret_ForTests_Only_1234567890 extra").is_err());
    }

    #[test]
    fn chat_ids_parse_dedup_and_validate() {
        let ids = parse_chat_ids(" 12345, -100999  @MyChannel,12345 ").unwrap();
        assert_eq!(ids, vec!["12345", "-100999", "@MyChannel"]);
        assert_eq!(normalize_chat_ids("1, 2\n3").unwrap(), "1,2,3");
        assert!(parse_chat_ids("abc").is_err());
        assert!(parse_chat_ids("@bad-name").is_err());
        assert!(chat_allowed("12345,@MyChannel", 12345, None));
        assert!(chat_allowed("12345,@MyChannel", -1, Some("mychannel")));
        assert!(!chat_allowed("12345", -1, Some("mychannel")));
    }

    #[test]
    fn power_failure_detection_uses_voltage_missing_or_below_5v() {
        let normal = json!({"voltage":{"v1":232.0,"v2":233.0,"v3":234.0},"power":{"total":2911.0}});
        assert!(!is_power_failure(&normal));
        let low_v = json!({"voltage":{"v1":4.9,"v2":0.0,"v3":3.0},"power":{"total":2911.0}});
        assert!(is_power_failure(&low_v));
        let above = json!({"voltage":{"v1":5.1,"v2":5.1,"v3":5.1}});
        assert!(!is_power_failure(&above));
        // Voltage telemetry absent => treated as a blackout even if other fields arrive.
        assert!(is_power_failure(&json!({"power":{"total":0.0}})));
        assert!(is_power_failure(&json!({"power":{"total":200.0}})));
        assert!(is_power_failure(&json!({"voltage":{}})));
        // L-L fallback only when L-N absent.
        assert!(!is_power_failure(
            &json!({"voltage":{"v12":400.0,"v23":401.0,"v31":402.0}})
        ));
        assert!(is_power_failure(
            &json!({"voltage":{"v12":1.0,"v23":2.0,"v31":3.0}})
        ));
    }

    #[test]
    fn duration_formatting_is_human_readable() {
        assert_eq!(format_duration(0), "0 detik");
        assert_eq!(format_duration(8), "8 detik");
        assert_eq!(format_duration(125), "2 menit 5 detik");
        assert_eq!(format_duration(3723), "1 jam 2 menit 3 detik");
        assert_eq!(format_duration(-5), "0 detik");
    }

    #[test]
    fn commands_strip_bot_username_and_panel_args_normalize() {
        assert_eq!(parse_command("/status@my_bot"), Some(("status".into(), "")));
        assert_eq!(
            parse_command(" /panel   panel-5 "),
            Some(("panel".into(), "panel-5"))
        );
        assert_eq!(parse_command("hello"), None);
        assert_eq!(normalize_panel_arg("5"), "PANEL-05");
        assert_eq!(normalize_panel_arg("panel-11"), "PANEL-11");
        assert_eq!(normalize_panel_arg("PANEL-02"), "PANEL-02");
    }

    #[test]
    fn redact_removes_token_and_secret() {
        let token = "123456789:AAFakeSecret_ForTests_Only_1234567890";
        let msg = format!("POST https://api.telegram.org/bot{token}/getMe failed");
        let cleaned = redact(&msg, token);
        assert!(!cleaned.contains(token));
        assert!(!cleaned.contains("AAFakeSecret_ForTests_Only_1234567890"));
        assert!(cleaned.contains("[redacted]"));
    }

    #[tokio::test]
    async fn api_client_get_me_send_and_updates_work_with_mock_server() {
        let sent: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let state_sent = sent.clone();
        // Tiny raw TCP mock for the Telegram Bot API (no real token/network).
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let state_sent = state_sent.clone();
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = vec![0u8; 65536];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let path = req
                        .lines()
                        .next()
                        .unwrap_or("")
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("");
                    let body_start = req.find("\r\n\r\n").map(|i| i + 4).unwrap_or(req.len());
                    let body = req[body_start..].to_string();
                    let response = if path.ends_with("/getMe") {
                        json!({"ok": true, "result": {"id": 42, "is_bot": true, "first_name": "Mock", "username": "mock_power_bot"}})
                    } else if path.ends_with("/sendMessage") {
                        if let Ok(v) = serde_json::from_str::<Value>(&body) {
                            state_sent.lock().unwrap().push(v);
                        }
                        json!({"ok": true, "result": {"message_id": 77}})
                    } else if path.ends_with("/getUpdates") {
                        json!({"ok": true, "result": []})
                    } else if path.ends_with("/deleteWebhook") {
                        json!({"ok": true, "result": true})
                    } else {
                        json!({"ok": false, "description": "not found"})
                    };
                    let payload = response.to_string();
                    let resp = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}", payload.len(), payload);
                    let _ = socket.write_all(resp.as_bytes()).await;
                });
            }
        });
        let base = format!("http://{addr}");
        let http = Client::new();
        let token = "123456789:AAFakeSecret_ForTests_Only_1234567890";
        let me = get_me(&http, &base, token).await.unwrap();
        assert_eq!(me.username.as_deref(), Some("mock_power_bot"));
        assert_eq!(
            send_message(&http, &base, token, "12345", "hello")
                .await
                .unwrap(),
            77
        );
        assert_eq!(sent.lock().unwrap()[0]["chat_id"], "12345");
        let updates = get_updates(&http, &base, token, 1).await.unwrap();
        assert!(updates.is_empty());
        server.abort();
    }
}

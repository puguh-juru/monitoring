pub mod auth;
pub mod config;
pub mod configs;
pub mod crypto;
pub mod db;
pub mod error;
pub mod influx;
pub mod ingest;
pub mod models;
pub mod mqtt;
pub mod ota;
pub mod reports;
pub mod state;
pub mod telegram;
pub mod web;

use crate::config::AppConfig;
use crate::crypto::KeyRing;
use crate::mqtt::MqttManager;
use crate::state::AppState;
use anyhow::Context;
use sqlx::postgres::PgPoolOptions;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;

pub async fn connect_pool(database_url: &str) -> anyhow::Result<sqlx::PgPool> {
    let mut last_err = None;
    for attempt in 1..=20 {
        match PgPoolOptions::new()
            .max_connections(10)
            .connect(database_url)
            .await
        {
            Ok(pool) => return Ok(pool),
            Err(e) => {
                tracing::warn!(attempt, error = %e, "PostgreSQL not ready yet");
                last_err = Some(e);
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
    Err(anyhow::anyhow!(
        "could not connect to PostgreSQL: {:?}",
        last_err
    ))
}

pub async fn migrate(pool: &sqlx::PgPool) -> anyhow::Result<()> {
    sqlx::migrate!("../../migrations")
        .run(pool)
        .await
        .context("running database migrations")?;
    Ok(())
}

pub fn build_state(pool: sqlx::PgPool, cfg: AppConfig) -> anyhow::Result<AppState> {
    let keys = Arc::new(KeyRing::new(
        &cfg.master_key,
        cfg.ota_signing_seed_hex.as_deref(),
        &cfg.ota_key_id,
    )?);
    let http = reqwest::Client::builder()
        .user_agent("powerd/0.1")
        .timeout(Duration::from_secs(35))
        .build()?;
    Ok(AppState {
        pool,
        cfg: Arc::new(cfg),
        keys,
        mqtt: MqttManager::new(),
        http,
        outbox_notify: Arc::new(Notify::new()),
        command_notify: Arc::new(Notify::new()),
    })
}

/// Spawn background workers. Returns the ingest channel sender (also owned by MQTT supervisor).
pub fn spawn_workers(state: &AppState) -> tokio::sync::mpsc::Sender<mqtt::InboundMessage> {
    let (tx, rx) = tokio::sync::mpsc::channel::<mqtt::InboundMessage>(2048);

    {
        let pool = state.pool.clone();
        let keys = state.keys.clone();
        let http = state.http.clone();
        let notify = state.outbox_notify.clone();
        tokio::spawn(async move {
            influx::writer_loop(pool, keys, http, notify).await;
        });
    }
    {
        let st = state.clone();
        tokio::spawn(async move {
            ingest::ingest_loop(st, rx).await;
        });
    }
    {
        let pool = state.pool.clone();
        let keys = state.keys.clone();
        let manager = state.mqtt.clone();
        let tx = tx.clone();
        tokio::spawn(async move {
            mqtt::supervisor_loop(pool, keys, manager, tx).await;
        });
    }
    {
        let st = state.clone();
        tokio::spawn(async move {
            configs::dispatcher_loop(st).await;
        });
    }
    {
        let st = state.clone();
        tokio::spawn(async move {
            ota::dispatcher_loop(st).await;
        });
    }
    {
        let st = state.clone();
        tokio::spawn(async move {
            ingest::presence_loop(st).await;
        });
    }
    {
        let st = state.clone();
        tokio::spawn(async move {
            telegram::bot_loop(st).await;
        });
    }
    {
        let pool = state.pool.clone();
        tokio::spawn(async move {
            loop {
                if let Err(e) = ota::expire_stale_jobs(&pool).await {
                    tracing::debug!(error = %e, "expire OTA jobs error");
                }
                db::prune_old_rows(&pool).await;
                tokio::time::sleep(Duration::from_secs(300)).await;
            }
        });
    }
    {
        let st = state.clone();
        tokio::spawn(async move {
            // Periodic weekly report: Monday 06:00 WIB for previous week.
            loop {
                let now = chrono::Utc::now();
                let wib = now + chrono::Duration::hours(7);
                let is_monday = chrono::Datelike::weekday(&wib) == chrono::Weekday::Mon;
                if is_monday && chrono::Timelike::hour(&wib) >= 6 {
                    let ws = reports::previous_week_start(now);
                    let panels: Vec<String> = sqlx::query_scalar(
                        "SELECT node_id FROM nodes WHERE kind='node-panel' AND archived_at IS NULL ORDER BY node_id",
                    )
                    .fetch_all(&st.pool)
                    .await
                    .unwrap_or_default();
                    for panel in panels {
                        let exists: i64 = sqlx::query_scalar(
                            "SELECT count(*) FROM reports WHERE week_start=$1 AND panel_key=$2",
                        )
                        .bind(ws)
                        .bind(&panel)
                        .fetch_one(&st.pool)
                        .await
                        .unwrap_or(1);
                        if exists == 0 && st.mqtt.snapshot().await.connected {
                            if let Err(e) =
                                reports::generate_weekly_report(&st, ws, None, &panel).await
                            {
                                tracing::warn!(panel = %panel, error = %e, "scheduled weekly report failed");
                            }
                        }
                    }
                }
                tokio::time::sleep(Duration::from_secs(1800)).await;
            }
        });
    }
    tx
}

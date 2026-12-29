use anyhow::Context;
use powerd::config::AppConfig;
use powerd::{build_state, connect_pool, db, migrate, spawn_workers, web};
use std::net::SocketAddr;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,sqlx=warn,rumqttc=warn"));
    if std::env::var("LOG_FORMAT").as_deref() == Ok("json") {
        tracing_subscriber::fmt()
            .json()
            .with_env_filter(filter)
            .init();
    } else {
        tracing_subscriber::fmt().with_env_filter(filter).init();
    }

    let cfg = AppConfig::from_env().context("loading configuration")?;

    if let Some(cmd) = std::env::args().nth(1) {
        match cmd.as_str() {
            "mock-image" => {
                // powerd mock-image <chip_id> <version> <project> <out.bin> [filler_bytes]
                let chip: u16 = std::env::args()
                    .nth(2)
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                let version = std::env::args().nth(3).unwrap_or_else(|| "2.0.0".into());
                let project = std::env::args().nth(4).unwrap_or_else(|| "firmware".into());
                let out = std::env::args()
                    .nth(5)
                    .unwrap_or_else(|| "mock-firmware.bin".into());
                let filler: usize = std::env::args()
                    .nth(6)
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(4096);
                let bytes = power_core::ota::mock_esp_image(chip, &version, &project, filler);
                std::fs::write(&out, bytes)?;
                println!("wrote {out}");
                return Ok(());
            }
            "print-ota-pubkey" => {
                let cfg = AppConfig::from_env()?;
                let keys = powerd::crypto::KeyRing::new(
                    &cfg.master_key,
                    cfg.ota_signing_seed_hex.as_deref(),
                    &cfg.ota_key_id,
                )?;
                println!("{}", keys.ota_public_hex);
                return Ok(());
            }
            "backfill-panel-v2" => {
                // powerd backfill-panel-v2 [--site S] [--gateway G] [--panel P]
                //        [--start -30d|1970-01-01T00:00:00Z] [--bucket B]
                let args: Vec<String> = std::env::args().collect();
                let flag = |name: &str| -> Option<String> {
                    args.windows(2).find(|w| w[0] == name).map(|w| w[1].clone())
                };
                let site = flag("--site").unwrap_or_else(|| cfg.legacy_site.clone());
                let gateway = flag("--gateway").unwrap_or_else(|| cfg.legacy_gateway.clone());
                let panel = flag("--panel").unwrap_or_else(|| "PANEL-01".into());
                let start = flag("--start").unwrap_or_else(|| "1970-01-01T00:00:00Z".into());
                let pool = connect_pool(&cfg.database_url).await?;
                migrate(&pool).await?;
                let state = build_state(pool, cfg)?;
                let profile: Option<(String, String, String, String, i32)> = sqlx::query_as(
                    "SELECT url, org, token_enc, bucket, timeout_ms FROM influx_profiles WHERE is_active LIMIT 1",
                )
                .fetch_optional(&state.pool)
                .await?;
                let Some((url, org, token_enc, mut bucket, timeout_ms)) = profile else {
                    anyhow::bail!("belum ada profil InfluxDB aktif untuk backfill");
                };
                if let Some(b) = flag("--bucket") {
                    bucket = b;
                }
                let token = state.keys.decrypt_secret(Some(&token_enc))?;
                let creds = powerd::influx::InfluxCredentials {
                    url,
                    org,
                    token,
                    timeout_ms: timeout_ms.max(30_000) as u64,
                };
                powerd::influx::backfill_panel_v2(
                    &state.http,
                    &creds,
                    &bucket,
                    &site,
                    &gateway,
                    &panel,
                    &start,
                )
                .await
                .map_err(anyhow::Error::msg)?;
                println!(
                    "backfill panel_data -> panel_data_v2 selesai: bucket={bucket} site={site} gateway={gateway} panel={panel} start={start}"
                );
                return Ok(());
            }
            _ => {}
        }
    }

    let pool = connect_pool(&cfg.database_url).await?;
    migrate(&pool).await?;
    let state = build_state(pool, cfg)?;
    db::bootstrap(&state.pool, &state.cfg, &state.keys).await?;
    let _ingest_tx = spawn_workers(&state);
    if state.cfg.ota_signing_seed_hex.is_none() {
        tracing::warn!("using deterministic DEVELOPMENT OTA signing key; configure OTA_SIGNING_KEY for production");
    }
    tracing::info!(ota_public_key = %state.keys.ota_public_hex, key_id = %state.keys.ota_key_id, "OTA verification key");
    tracing::info!(artifacts = %state.cfg.artifact_dir.display(), public_base_url = %state.cfg.public_base_url, "powerd starting");

    let app = web::router(state.clone());
    let listener = tokio::net::TcpListener::bind(state.cfg.bind)
        .await
        .with_context(|| format!("binding {}", state.cfg.bind))?;
    let addr: SocketAddr = state.cfg.bind;
    tracing::info!(%addr, "powerd listening");

    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}

use std::env;
use std::net::SocketAddr;
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub bind: SocketAddr,
    pub database_url: String,
    pub app_env: String,
    pub master_key: String,
    pub ota_signing_seed_hex: Option<String>,
    pub ota_key_id: String,
    pub artifact_dir: PathBuf,
    pub web_dir: PathBuf,
    pub public_base_url: String,
    pub cookie_secure: bool,
    pub seed_demo: bool,
    pub admin_email: String,
    pub admin_password: String,
    pub admin_name: String,
    pub legacy_site: String,
    pub legacy_gateway: String,
    pub grafana_public_url: String,
    pub grafana_influx_ds_uid: String,
    pub grafana_panel_dashboard_uid: String,
    pub grafana_panel_dashboard_slug: String,
    pub telegram_api_base: String,
}

fn env_or(key: &str, default: &str) -> String {
    env::var(key)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| default.to_string())
}

impl AppConfig {
    pub fn from_env() -> anyhow::Result<Self> {
        let app_env = env_or("APP_ENV", "development");
        let bind: SocketAddr = env_or("BIND_ADDR", "0.0.0.0:8080").parse()?;
        let database_url = env_or(
            "DATABASE_URL",
            "postgres://powerd:powerd@localhost:5432/powerd",
        );
        let public_base_url = env_or("PUBLIC_BASE_URL", "http://localhost:8080")
            .trim_end_matches('/')
            .to_string();
        let seed_hex = env::var("OTA_SIGNING_KEY")
            .ok()
            .filter(|v| !v.trim().is_empty());
        if app_env == "production" && seed_hex.is_none() {
            anyhow::bail!("OTA_SIGNING_KEY is required in production");
        }
        Ok(Self {
            bind,
            database_url,
            app_env: app_env.clone(),
            master_key: env_or("MASTER_KEY", "powerd-development-master-key-change-me"),
            ota_signing_seed_hex: seed_hex,
            ota_key_id: env_or("OTA_KEY_ID", "dev-1"),
            artifact_dir: PathBuf::from(env_or("ARTIFACT_DIR", "./data/artifacts")),
            web_dir: PathBuf::from(env_or("WEB_DIR", "web")),
            public_base_url,
            cookie_secure: env_or(
                "COOKIE_SECURE",
                if app_env == "production" {
                    "true"
                } else {
                    "false"
                },
            ) == "true",
            seed_demo: env_or(
                "SEED_DEMO",
                if app_env == "production" {
                    "false"
                } else {
                    "true"
                },
            ) == "true",
            admin_email: env_or("ADMIN_EMAIL", "admin@juru.local"),
            admin_password: env_or(
                "ADMIN_PASSWORD",
                if app_env == "production" {
                    ""
                } else {
                    "admin12345"
                },
            ),
            admin_name: env_or("ADMIN_NAME", "Administrator"),
            legacy_site: env_or("LEGACY_SITE", "site-1"),
            legacy_gateway: env_or("LEGACY_GATEWAY", "gw-1"),
            grafana_public_url: env_or("GRAFANA_PUBLIC_URL", "http://localhost:3000")
                .trim_end_matches('/')
                .to_string(),
            grafana_influx_ds_uid: env_or("GRAFANA_INFLUX_DS_UID", "afyl7prff3mkgb"),
            grafana_panel_dashboard_uid: env_or("GRAFANA_PANEL_DASHBOARD_UID", "gedungCv3"),
            grafana_panel_dashboard_slug: env_or(
                "GRAFANA_PANEL_DASHBOARD_SLUG",
                "gedung-c-v3-power-monitoring",
            ),
            telegram_api_base: env_or("TELEGRAM_API_BASE", "https://api.telegram.org")
                .trim_end_matches('/')
                .to_string(),
        })
    }

    pub fn is_production(&self) -> bool {
        self.app_env == "production"
    }
}

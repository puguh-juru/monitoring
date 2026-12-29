use crate::config::AppConfig;
use crate::crypto::KeyRing;
use crate::mqtt::MqttManager;
use sqlx::PgPool;
use std::sync::Arc;
use tokio::sync::Notify;

#[derive(Clone)]
pub struct AppState {
    pub pool: PgPool,
    pub cfg: Arc<AppConfig>,
    pub keys: Arc<KeyRing>,
    pub mqtt: MqttManager,
    pub http: reqwest::Client,
    pub outbox_notify: Arc<Notify>,
    pub command_notify: Arc<Notify>,
}

impl AppState {
    pub async fn notify_command_worker(&self) {
        self.command_notify.notify_waiters();
    }
}

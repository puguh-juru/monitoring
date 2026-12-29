use crate::crypto::{random_hex, KeyRing};
use crate::models::MqttProfileRow;
use chrono::{DateTime, Utc};
use power_core::topic::backend_subscriptions;
use rumqttc::{AsyncClient, Event, MqttOptions, Packet, QoS, Transport};
use serde::Serialize;
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, Notify, RwLock};
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct InboundMessage {
    pub topic: String,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct MqttState {
    pub connected: bool,
    pub detail: String,
    pub profile_id: Option<Uuid>,
    pub profile_name: Option<String>,
    pub host: Option<String>,
    pub port: Option<i32>,
    pub tls: bool,
    pub last_error: Option<String>,
    pub last_change: Option<DateTime<Utc>>,
    pub last_message_at: Option<DateTime<Utc>>,
    pub reconnects: u64,
}

#[derive(Clone)]
pub struct MqttManager {
    state: Arc<RwLock<MqttState>>,
    client: Arc<RwLock<Option<AsyncClient>>>,
    reload: Arc<Notify>,
}

impl MqttManager {
    pub fn new() -> Self {
        Self {
            state: Arc::new(RwLock::new(MqttState {
                detail: "Belum terhubung".into(),
                ..Default::default()
            })),
            client: Arc::new(RwLock::new(None)),
            reload: Arc::new(Notify::new()),
        }
    }

    pub async fn snapshot(&self) -> MqttState {
        self.state.read().await.clone()
    }

    pub fn request_reload(&self) {
        self.reload.notify_waiters();
    }

    pub async fn publish(
        &self,
        topic: &str,
        payload: Vec<u8>,
        qos: QoS,
        retain: bool,
    ) -> Result<(), String> {
        let guard = self.client.read().await;
        let Some(client) = guard.as_ref() else {
            return Err("backend MQTT belum terhubung ke broker".into());
        };
        client
            .publish(topic, qos, retain, payload)
            .await
            .map_err(|e| format!("gagal menerbitkan pesan MQTT: {e}"))
    }

    async fn set_state<F: FnOnce(&mut MqttState)>(&self, f: F) {
        let mut st = self.state.write().await;
        f(&mut st);
        st.last_change = Some(Utc::now());
    }
}

impl Default for MqttManager {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone)]
pub struct MqttConnectParams {
    pub client_id: String,
    pub host: String,
    pub port: u16,
    pub tls: bool,
    pub username: Option<String>,
    pub password: Option<String>,
    pub keepalive_secs: u64,
    pub clean_session: bool,
}

impl MqttConnectParams {
    pub fn from_row(row: &MqttProfileRow, password: Option<String>) -> Self {
        let client_id = if row.client_id.trim().is_empty() {
            format!("powerd-backend-{}", &row.id.simple().to_string()[..8])
        } else {
            row.client_id.clone()
        };
        Self {
            client_id,
            host: row.host.clone(),
            port: row.port as u16,
            tls: row.tls,
            username: row.username.clone().filter(|s| !s.is_empty()),
            password,
            keepalive_secs: row.keepalive_secs.clamp(5, 3600) as u64,
            clean_session: row.clean_session,
        }
    }

    pub fn to_options(&self) -> MqttOptions {
        let mut opts = MqttOptions::new(self.client_id.clone(), self.host.clone(), self.port);
        opts.set_keep_alive(Duration::from_secs(self.keepalive_secs));
        opts.set_clean_session(self.clean_session);
        opts.set_max_packet_size(64 * 1024, 64 * 1024);
        if let Some(u) = &self.username {
            opts.set_credentials(u.clone(), self.password.clone().unwrap_or_default());
        }
        if self.tls {
            opts.set_transport(Transport::tls_with_default_config());
        }
        opts
    }
}

/// One-shot connection test with a unique client id so it cannot kick the live session.
pub async fn test_connection(mut params: MqttConnectParams) -> Result<String, String> {
    params.client_id = format!("powerd-test-{}", random_hex(4));
    params.clean_session = true;
    let opts = params.to_options();
    let (_client, mut eventloop) = AsyncClient::new(opts, 16);
    let result = tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            match eventloop.poll().await {
                Ok(Event::Incoming(Packet::ConnAck(_))) => return Ok(()),
                Ok(_) => {}
                Err(e) => return Err(format!("koneksi MQTT gagal: {e}")),
            }
        }
    })
    .await;
    match result {
        Ok(Ok(())) => Ok(format!("Terhubung ke {}:{}", params.host, params.port)),
        Ok(Err(e)) => Err(e),
        Err(_) => Err("waktu koneksi MQTT habis (8 detik)".into()),
    }
}

pub async fn supervisor_loop(
    pool: PgPool,
    keys: Arc<KeyRing>,
    manager: MqttManager,
    inbound_tx: mpsc::Sender<InboundMessage>,
) {
    loop {
        let profile: Option<MqttProfileRow> =
            sqlx::query_as("SELECT * FROM mqtt_profiles WHERE is_active LIMIT 1")
                .fetch_optional(&pool)
                .await
                .ok()
                .flatten();

        let Some(profile) = profile else {
            manager
                .set_state(|s| {
                    s.connected = false;
                    s.detail = "Belum ada profil MQTT aktif".into();
                    s.profile_id = None;
                    s.profile_name = None;
                })
                .await;
            *manager.client.write().await = None;
            tokio::select! {
                _ = manager.reload.notified() => {},
                _ = tokio::time::sleep(Duration::from_secs(5)) => {},
            }
            continue;
        };

        let password = match keys.decrypt_secret(profile.password_enc.as_deref()) {
            Ok(p) => Some(p).filter(|s| !s.is_empty()),
            Err(e) => {
                tracing::error!(error = %e, "cannot decrypt MQTT password");
                manager
                    .set_state(|s| {
                        s.connected = false;
                        s.detail = "Kredensial MQTT tidak dapat didekripsi".into();
                        s.profile_id = Some(profile.id);
                        s.profile_name = Some(profile.name.clone());
                        s.last_error = Some(e.to_string());
                    })
                    .await;
                tokio::select! {
                    _ = manager.reload.notified() => {},
                    _ = tokio::time::sleep(Duration::from_secs(10)) => {},
                }
                continue;
            }
        };

        let params = MqttConnectParams::from_row(&profile, password);
        let host = params.host.clone();
        let port = params.port;
        let tls = params.tls;
        let opts = params.to_options();
        let (client, mut eventloop) = AsyncClient::new(opts, 256);
        *manager.client.write().await = Some(client.clone());
        manager
            .set_state(|s| {
                s.connected = false;
                s.detail = format!("Menghubungkan ke {host}:{port}...");
                s.profile_id = Some(profile.id);
                s.profile_name = Some(profile.name.clone());
                s.host = Some(host.clone());
                s.port = Some(port as i32);
                s.tls = tls;
            })
            .await;

        let mut first_failure = true;
        loop {
            tokio::select! {
                _ = manager.reload.notified() => {
                    tracing::info!("MQTT profile changed; reconnecting with new profile");
                    break;
                }
                event = eventloop.poll() => {
                    match event {
                        Ok(Event::Incoming(Packet::ConnAck(ack))) => {
                            tracing::info!(host = %host, port, ?ack, "backend connected to MQTT broker");
                            manager.set_state(|s| {
                                s.connected = true;
                                s.detail = "Terhubung".into();
                                s.last_error = None;
                            }).await;
                            for topic in backend_subscriptions() {
                                if let Err(e) = client.subscribe(&topic, QoS::AtLeastOnce).await {
                                    tracing::error!(topic = %topic, error = %e, "failed to subscribe");
                                } else {
                                    tracing::info!(topic = %topic, "subscribed");
                                }
                            }
                        }
                        Ok(Event::Incoming(Packet::Publish(p))) => {
                            let msg = InboundMessage { topic: p.topic.clone(), payload: p.payload.to_vec() };
                            manager.set_state(|s| s.last_message_at = Some(Utc::now())).await;
                            if inbound_tx.send(msg).await.is_err() {
                                tracing::error!("ingest channel closed");
                            }
                        }
                        Ok(_) => {}
                        Err(e) => {
                            if std::mem::take(&mut first_failure) {
                                tracing::warn!(host = %host, port, error = %e, "MQTT connection failed; will retry");
                            }
                            manager.set_state(|s| {
                                s.connected = false;
                                s.detail = format!("Terputus dari {host}:{port}; mencoba ulang");
                                s.last_error = Some(e.to_string());
                                s.reconnects += 1;
                            }).await;
                            break;
                        }
                    }
                }
            }
        }
        *manager.client.write().await = None;
        tokio::select! {
            _ = manager.reload.notified() => {},
            _ = tokio::time::sleep(Duration::from_secs(3)) => {},
        }
    }
}

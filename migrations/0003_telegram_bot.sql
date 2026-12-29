-- Telegram bot integration (UI-managed): one singleton config row and a short
-- notification/audit log for alerts and chat requests. The bot token is stored
-- encrypted (AES-256-GCM via KeyRing), never plaintext.

CREATE TABLE IF NOT EXISTS telegram_config (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    enabled BOOLEAN NOT NULL DEFAULT FALSE,
    token_enc TEXT NOT NULL DEFAULT '',
    bot_username TEXT NOT NULL DEFAULT '',
    chat_ids TEXT NOT NULL DEFAULT '',
    notify_outage BOOLEAN NOT NULL DEFAULT TRUE,
    notify_power_failure BOOLEAN NOT NULL DEFAULT TRUE,
    notify_restore BOOLEAN NOT NULL DEFAULT TRUE,
    last_update_id BIGINT NOT NULL DEFAULT 0,
    last_error TEXT,
    last_checked_at TIMESTAMPTZ,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

INSERT INTO telegram_config(id) VALUES (1) ON CONFLICT (id) DO NOTHING;

CREATE TABLE IF NOT EXISTS telegram_events (
    id BIGSERIAL PRIMARY KEY,
    kind TEXT NOT NULL,
    chat_id TEXT NOT NULL DEFAULT '',
    ok BOOLEAN NOT NULL DEFAULT TRUE,
    detail TEXT NOT NULL DEFAULT '',
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS telegram_events_created ON telegram_events(created_at DESC);

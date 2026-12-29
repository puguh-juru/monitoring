-- Power Monitoring Platform — control-plane schema.
-- Time-series data lives in InfluxDB; this database owns inventory, config,
-- OTA orchestration, audit and the durable telemetry outbox.

CREATE TABLE IF NOT EXISTS users (
    id UUID PRIMARY KEY,
    email TEXT NOT NULL UNIQUE,
    name TEXT NOT NULL,
    password_hash TEXT NOT NULL,
    role TEXT NOT NULL CHECK (role IN ('viewer', 'operator', 'admin')),
    is_active BOOLEAN NOT NULL DEFAULT TRUE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS sessions (
    token_hash TEXT PRIMARY KEY,
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    csrf_token TEXT NOT NULL,
    expires_at TIMESTAMPTZ NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    ip TEXT
);

CREATE TABLE IF NOT EXISTS sites (
    id UUID PRIMARY KEY,
    slug TEXT NOT NULL UNIQUE,
    name TEXT NOT NULL,
    timezone TEXT NOT NULL DEFAULT 'Asia/Jakarta',
    capacity_kva DOUBLE PRECISION NOT NULL DEFAULT 100,
    tariff DOUBLE PRECISION NOT NULL DEFAULT 1444.7,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS gateway_pairs (
    id UUID PRIMARY KEY,
    site_id UUID NOT NULL REFERENCES sites(id) ON DELETE RESTRICT,
    slug TEXT NOT NULL,
    name TEXT NOT NULL,
    legacy_source BOOLEAN NOT NULL DEFAULT FALSE,
    notes TEXT NOT NULL DEFAULT '',
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (site_id, slug)
);

CREATE TABLE IF NOT EXISTS gateways (
    id UUID PRIMARY KEY,
    pair_id UUID NOT NULL REFERENCES gateway_pairs(id) ON DELETE CASCADE,
    role TEXT NOT NULL CHECK (role IN ('uplink', 'radio')),
    name TEXT NOT NULL,
    hardware_model TEXT NOT NULL DEFAULT 'esp32',
    hardware_revision TEXT NOT NULL DEFAULT '',
    mac TEXT,
    firmware_version TEXT NOT NULL DEFAULT '',
    version_code BIGINT NOT NULL DEFAULT 0,
    config_revision INTEGER NOT NULL DEFAULT 0,
    last_seen_at TIMESTAMPTZ,
    online BOOLEAN NOT NULL DEFAULT FALSE,
    state JSONB NOT NULL DEFAULT '{}'::jsonb,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (pair_id, role)
);

CREATE TABLE IF NOT EXISTS nodes (
    id UUID PRIMARY KEY,
    pair_id UUID NOT NULL REFERENCES gateway_pairs(id) ON DELETE CASCADE,
    kind TEXT NOT NULL CHECK (kind IN ('node-panel', 'node-alert')),
    node_id TEXT NOT NULL,
    name TEXT NOT NULL,
    mac TEXT,
    hardware_model TEXT NOT NULL DEFAULT 'esp32',
    hardware_revision TEXT NOT NULL DEFAULT '',
    firmware_version TEXT NOT NULL DEFAULT '',
    version_code BIGINT NOT NULL DEFAULT 0,
    config_revision INTEGER NOT NULL DEFAULT 0,
    last_seen_at TIMESTAMPTZ,
    online BOOLEAN NOT NULL DEFAULT FALSE,
    battery_percent DOUBLE PRECISION,
    state JSONB NOT NULL DEFAULT '{}'::jsonb,
    archived_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (pair_id, node_id)
);
CREATE UNIQUE INDEX IF NOT EXISTS nodes_pair_mac_unique ON nodes(pair_id, lower(mac)) WHERE mac IS NOT NULL;

CREATE TABLE IF NOT EXISTS mqtt_profiles (
    id UUID PRIMARY KEY,
    name TEXT NOT NULL,
    host TEXT NOT NULL,
    port INTEGER NOT NULL CHECK (port BETWEEN 1 AND 65535),
    tls BOOLEAN NOT NULL DEFAULT FALSE,
    client_id TEXT NOT NULL DEFAULT '',
    username TEXT,
    password_enc TEXT,
    keepalive_secs INTEGER NOT NULL DEFAULT 60,
    clean_session BOOLEAN NOT NULL DEFAULT FALSE,
    legacy_topics BOOLEAN NOT NULL DEFAULT TRUE,
    is_active BOOLEAN NOT NULL DEFAULT FALSE,
    created_by UUID REFERENCES users(id),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX IF NOT EXISTS mqtt_profiles_one_active ON mqtt_profiles(is_active) WHERE is_active;

CREATE TABLE IF NOT EXISTS influx_profiles (
    id UUID PRIMARY KEY,
    name TEXT NOT NULL,
    url TEXT NOT NULL,
    org TEXT NOT NULL,
    token_enc TEXT NOT NULL,
    bucket TEXT NOT NULL,
    timeout_ms INTEGER NOT NULL DEFAULT 10000,
    batch_size INTEGER NOT NULL DEFAULT 200,
    is_active BOOLEAN NOT NULL DEFAULT FALSE,
    created_by UUID REFERENCES users(id),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX IF NOT EXISTS influx_profiles_one_active ON influx_profiles(is_active) WHERE is_active;
CREATE UNIQUE INDEX IF NOT EXISTS influx_profiles_active_bucket ON influx_profiles(url, org, bucket) WHERE is_active;

CREATE TABLE IF NOT EXISTS telemetry_outbox (
    id BIGSERIAL PRIMARY KEY,
    profile_id UUID NOT NULL REFERENCES influx_profiles(id) ON DELETE RESTRICT,
    kind TEXT NOT NULL CHECK (kind IN ('telemetry', 'alert')),
    measurement TEXT NOT NULL,
    line TEXT NOT NULL,
    occurred_at TIMESTAMPTZ NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    next_attempt_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_error TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS telemetry_outbox_due ON telemetry_outbox(next_attempt_at, id);
CREATE INDEX IF NOT EXISTS telemetry_outbox_profile ON telemetry_outbox(profile_id, id);

CREATE TABLE IF NOT EXISTS device_configs (
    id UUID PRIMARY KEY,
    pair_id UUID NOT NULL REFERENCES gateway_pairs(id) ON DELETE CASCADE,
    target_kind TEXT NOT NULL CHECK (target_kind IN ('gateway-uplink', 'gateway-radio', 'node-panel', 'node-alert')),
    target_id UUID NOT NULL,
    target_name TEXT NOT NULL DEFAULT '',
    revision INTEGER NOT NULL,
    config JSONB NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'delivered', 'applied', 'rejected', 'rolled_back', 'expired')),
    nonce TEXT NOT NULL,
    note TEXT NOT NULL DEFAULT '',
    status_reason TEXT,
    last_dispatched_at TIMESTAMPTZ,
    created_by UUID REFERENCES users(id),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    finished_at TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS device_configs_open ON device_configs(status) WHERE status IN ('pending', 'delivered');

CREATE TABLE IF NOT EXISTS firmware_artifacts (
    id UUID PRIMARY KEY,
    kind TEXT NOT NULL CHECK (kind IN ('gateway-uplink', 'gateway-radio', 'node-panel', 'node-alert')),
    version TEXT NOT NULL,
    version_code BIGINT NOT NULL CHECK (version_code > 0),
    hardware_model TEXT NOT NULL,
    hardware_revision TEXT,
    anti_rollback BIGINT NOT NULL CHECK (anti_rollback >= 0),
    filename TEXT NOT NULL,
    size_bytes BIGINT NOT NULL,
    sha256 TEXT NOT NULL,
    manifest JSONB NOT NULL,
    signature TEXT NOT NULL,
    public_key TEXT NOT NULL,
    key_id TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'draft' CHECK (status IN ('draft', 'released', 'deprecated', 'revoked')),
    release_notes TEXT NOT NULL DEFAULT '',
    embedded_version TEXT,
    embedded_project TEXT,
    uploaded_by UUID REFERENCES users(id),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    released_at TIMESTAMPTZ
);

CREATE TABLE IF NOT EXISTS ota_deployments (
    id UUID PRIMARY KEY,
    artifact_id UUID NOT NULL REFERENCES firmware_artifacts(id) ON DELETE RESTRICT,
    name TEXT NOT NULL,
    max_attempts INTEGER NOT NULL DEFAULT 3 CHECK (max_attempts BETWEEN 1 AND 10),
    failure_threshold INTEGER NOT NULL DEFAULT 1 CHECK (failure_threshold BETWEEN 1 AND 100),
    status TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'paused', 'completed', 'canceled')),
    created_by UUID REFERENCES users(id),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS ota_jobs (
    id UUID PRIMARY KEY,
    deployment_id UUID NOT NULL REFERENCES ota_deployments(id) ON DELETE CASCADE,
    artifact_id UUID NOT NULL REFERENCES firmware_artifacts(id) ON DELETE RESTRICT,
    pair_id UUID NOT NULL REFERENCES gateway_pairs(id) ON DELETE CASCADE,
    target_kind TEXT NOT NULL CHECK (target_kind IN ('gateway-uplink', 'gateway-radio', 'node-panel', 'node-alert')),
    target_id UUID NOT NULL,
    target_name TEXT NOT NULL DEFAULT '',
    state TEXT NOT NULL DEFAULT 'queued',
    progress INTEGER NOT NULL DEFAULT 0 CHECK (progress BETWEEN 0 AND 100),
    bytes_done BIGINT NOT NULL DEFAULT 0,
    bytes_total BIGINT NOT NULL DEFAULT 0,
    attempt INTEGER NOT NULL DEFAULT 1,
    error_code TEXT,
    details JSONB NOT NULL DEFAULT '{}'::jsonb,
    last_dispatched_at TIMESTAMPTZ,
    created_by UUID REFERENCES users(id),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    finished_at TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS ota_jobs_state ON ota_jobs(state);
CREATE INDEX IF NOT EXISTS ota_jobs_pair ON ota_jobs(pair_id);

CREATE TABLE IF NOT EXISTS ota_job_events (
    id BIGSERIAL PRIMARY KEY,
    job_id UUID NOT NULL REFERENCES ota_jobs(id) ON DELETE CASCADE,
    state TEXT NOT NULL,
    message TEXT NOT NULL DEFAULT '',
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS audit_log (
    id BIGSERIAL PRIMARY KEY,
    actor_user_id UUID,
    actor_email TEXT NOT NULL DEFAULT 'system',
    action TEXT NOT NULL,
    entity_type TEXT NOT NULL DEFAULT '',
    entity_id TEXT NOT NULL DEFAULT '',
    detail JSONB NOT NULL DEFAULT '{}'::jsonb,
    ip TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS audit_log_created ON audit_log(created_at DESC);

CREATE TABLE IF NOT EXISTS dead_letters (
    id BIGSERIAL PRIMARY KEY,
    topic TEXT NOT NULL,
    payload TEXT NOT NULL,
    reason TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS reports (
    id UUID PRIMARY KEY,
    week_start DATE NOT NULL,
    filename TEXT NOT NULL,
    created_by UUID REFERENCES users(id),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS settings (
    key TEXT PRIMARY KEY,
    value JSONB NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

# AGENTS.md — single entrypoint for Power Monitoring

> **Read this file first. Read nothing else until the Task Router points you to it.**
> Last verified: 2026-12-28. Validate the map after any code change:
> `python3 scripts/check_agent_map.py` (also run in `make check` / CI).
> Product spec: `prd.md` (copy of the approved PRD). Legacy Python/firmware tree
> lives outside this directory and must not be modified by this project.

## Start Here

**What this is:** a Rust backend (`powerd`) + server-rendered UI + ESP32 firmware
v2 + gateway-pair simulator for 3-phase power monitoring and outage alerts. It
replaces the legacy Python MQTT→InfluxDB worker while keeping the existing
Grafana measurement/field contract (`panel_data`, `alert_data`).

**Five-line architecture**

1. ESP32 nodes → ESP-NOW → Gateway 1 (radio) → framed UART2 → Gateway 2 (uplink).
2. Gateway 2 → MQTT (`pm/<site>/<gw>/...`, plus legacy literal topics) → `powerd`.
3. `powerd` maps payloads in `power-core` and writes through a Postgres-backed
   outbox to InfluxDB v2 (rows pinned to the profile revision they were accepted for).
4. PostgreSQL owns inventory, immutable connection/config profiles, config
   assignments, signed OTA artifacts/jobs, audit and reports; the browser UI
   manages all of it with session auth + CSRF + RBAC.
5. OTA/config commands are small MQTT messages; artifacts are fetched over
   HTTP(S) with a short-lived HMAC URL and verified with Ed25519 + SHA-256 on
   the device; Gateway 2 relays to Gateway 1 over UART and Gateway 1 relays to
   nodes over ESP-NOW.

**Current release state (be honest in reports)**

- Rust workspace + UI + compose test stack + simulator + all four firmware envs
  build. Verified in the local Docker stack: legacy + canonical ingest → Influx →
  Grafana; durable outbox across Influx stop/start; Influx bucket create/revision/
  switch (immediate + after-drain pending switch); MQTT test/reject/activate;
  gateway config ACK + simulated LKG rollback; config/node flows; OTA upload →
  release → deploy → healthy on Gateway 2, Gateway 1, panel node, alert node in
  the simulator; wrong-chip upload rejection; weekly XLSX generation/download.
- Compiled firmware images pass the backend image validator (embedded version
  `2.0.0`, projects `gateway-uplink`/`gateway-radio`/`node-panel`/`node-alert`).
  C Ed25519 verification was checked against a Rust-signed canonical manifest.
- Multi-panel (11 panels): backend dual-writes tagged `panel_data_v2` + legacy
  `panel_data`, seeds 11 demo panels, simulator publishes 11 unique panel
  identities, inventory exposes `panel_id`/capacity/tariff + Grafana links,
  weekly reports are per panel, and the UI-managed `gedungCv3` dashboard was
  migrated to `panel_data_v2` with `site`+`panel` filters (61 queries; 47
  non-load formulas byte-identical to backup, while 14 load/power queries were
  rescaled 1/10 and Peak Demand's unit was corrected to MW so load readings
  match the 33 kVA panel, e.g. ~29 kW / ~89%)
  plus UI-managed fleet dashboard `gedungcv3-fleet` (same kW/kVA scale).
  Dedicated UI-managed dashboards `gedungCv3-panel-02` … `gedungCv3-panel-11`
  (one per remaining panel) clone the same 61 queries with default
  `panel=PANEL-NN`; backend Grafana links route `PANEL-02..11` to those
  dashboards.
- Telegram bot (UI-managed `Konfigurasi → Bot Telegram`): encrypted token,
  chat-ID allowlist, `getMe`/test message; background long-polling worker
  delivers node-alert outage/restore alerts from `alert_data`, panel
  lampu-mati/power-failure alerts when voltage data is missing, all phases
  `< 5 V`, or telemetry times out (restore includes outage duration), and answers
  read-only chat commands `/status`, `/panels`, `/data`/`/panel PANEL-05`
  (engineering data: L-N/L-L voltage, phase/neutral current, total/per-phase
  power, PF, frequency, load %, no tariff/cost), `/alerts`, `/id`, `/help`.
  Real token connection was verified via UI; alerts/commands were E2E-tested
  against a local mock Telegram Bot API (no recipient chat ID was supplied),
  with duplicate-alert suppression, outage duration, telemetry-timeout path and
  no plaintext token in DB/UI/audit.
- Monitoring page now mirrors the Grafana `gedungCv3` sections for the selected
  panel/bucket/range (6h/24h/2d/7d): Summary stat cards, Power Quality charts
  (L-N/L-L voltage, frequency, neutral current, THD, unbalance), Load charts
  (total/per-phase power, load vs capacity, phase current, PF, hourly peak),
  Energy & load-profile cards/charts including 24-hour bars and daily summary
  table, using the same corrected `/100` power scaling; page also links to the
  selected panel's dedicated Grafana dashboard.
- **Not verified on physical hardware.** No HIL flashing, real OTA rollback,
  battery endurance, RF range/throughput or Secure Boot/flash encryption has been
  executed here. OTA is "ready for HIL", not "field proven". See
  `firmware/README.md` for the HIL checklist.

**Safety rules (do not violate)**

- Never commit `.env`, real tokens/passwords, private keys, or production broker
  credentials. `deploy/compose.test.yaml` credentials are dev/test only.
- Do **not** rename Influx measurement names or fields consumed by Grafana
  (`panel_data`, `alert_data`, see `docs`/`influx.rs`); add fields, never break
  legacy ones. Legacy payload fixtures live in `power-core/src/influx.rs` tests.
- Secrets at rest: connection profiles, `mqtt_password`/`wifi_password` in
  config assignments, and the Telegram bot token are AES-256-GCM encrypted
  (`crypto.rs`, `configs::seal_config`, `telegram.rs`). UI/API/audit/logs must
  never return plaintext secrets; never commit a real bot token, and redact
  tokens from Telegram API errors. Chat data commands are read-only and limited
  to configured `telegram_config.chat_ids` (only `/id` works for any chat).
- Local-only device settings (rejected by backend + firmware): ESP-NOW channel,
  UART baud, node ID/MAC/gateway MAC, Ethernet mode/static IP, WiFi credentials.
  Do not "just allow" them remotely; they can strand devices.
- Never interrupt an in-progress OTA flash. Cancel only `queued`/`offered` jobs.
  Rollback is automatic from the previous slot + trial-boot confirmation.
- Alert priority is non-negotiable: no OTA/config work may delay an outage alert;
  alert-node OTA yields on power events and is gated by battery/awake window.
- Production TLS: MQTT/TLS and HTTPS require a provisioned `root_ca`; never bake
  `-DPM_INSECURE_TLS` into production. `OTA_SIGNING_KEY` is required in production;
  the default `07…07` key is development-only and matches the firmware dev key.
- Editing `web/templates/*` or `web/static/*` requires rebuilding the Docker image
  (templates are compiled into `powerd`; static files are copied at image build).
- The parent git repo has legacy files untracked vs `HEAD`; do not run
  `git reset --hard`, `git clean`, or move/delete the legacy directories.
- Migrations are forward-only once released: add `migrations/000N_*.sql`; do not
  edit `0001_init.sql` after a deployment except during pre-release bring-up.
  Schema changes require recreating the test stack volume (`down -v`).

## Commands

Run from the project root unless noted. PlatformIO is not on PATH by default here:
`PIO=/tmp/opencode/pioenv/bin/pio` (any PlatformIO Core 6.x works).

| Goal | Command |
|---|---|
| Build/check workspace | `cargo check --workspace` |
| Unit tests (51) | `cargo test --workspace` |
| Format | `cargo fmt --all -- --check` (apply: `cargo fmt --all`) |
| Lint | `cargo clippy --workspace --all-targets -- -D warnings` (install component if missing) |
| Host protocol test | `g++ -std=c++17 -I firmware/shared/include firmware/test/test_protocol.cpp -o /tmp/proto_test && /tmp/proto_test` |
| Agent map check | `python3 scripts/check_agent_map.py` |
| Everything fast | `make check` |
| Start test stack | `docker compose -f deploy/compose.test.yaml up -d --build` |
| Rebuild backend image | `docker compose -f deploy/compose.test.yaml build powerd && docker compose -f deploy/compose.test.yaml up -d --no-deps powerd sim-gateway` |
| Stack status/logs | `docker compose -f deploy/compose.test.yaml ps` / `logs -f powerd` |
| Smoke test (running stack) | `bash scripts/stack_smoke.sh` |
| Reset test stack + volumes | `docker compose -f deploy/compose.test.yaml down -v` |
| Build all firmware | `cd firmware && $PIO run` (or `make firmware`) |
| Build one firmware | `cd firmware && $PIO run -e gateway-radio` |
| Flash firmware (USB) | `cd firmware && $PIO run -e <env> -t upload --upload-port /dev/ttyUSB0` |
| Generate mock ESP image | `cargo run -q -p powerd -- mock-image 0 2.1.0-sim project-name out.bin 8192` |
| Run backend natively | `WEB_DIR=web DATABASE_URL=postgres://powerd:powerd-dev-password@localhost:15432/powerd cargo run -p powerd` |
| Production compose config check | `cp .env.example .env` (fill placeholders) then `docker compose config` |

**Test stack endpoints/credentials (DEV ONLY):** UI http://127.0.0.1:8080 (`admin@juru.local` / `admin12345`), Grafana http://127.0.0.1:3000 (`admin` / `admin-dev-password`), InfluxDB http://127.0.0.1:8086 (org `powermeter-org`, bucket `powermeter-bucket`, token `powerd-dev-token-super-secret`, admin `admin` / `admin-dev-password`), PostgreSQL `localhost:15432` (`powerd` / `powerd-dev-password`), MQTT `localhost:1883` (`powerd` / `powerd-pass-dev`, simulator `sim-gateway` / `gateway-pass-dev`).

## Task Router

| If you need to change… | Read these first (then only what they link) |
|---|---|
| Legacy payload → Influx fields / timestamps / new telemetry field | `crates/power-core/src/influx.rs`, `crates/powerd/src/ingest.rs`, `crates/power-core/src/topic.rs`, fixture tests in `influx.rs` |
| Outbox retries, Influx profiles, buckets, probe, Flux query/CSV, pending switch | `crates/powerd/src/influx.rs`, `crates/powerd/src/web/actions.rs` (`post_influx_*`, `post_bucket_create`), `web/templates/settings_influx.html` |
| MQTT connection lifecycle, test/activate, subscriptions, ACLs | `crates/powerd/src/mqtt.rs`, `deploy/mosquitto/acl_file`, `crates/powerd/src/web/actions.rs` (`post_mqtt_*`) |
| Device config schema, local-only rules, config UI form | `crates/power-core/src/config.rs`, `crates/powerd/src/web/forms.rs`, `crates/powerd/src/configs.rs`, `web/templates/entity_detail.html` |
| Config dispatch/ACK/rollback, device encryption of passwords | `crates/powerd/src/configs.rs`, `crates/powerd/src/ingest.rs` (`handle_config_ack`), `firmware/gateway-uplink/src/main.cpp` (`handleConfigCommand`, `checkConfigTrial`), `firmware/gateway-radio/src/main.cpp` (`handleConfigFrame`, `handleNodeConfig`) |
| OTA manifest/signing/image validation/state machine | `crates/power-core/src/ota.rs`, `crates/powerd/src/ota.rs`, `firmware/shared/include/ota_verify.hpp`, `protocol/README.md` |
| OTA UI/upload/release/deploy/jobs/download API | `crates/powerd/src/ota.rs`, `crates/powerd/src/web/actions.rs` (`post_firmware_upload`, `post_deploy`, `post_artifact_*`), `crates/powerd/src/web/api.rs`, `web/templates/firmware.html`, `ota_detail.html` |
| Serial framing or relay semantics | `crates/power-core/src/protocol.rs`, `firmware/shared/include/protocol.hpp`, `protocol/serial-v2.md`, `firmware/gateway-uplink/src/main.cpp`, `firmware/gateway-radio/src/main.cpp` |
| ESP-NOW OTA/config packet format or node receiver | `firmware/shared/include/espnow_ota.hpp`, `firmware/shared/include/node_ota.hpp`, `protocol/espnow-ota.md`, `firmware/node-panel/src/main.cpp`, `firmware/node-alert/src/main.cpp` |
| Alert-node priority/battery/wake behavior | `firmware/node-alert/src/main.cpp`, `firmware/shared/include/node_ota.hpp` (`abortForPreemption`), `crates/powerd/src/ingest.rs` (`handle_alert`, `handle_event`), `crates/power-core/src/ota.rs` (`alert_node_accepts_ota`) |
| Telegram bot alerts/chat commands | `crates/powerd/src/telegram.rs`, `migrations/0003_telegram_bot.sql`, `crates/powerd/src/ingest.rs` (`handle_alert`, `handle_telemetry`), `crates/powerd/src/web/actions.rs` (`post_telegram_*`), `web/templates/settings_telegram.html` |
| UI layout, brand tokens, templates, charts | `web/templates/base.html`, `web/static/style.css`, `crates/powerd/src/web/pages.rs`, `web/chart.rs`, `web/views.rs`, `web/forms.rs` |
| Auth, sessions, CSRF, RBAC, user creation | `crates/powerd/src/auth.rs`, `crates/powerd/src/web/mod.rs` (`login_submit`, `logout`), `crates/powerd/src/web/actions.rs` (`post_user_create`), `crates/powerd/src/crypto.rs` |
| Database schema/migrations/bootstrap | `migrations/0001_init.sql`, `crates/powerd/src/db.rs`, `crates/powerd/src/models.rs` |
| Weekly XLSX report | `crates/powerd/src/reports.rs`, `web/templates/reports.html`, `crates/powerd/src/web/actions.rs` (`post_report_generate`, `get_report_download`) |
| Simulator behavior/scenarios | `crates/sim-gateway/src/main.rs`, `deploy/compose.test.yaml` (`sim-gateway`) |
| Docker/test stack/Grafana provisioning | `Dockerfile`, `compose.yaml`, `deploy/compose.test.yaml`, `deploy/grafana/convert_v2_to_legacy.py`, `deploy/grafana/dashboards/monitoring-panel-alert.json` |
| Firmware build, partitions, app descriptor, OTA key pin | `firmware/platformio.ini`, `firmware/partitions_ota.csv`, `firmware/shared/include/app_desc.hpp`, `firmware/README.md` |
| Legacy data fixtures/expected shapes | `crates/power-core/src/influx.rs` tests, `protocol/README.md` |

## Capability Map

Structured `capability → requirements → files → symbols → runbooks`. This is the
single source for code navigation; optional tool-specific skills must only point
at anchors in this file. **Any PR adding/renaming/removing a mapped file,
function, route, topic, or state must update this block in the same PR.** CI runs
`scripts/check_agent_map.py`, which verifies paths, symbols, requirement IDs,
anchors, and 100% coverage of first-party source files.

<!-- AGENT_MAP_START -->
```yaml
capabilities:
  - id: CAP-INGEST-MAP
    title: Legacy and canonical payload mapping / topic grammar / ingestion
    summary: Maps panel and alert payloads to Influx line protocol, parses MQTT topics, validates messages, writes outbox rows, and updates presence for telemetry/alerts.
    requirements: [FR-ING-01, FR-ING-02, FR-ING-03, FR-ING-05, NFR-08]
    files:
      - crates/power-core/src/lib.rs
      - crates/power-core/src/influx.rs
      - crates/power-core/src/topic.rs
      - crates/powerd/src/ingest.rs
      - migrations/0001_init.sql
      - migrations/0002_panel_multipanel.sql
    symbols: [map_panel_payload, map_panel_v2_payload, map_alert_payload, resolve_point_time, parse_topic, backend_subscriptions, handle_inbound, handle_telemetry, handle_alert, enqueue_point, presence_loop, panel_dual_write_enabled]
    runbooks: ["#runbook-verify"]
  - id: CAP-CONFIG-SCHEMA
    title: Remote device config schema, validation, local-only guards and editor fields
    summary: Defines safe per-device-kind fields, ranges, rejected local-only keys, form generation/parsing, and merges patches onto the last applied config.
    requirements: [FR-GCFG-01, FR-GCFG-02, FR-GCFG-03, FR-GCFG-04]
    files:
      - crates/power-core/src/config.rs
      - crates/powerd/src/web/forms.rs
      - crates/powerd/src/web/pages.rs
      - web/templates/entity_detail.html
    symbols: [validate_device_config, local_only_reason, merge_config, config_fields, parse_config_form, config_defaults, latest_plain_config, get_gateway_detail, get_node_detail]
  - id: CAP-CONFIG-DISPATCH
    title: Configuration assignment, secret sealing, dispatch, ACK, rollback, expiry
    summary: Creates immutable assignments, seals secret fields, publishes cmd/config, dispatches periodically, handles ACK/rollback and expires stale assignments after 24h.
    requirements: [FR-GCFG-05, FR-GCFG-06, FR-GCFG-07, FR-CONN-08]
    files:
      - crates/powerd/src/configs.rs
      - crates/powerd/src/ingest.rs
      - crates/powerd/src/web/actions.rs
      - web/templates/entity_detail.html
    symbols: [create_assignment, dispatch_assignment, apply_ack, seal_config, open_config, redact_config, post_gateway_config, post_node_config, expire_stale_assignments]
  - id: CAP-INFLUX-PROFILES
    title: InfluxDB profiles, buckets, durable outbox, writer, reads and safe switching
    summary: Probes Influx, lists/creates buckets with retention, writes outbox batches pinned to profile revisions, retries with backoff, applies pending switch after drain, serves chart queries and CSV parsing.
    requirements: [FR-ING-04, FR-ING-06, FR-CONN-03, FR-CONN-04, FR-CONN-05, FR-CONN-06, NFR-01]
    files:
      - crates/powerd/src/influx.rs
      - crates/powerd/src/web/actions.rs
      - crates/powerd/src/web/pages.rs
      - web/templates/settings_influx.html
      - web/templates/monitoring.html
    symbols: [probe, create_bucket, flush_outbox_once, apply_pending_switch, writer_loop, post_influx_create, post_influx_activate, post_bucket_create, activate_influx_now, post_panel_dual_write, get_settings_influx, get_monitoring, query_recent_panel, query_latest_panel, query_monitoring_series, query_monitoring_energy, query_monitoring_power_status, backfill_panel_v2, parse_flux_csv, query_flux]
  - id: CAP-MQTT-PROFILES
    title: MQTT profiles, connection test/activation, subscriber supervisor, publish handle
    summary: Builds MQTT options (plain/TLS), tests profiles with an ephemeral client, reloads the active profile without restart, subscribes canonical+legacy topics, dispatches inbound messages, publishes commands.
    requirements: [FR-CONN-01, FR-CONN-02, FR-CONN-06, FR-CONN-07, FR-CONN-08]
    files:
      - crates/powerd/src/mqtt.rs
      - crates/powerd/src/web/actions.rs
      - crates/powerd/src/web/pages.rs
      - web/templates/settings_mqtt.html
    symbols: [MqttManager, supervisor_loop, test_connection, MqttConnectParams, post_mqtt_create, post_mqtt_test, post_mqtt_activate, get_settings_mqtt]
  - id: CAP-OTA-DOMAIN
    title: OTA manifest, Ed25519 signing/verification, ESP image validation, state machine, wire framing
    summary: Pure OTA domain shared by backend and simulator, plus mirror C++ headers for manifest verification, framed serial protocol and ESP-NOW OTA packets.
    requirements: [FR-OTA-01, FR-OTA-02, FR-OTA-03, FR-OTA-04, FR-OTA-06]
    files:
      - crates/power-core/src/ota.rs
      - crates/power-core/src/protocol.rs
      - firmware/shared/include/ota_verify.hpp
      - firmware/shared/include/espnow_ota.hpp
      - firmware/shared/include/protocol.hpp
    symbols: [OtaManifest, validate_esp_image, mock_esp_image, can_transition, alert_node_accepts_ota, StreamDecoder, encodeFrame, cobs_encode, crc32, verifyManifest, canonicalManifest, ed25519_sign_open, buildEspNowOta, parseEspNowOta]
  - id: CAP-OTA-ORCH
    title: Artifact upload/signing/release/revoke, deployments, job state machine, dispatch, downloads
    summary: Validates ESP images, signs/stores artifacts, creates deployments/jobs, dispatches MQTT commands with target MAC/node id, applies progress and retry/deferral/rollback transitions, gates rollout on failure threshold, serves short-lived download URLs.
    requirements: [FR-OTA-01, FR-OTA-05, FR-OTA-06, FR-OTA-07, FR-OTA-08, FR-OTA-09, FR-OTA-10]
    files:
      - crates/powerd/src/ota.rs
      - crates/powerd/src/web/actions.rs
      - crates/powerd/src/web/api.rs
      - crates/powerd/src/web/pages.rs
      - web/templates/firmware.html
      - web/templates/ota_detail.html
    symbols: [store_artifact, set_artifact_status, create_deployment, dispatch_job, apply_progress, cancel_job, retry_job, artifact_download_url, artifact_download, post_firmware_upload, post_deploy, post_artifact_release, post_artifact_revoke, get_firmware, get_ota_detail]
    runbooks: ["#runbook-firmware"]
  - id: CAP-AUTH
    title: Sessions, RBAC, CSRF, secret encryption, download tokens, local users
    summary: Local login/logout with hashed session tokens and CSRF, Argon2id passwords, AES-256-GCM secret storage, Ed25519 keyring, HMAC download URLs, role checks, user creation.
    requirements: [FR-AUTH, NFR-04]
    files:
      - crates/powerd/src/auth.rs
      - crates/powerd/src/crypto.rs
      - crates/powerd/src/web/mod.rs
      - crates/powerd/src/web/actions.rs
      - web/templates/login.html
      - web/templates/users.html
    symbols: [session_user, require_page, require_api, require_role, verify_csrf, KeyRing, encrypt_secret, decrypt_secret, download_token, hash_password, login_submit, logout, post_user_create]
  - id: CAP-API-ERRORS
    title: JSON API, health/readiness, shared error responses and wire/DB models
    summary: Session-authenticated read API endpoints, liveness/readiness, AppError HTML/JSON responses and sqlx/wire structs shared across modules.
    requirements: [FR-CONN-08, NFR-05]
    files:
      - crates/powerd/src/error.rs
      - crates/powerd/src/web/api.rs
      - crates/powerd/src/models.rs
    symbols: [AppError, health, ready, me, gateway, gateways, nodes, ota_jobs, ota_job, OtaJobRow, ConfigAckMessage, StatusMessage]
  - id: CAP-BOOTSTRAP-DB
    title: Process startup, migrations, bootstrap, workers, config and shared state
    summary: Loads env config, connects/migrates Postgres, bootstraps admin and first profiles, spawns writer/MQTT/ingest/dispatch/presence/report workers, hosts server.
    requirements: [FR-CONN-07, NFR-06, NFR-07]
    files:
      - crates/powerd/src/db.rs
      - crates/powerd/src/config.rs
      - crates/powerd/src/state.rs
      - crates/powerd/src/lib.rs
      - crates/powerd/src/main.rs
      - migrations/0001_init.sql
      - Cargo.toml
      - crates/powerd/Cargo.toml
      - crates/power-core/Cargo.toml
    symbols: [bootstrap, seed_demo_inventory, audit, resolve_legacy_pair, resolve_pair_by_slugs, connect_pool, migrate, build_state, spawn_workers, AppConfig, AppState, mock-image]
  - id: CAP-REPORTS
    title: Weekly WIB report (Flux collection + XLSX) and scheduled/manual generation
    summary: Queries hourly aggregates and outage status from active bucket, computes daily metrics/outage events/availability in WIB, writes styled XLSX, stores metadata and serves download.
    requirements: [FR-REP]
    files:
      - crates/powerd/src/reports.rs
      - crates/powerd/src/web/actions.rs
      - crates/powerd/src/web/pages.rs
      - web/templates/reports.html
    symbols: [collect_report, generate_weekly_report, previous_week_start, outage_events, week_date_range, post_report_generate, get_report_download, get_reports]
  - id: CAP-UI-OPS
    title: Branded server-rendered UI for overview, monitoring, inventory, entity config and OTA views
    summary: Shared Askama base/sidebar, JURU-reference brand tokens, overview topology, SVG charts, gateway/node lists and details, config editor, OTA list/detail, static CSS/JS.
    requirements: [FR-UI, FR-INV-02, FR-INV-03, FR-INV-04, FR-ING-06]
    files:
      - crates/powerd/src/web/pages.rs
      - crates/powerd/src/web/views.rs
      - crates/powerd/src/web/chart.rs
      - crates/powerd/src/web/monitoring.rs
      - crates/powerd/src/web/common.rs
      - web/templates/base.html
      - web/templates/overview.html
      - web/templates/monitoring.html
      - web/templates/gateways.html
      - web/templates/nodes.html
      - web/templates/entity_detail.html
      - web/templates/ota_list.html
      - web/templates/ota_detail.html
      - web/static/style.css
      - web/static/app.js
      - crates/powerd/askama.toml
    symbols: [get_overview, get_gateways, get_nodes, get_ota_list, get_monitoring, load_topology, build_chart, build_bar_chart, build_monitoring, MonitoringDashboard, UserView, render, fmt_wib, job_view, config_view, artifact_view, "--navy-900"]
  - id: CAP-UI-SETTINGS
    title: UI templates for settings, firmware, reports, audit, users and login
    summary: Askama templates for MQTT/Influx forms, firmware upload/deploy, reports, audit log, user management and login.
    requirements: [FR-UI, FR-CONN-01, FR-CONN-03, FR-OTA-05, FR-REP]
    files:
      - web/templates/settings_mqtt.html
      - web/templates/settings_influx.html
      - web/templates/firmware.html
      - web/templates/reports.html
      - web/templates/audit.html
      - web/templates/users.html
      - web/templates/login.html
    symbols: ["Koneksi MQTT", "Uji koneksi", "Unggah firmware", "Buat deployment OTA", "Laporan mingguan", "Tambah pengguna", "Masuk aman"]
  - id: CAP-UI-ROUTER
    title: Router, login/logout handlers, OTA cancel/retry actions
    summary: Maps all page/API routes, handles cookie sessions and CSRF, login page/submit, logout invalidation, 404 page and operator OTA cancel/retry.
    requirements: [FR-UI, FR-AUTH, FR-INV-05]
    files:
      - crates/powerd/src/web/mod.rs
      - crates/powerd/src/web/actions.rs
    symbols: [router, login_page, login_submit, logout, not_found, post_ota_cancel, post_ota_retry]
  - id: CAP-FIRMWARE-BUILD
    title: PlatformIO build, OTA partition layout, real app descriptor, vendored Ed25519, host protocol test
    summary: Builds four ESP32 Arduino envs with OTA layout, overrides SDK app descriptor with real version/project, vendors ed25519-donna verify build, and tests framing on host.
    requirements: [FR-OTA-02, NFR-07, NFR-10]
    files:
      - firmware/platformio.ini
      - firmware/partitions_ota.csv
      - firmware/shared/include/app_desc.hpp
      - firmware/test/test_protocol.cpp
      - firmware/test/test_ed25519_vector.c
      - firmware/lib/ed25519-donna/ed25519.c
      - scripts/host_tests.sh
      - firmware/lib/ed25519-donna/ed25519.h
      - firmware/lib/ed25519-donna/library.json
      - crates/power-core/examples/manifest_vector.rs
    symbols: [esp_app_desc, testRoundtrip, testCorruption, testLargeAndEmpty, ed25519_sign_open, "Rust->C Ed25519 vector", "ed25519-donna", FW_PROJECT_NAME]
  - id: CAP-FIRMWARE-UPLINK
    title: Gateway 2 firmware (MQTT, status, config trial/LKG, direct OTA, serial relay manager)
    summary: Connects Ethernet/WiFi to MQTT, publishes canonical telemetry/alerts/status, forwards configs to G1, handles direct signed OTA and streams relay OTA chunks to G1 with ACK/retry, trial confirmation/rollback reporting, USB provisioning.
    requirements: [FR-OTA-05, FR-OTA-07, FR-OTA-08, FR-GCFG-01, FR-GCFG-05, FR-GCFG-06, FR-CONN-01]
    files:
      - firmware/gateway-uplink/src/main.cpp
      - firmware/shared/include/protocol.hpp
      - firmware/shared/include/ota_verify.hpp
      - firmware/shared/include/app_desc.hpp
    symbols: [handleConfigCommand, checkConfigTrial, handleDirectOta, handleRelayOta, waitRelayAck, handleOtaCommand, mqttTryConnect, setupMqttTransport, buildStatus, provisionConsole, checkTrialBoot]
  - id: CAP-FIRMWARE-RADIO
    title: Gateway 1 firmware (ESP-NOW collector, framed UART, config/OTA relay to self and nodes)
    summary: Decodes legacy ESP-NOW panel/alert payloads into JSON, frames telemetry/alerts/status to G2, applies own config, relays config and OTA chunks to nodes via fragmented metadata/image packets, reports results and trial boots.
    requirements: [FR-OTA-07, FR-OTA-08, FR-GCFG-05, FR-GCFG-06, FR-INV-04]
    files:
      - firmware/gateway-radio/src/main.cpp
      - firmware/shared/include/protocol.hpp
      - firmware/shared/include/espnow_ota.hpp
      - firmware/shared/include/node_ota.hpp
    symbols: [handleConfigFrame, handleNodeConfig, handleOtaBegin, handleOtaChunk, handleOtaEnd, handleEspNowPacket, processG2Frame, deliverPendingNodeConfig, queueBootOtaResult, buildPanelJson]
  - id: CAP-FIRMWARE-PANEL
    title: Panel node firmware (Modbus reader, ESP-NOW telemetry, node OTA/config receiver)
    summary: Reads DIRIS A-20 registers into the legacy 126-byte payload, sends telemetry, processes ESP-NOW metadata/data/end/config with signature/SHA verification and dual-slot Update, supports USB provisioning.
    requirements: [FR-OTA-07, FR-GCFG-03, NFR-03]
    files:
      - firmware/node-panel/src/main.cpp
      - firmware/shared/include/node_ota.hpp
      - firmware/shared/include/espnow_ota.hpp
      - firmware/shared/include/ota_verify.hpp
    symbols: [readAllData, sendTelemetry, handleSerialProvision, onEspNowRecv, NodeOtaReceiver, handlePacket, handleEnd, handleConfigFragment, crc16]
  - id: CAP-FIRMWARE-ALERT
    title: Alert node firmware (deep sleep, battery, alerts, wake-window OTA with outage preemption)
    summary: Debounces PLN status, sends legacy 21-byte alert, listens for OTA/config for a short wake window, enforces battery/ota_enabled gate, aborts OTA and alerts first on power change, reports trial results, sleeps with ext0/timer.
    requirements: [FR-OTA-07, FR-GCFG-03, NFR-03]
    files:
      - firmware/node-alert/src/main.cpp
      - firmware/shared/include/node_ota.hpp
      - firmware/shared/include/espnow_ota.hpp
      - firmware/shared/include/ota_verify.hpp
    symbols: [sendAlert, statusChanged, abortForPreemption, enterDeepSleep, handleSerialProvision, readBatteryPercent, initEspNow, flushTrialResultNow]
  - id: CAP-SIMULATOR
    title: Gateway-pair simulator with fault/policy scenarios
    summary: Speaks MQTT canonical+legacy protocol, publishes status/telemetry, handles config ACK/rollback, downloads and verifies signed OTA artifacts, simulates progress, battery/asleep/preemption deferral and firmware version updates.
    requirements: [NFR-10, FR-OTA-07, FR-OTA-08, FR-ING-01, FR-OTA-06]
    files:
      - crates/sim-gateway/src/main.rs
      - crates/sim-gateway/Cargo.toml
      - crates/power-core/src/ota.rs
    symbols: [handle_config, handle_ota, publish_status, panel_payload, panel_node, SimState, preempted_once, OtaCommand]
  - id: CAP-MULTIPANEL
    title: Multi-panel identity, tags, backfill, per-panel metadata and UI-managed dashboards
    summary: Adds site/gateway/panel-tagged panel_data_v2 (dual-write + Flux backfill), 11-panel demo/simulator identity, per-panel capacity/tariff/Grafana links, per-panel reports, UI-managed Grafana dashboard exports/transform script for Gedung C v3 + fleet overview, and 10 dedicated UI-managed per-panel dashboards (PANEL-02..PANEL-11).
    requirements: [FR-ING-03, FR-ING-06, FR-REP, FR-UI, NFR-08]
    files:
      - migrations/0002_panel_multipanel.sql
      - crates/power-core/src/influx.rs
      - crates/powerd/src/ingest.rs
      - crates/powerd/src/influx.rs
      - crates/powerd/src/reports.rs
      - scripts/update_gedungcv3_dashboard.py
      - deploy/grafana/ui-managed/gedungcv3-backup-before-multipanel.json
      - deploy/grafana/ui-managed/gedungcv3-multipanel.json
      - deploy/grafana/ui-managed/gedungcv3-fleet.json
      - deploy/grafana/ui-managed/panels/gedungcv3-panel-02.json
      - deploy/grafana/ui-managed/panels/gedungcv3-panel-03.json
      - deploy/grafana/ui-managed/panels/gedungcv3-panel-04.json
      - deploy/grafana/ui-managed/panels/gedungcv3-panel-05.json
      - deploy/grafana/ui-managed/panels/gedungcv3-panel-06.json
      - deploy/grafana/ui-managed/panels/gedungcv3-panel-07.json
      - deploy/grafana/ui-managed/panels/gedungcv3-panel-08.json
      - deploy/grafana/ui-managed/panels/gedungcv3-panel-09.json
      - deploy/grafana/ui-managed/panels/gedungcv3-panel-10.json
      - deploy/grafana/ui-managed/panels/gedungcv3-panel-11.json
    symbols: [map_panel_v2_payload, panel_data_v2, backfill_panel_v2, add_panel_filter, transform_dashboard, apply_load_scaling, fleet_dashboard, build_panel_dashboard, create_panel_dashboards, panel_dashboard_uid, panel_dashboard_title, gedungCv3, "Gedung C Fleet Overview", "Gedung C v3 - Power Monitoring - PANEL-02", "gedungCv3-panel-02", "nodes_active_panel_node_id_unique"]
    runbooks: ["#runbook-multipanel"]
  - id: CAP-TELEGRAM
    title: Telegram bot alerts (outage/power failure/restore) and read-only chat data requests
    summary: UI-managed Telegram bot configuration with AES-256-GCM token storage, chat-ID allowlist, getMe/test-message checks, background getUpdates polling, outage/restore alerts from alert_data transitions, panel power-failure/recovery alerts, and chat commands for status, panels, panel/data, alerts and id. Includes diagnostic telegram_events log.
    requirements: [FR-ING-07, FR-UI, NFR-04, NFR-08]
    files:
      - crates/powerd/src/telegram.rs
      - migrations/0003_telegram_bot.sql
      - crates/powerd/src/ingest.rs
      - crates/powerd/src/influx.rs
      - crates/powerd/src/web/actions.rs
      - crates/powerd/src/web/pages.rs
      - web/templates/settings_telegram.html
      - web/templates/base.html
      - deploy/compose.test.yaml
      - compose.yaml
      - .env.example
    symbols: [validate_token, parse_chat_ids, chat_allowed, is_power_failure, power_failure_summary, format_duration, parse_command, notify_outage, notify_power_failure, notify_power_restore, send_test_message, bot_loop, post_telegram_save, post_telegram_test, post_telegram_test_message, get_settings_telegram, query_latest_panel, presence_tick, telegram_config, telegram_events]
    runbooks: ["#runbook-telegram"]
  - id: CAP-DEPLOY-DOCKER
    title: Docker image, production-shaped Compose, test stack, Mosquitto ACL, Grafana provisioning
    summary: Multi-stage non-root runtime with powerd+sim, production compose with optional bundled stack, complete test compose with Postgres/Mosquitto/Influx/Grafana/simulator, converted legacy dashboard and smoke script.
    requirements: [G7, NFR-06, NFR-10]
    files:
      - Dockerfile
      - compose.yaml
      - deploy/compose.test.yaml
      - deploy/mosquitto/mosquitto.conf
      - deploy/mosquitto/acl_file
      - deploy/mosquitto/password_file
      - deploy/grafana/provisioning/datasources/influxdb.yml
      - deploy/grafana/provisioning/dashboards/dashboards.yml
      - deploy/grafana/dashboards/monitoring-panel-alert.json
      - deploy/grafana/source-v2-dashboard.json
      - deploy/grafana/convert_v2_to_legacy.py
      - scripts/stack_smoke.sh
      - .env.example
    symbols: [powerd, sim-gateway, powermeter-bucket, convert, "monitoring-panel-alert.json", healthcheck]
  - id: CAP-INVENTORY
    title: Inventory enrollment — add gateway pairs, add/archive nodes, list views
    summary: Admin creates site+pair+two gateways, operators enroll panel/alert nodes with unique ID/MAC, archive nodes when no active OTA exists; UI forms and list/detail wiring.
    requirements: [FR-INV-01, FR-INV-02, FR-INV-05]
    files:
      - crates/powerd/src/web/actions.rs
      - crates/powerd/src/web/pages.rs
      - crates/powerd/src/web/mod.rs
      - web/templates/gateways.html
      - web/templates/nodes.html
      - web/templates/entity_detail.html
    symbols: [post_pair_create, post_node_create, post_node_metadata, post_node_archive, build_grafana_url, active_bucket_name, PairOption, GatewaysTemplate, NodesTemplate]
  - id: CAP-AGENT-MAP
    title: Single-file agent map and CI enforcement
    summary: AGENTS.md as the only required entrypoint, validator for paths/symbols/requirements/anchors/coverage, CI workflow and Makefile targets.
    requirements: [FR-AGT, G8, NFR-07]
    files:
      - AGENTS.md
      - scripts/check_agent_map.py
      - scripts/host_tests.sh
      - .github/workflows/ci.yml
      - Makefile
    symbols: [check_agent_map, first_party_files, "AGENT_MAP_START", "test_protocol.cpp", "cargo test"]
  - id: CAP-DOCS
    title: README, PRD, firmware guide and protocol specifications
    summary: Root README with quick start/status/limitations, approved PRD, firmware build/provisioning/HIL checklist, and protocol README/serial/ESP-NOW specs.
    requirements: [G1, G6, G8]
    files:
      - README.md
      - prd.md
      - firmware/README.md
      - protocol/README.md
      - protocol/serial-v2.md
      - protocol/espnow-ota.md
    symbols: ["Power Monitoring Platform", "One-time USB flash required", "Serial protocol v2", "ESP-NOW OTA"]
```
<!-- AGENT_MAP_END -->

## Runbooks

<a id="runbook-test-stack"></a>
### Runbook: start/reset the local test stack

```bash
docker compose -f deploy/compose.test.yaml up -d --build
docker compose -f deploy/compose.test.yaml ps     # wait for all healthy
bash scripts/stack_smoke.sh                       # API/Ingest/Influx/Grafana checks
# Full reset (drops Postgres/Influx/Grafana/artifacts volumes):
docker compose -f deploy/compose.test.yaml down -v
```

- UI: http://127.0.0.1:8080 — bootstrap admin `admin@juru.local` / `admin12345`.
- Grafana: http://127.0.0.1:3000 — dashboard **Monitoring Panel & Alert Gedung A & B** (uid `power-monitoring-panel-3phase`). The original v2-schema export is in `deploy/grafana/source-v2-dashboard.json`; file provisioning requires the converted legacy JSON produced by `convert_v2_to_legacy.py` (bucket `TEST` replaced with `powermeter-bucket`; datasource uid `afyl7prff3mkgb`).
- `sim-gateway` publishes status/telemetry and handles config/OTA commands; set env `SIM_BATTERY=20` or `SIM_PREEMPT_FIRST_ALERT=true` on that service to exercise deferral/preemption.

<a id="runbook-verify"></a>
### Runbook: verify a change

1. `cargo fmt --all -- --check && cargo test --workspace && python3 scripts/check_agent_map.py`
2. Host protocol test (see Commands).
3. Rebuild the backend image if Rust/templates/static changed, then `up -d --no-deps powerd sim-gateway`.
4. Smoke the affected flow via UI/HTTP/MQTT. Minimum checks when touching ingestion/outbox: publish a legacy panel payload with `mosquitto_pub`, query the bucket via Influx `/api/v2/query`, confirm `telemetry_outbox` returns to 0 and `dead_letters` doesn't grow.
5. When touching firmware: `cd firmware && $PIO run` must end with all four envs SUCCESS; check the app descriptor version/project in `firmware/build/*.bin` if `app_desc.hpp`/flags changed; upload the real bin via UI to confirm the backend validator accepts it. Do not claim HIL behavior without flashing.

<a id="runbook-firmware"></a>
### Runbook: build, flash and OTA

- Build all envs and copy bins: `cd firmware && $PIO run && mkdir -p build && for e in gateway-uplink gateway-radio node-panel node-alert; do cp .pio/build/$e/firmware.bin build/$e-2.0.0.bin; done`
- USB flash once for every device (stock firmware cannot receive OTA). See `firmware/README.md` for serial provisioning JSON, pins, key pinning and the HIL checklist.
- Backend upload requires: `.bin` magic `0xE9`, chip id matching selected hardware (`esp32` for all four envs), embedded app `version` == UI version, `project_name` non-empty; max 8 MiB. Release artifact → create deployment (one active job per gateway pair) → monitor `/ota` detail.
- Dev OTA key: backend seed `07…07` (no `OTA_SIGNING_KEY`) ↔ firmware default `OTA_PUBLIC_KEY_HEX=ea4a6c…22c`. Rotate both together for production.
- Node OTA/config requires backend `nodes.mac` to match the real ESP32 station MAC and alert node awake within the 3.5 s gate; queued alert OTA is released when that node sends an alert. If a node sleeps through the attempt the job stays queued and retries.

<a id="runbook-production"></a>
### Runbook: production deployment gates

- Copy `.env.example` → `.env` (never commit), generate unique `MASTER_KEY`, `OTA_SIGNING_KEY` (+ recompile firmware with matching `OTA_PUBLIC_KEY_HEX`), DB/Influx/Grafana/admin passwords. Set `PUBLIC_BASE_URL=https://...`, `COOKIE_SECURE=true`, `SEED_DEMO=false`, `APP_ENV=production` (already in `compose.yaml`).
- Put a TLS reverse proxy in front of `powerd` (`POWERD_BIND=127.0.0.1:8080`). Artifact URLs use `PUBLIC_BASE_URL`; gateways need CA-valid HTTPS.
- Use per-gateway MQTT credentials with ACL restricted to its own `pm/<site>/<gateway>/#` (+ legacy publish if needed); backend credentials read events/write `cmd/*` only. Test stack ACL is intentionally broader for the simulator.
- Provision `root_ca` on G2 (USB JSON) for MQTT/TLS and HTTPS OTA; do not use `PM_INSECURE_TLS` in production.
- Back up `pgdata` and `artifacts` volumes (Postgres metadata + signed firmware + reports); Influx/Grafana per standard tooling.
- R5 hardening still required before field use: Secure Boot v2 + flash encryption, per-node authenticated/encrypted ESP-NOW, key rotation/revocation drill, HIL evidence attached to release notes, 7-day pilot.

<a id="runbook-multipanel"></a>
### Runbook: 11-panel dashboard and data

- Multi-panel data uses **`panel_data_v2`** with tags `site`, `gateway`, `panel` in the same bucket. Legacy untagged `panel_data` is still dual-written by default (settings `panel_dual_write`, toggle in InfluxDB settings) for old dashboards/rollback; with 11 panels writing the same timestamp, legacy untagged series overwrite each other, so only v2 is panel-accurate. Disable dual-write after all old dashboards are migrated.
- Backfill existing history: `docker compose -f deploy/compose.test.yaml exec -T powerd powerd backfill-panel-v2 --site site-1 --gateway gw-1 --panel PANEL-01 --start -30d` (or `--start 1970-01-01T00:00:00Z`; optional `--bucket`). Flux `to()` backfill copies numeric fields and adds tags; it does not preserve legacy string fields (`device`). Re-running is idempotent at the same series/timestamp.
- `gedungCv3` is **UI-managed**, not file-provisioned. Its live JSON is exported under `deploy/grafana/ui-managed/`. Update it only via Grafana API/UI using `scripts/update_gedungcv3_dashboard.py` (backs up before edit, adds `site`/`panel` variables, inserts `r.site == "${site}" and r.panel == "${panel}"` into every target, switches measurement to `panel_data_v2`, applies the targeted 1/10 load/power correction to the 14 affected queries and fixes Peak Demand's unit via `apply_load_scaling`—leaving the other 47 formulas untouched—creates `gedungcv3-fleet` with `--fleet`, and creates/updates the 10 dedicated panel dashboards `gedungCv3-panel-02..11` with `--per-panel`; exports under `deploy/grafana/ui-managed/panels/`). Fleet overview uses matching kW/kVA scaling (`/100` numeric). After a Grafana volume reset, restore everything with `--restore-backup --fleet --per-panel`; never add these files to the provisioned dashboards directory.
- Panel dashboard link comes from node metadata (`panel_id`, `capacity_kva`, `tariff`) on `/nodes/{id}` and passes `var-site`, `var-panel`, `var-capacity_kva`, `var-tariff`, `var-ds`, `var-bucket`, `var-gap_s`. `PANEL-01` links to `gedungCv3`; `PANEL-02`..`PANEL-11` link to their dedicated `gedungCv3-panel-NN` dashboards (same 61 formulas, default `panel=PANEL-NN`); other panel IDs fall back to `gedungCv3`. Node ID is the Influx `panel` tag and must be unique among active panels.

<a id="runbook-telegram"></a>
### Runbook: Telegram bot (UI-managed)

- Open `Konfigurasi → Bot Telegram` (`/settings/telegram`) as admin. Paste the BotFather token, enable the bot, save; the backend calls `getMe` before storing the token (AES-256-GCM via `MASTER_KEY`) and populates `bot_username`. A revoked token is rejected; never commit tokens or paste one into logs/fixtures.
- Send `/id` to the bot from the recipient account/group, copy the numeric Chat ID (group IDs are negative; multiple IDs comma/space-separated) into **Chat ID penerima alert & pengguna perintah**, and save again. Use **Uji koneksi (getMe)** and **Kirim pesan uji ke Chat ID** to verify. Activity log shows `kind`, chat, ok/fail and detail.
- Alert triggers: `alert_data` edge `power_status !=0 -> 0` = PLN outage, `0 -> 1` = PLN restore; panel side lampu-mati/power-failure = telemetry has no voltage values, all reported phase voltages `< 5 V`, or panel telemetry times out in `presence_tick`; recovery sends panel restore. Store `power_outage_since`/`outage_since` and include `Durasi padam` in every restore notification. Toggles `notify_outage` / `notify_power_failure` / `notify_restore` live in UI; duplicate samples during one outage do not resend, next separate outage alerts again. Status heartbeats never overwrite authoritative `power_status`.
- Chat commands (registered Chat IDs only; `/id`, `/help` and `/start` reply to any chat): `/status`/`/ringkasan`, `/panels`, `/data PANEL-05` (alias `/panel`), `/alerts`/`/pemadaman`, `/help`, `/id`. `/data` returns engineer-focused electrical readings only (L-N/L-L voltages, phase + neutral currents, total/per-phase active power, apparent/reactive power, PF, frequency, load %, outage status, timestamp) — no tariff/cost. Data reads Postgres metadata + active InfluxDB `panel_data_v2` (`query_latest_panel`, site+panel) and scales power `/100` to kW/kVA/kVAr, matching the corrected dashboard.
- Worker uses long polling `getUpdates` (no webhook); first poll/token rotation calls `deleteWebhook` best-effort and token change resets `last_update_id`. `TELEGRAM_API_BASE` overrides `https://api.telegram.org` for a local Bot API/mock server. Token/API errors are redacted; audit only records token_changed boolean/username/chat IDs. Mock E2E test setup: local Bot API on port 8099 + compose override `TELEGRAM_API_BASE=http://host.docker.internal:8099`; push mock updates via `/control/push` and inspect `/control/sent`.

<a id="runbook-map"></a>
### Runbook: update this map

- Edit code → run `python3 scripts/check_agent_map.py`. It fails if a mapped path/symbol is wrong, a requirement ID is missing from `prd.md`, an anchor is missing, or a new first-party source/template/protocol/deploy file is not mapped.
- Add a new capability when introducing a new subsystem; prefer grouping by capability rather than one entry per file.
- Keep `symbols` to real identifiers present in mapped files (or meaningful template markers for template-only caps). Do not use line numbers — they rot; use names and anchors.
- Optional skills/tool wrappers must reference `AGENTS.md#<anchor>` and must not duplicate knowledge.

## Known gaps vs PRD (tracked, not hidden)

- Firmware v2.0 is compiled but **not HIL-tested**; Secure Boot/flash encryption and encrypted/authenticated ESP-NOW command transport are not implemented yet (R5). OTA chunks use stop-and-wait ACKs rather than a credit window.
- Network interface changes on Gateway 2 (Ethernet static/DHCP, WiFi backup credentials) are local USB provisioning only in v2.0; the UI intentionally omits them and firmware/backend reject them remotely. G2 Ethernet runs DHCP.
- G1 holds one pending node config in RAM and delivers it at the next wake; no per-node pending map. Alert-node OTA/config depends on firmware v2 wake window behavior and HIL timing validation.
- Inventory UI supports creating gateway pairs and nodes (with MAC), editing panel metadata (`panel_id`, capacity, tariff), and archiving nodes; gateway/site metadata editing and a JSON CRUD API remain open. Real node MACs must be entered when enrolling nodes so OTA/config targeting works. New panels require v2 canonical firmware with unique `panel_id`/node ID; stock firmware maps every panel to `PANEL_ID=1`/`PANEL-01`.
- MQTT/Influx profile edit is clone-as-new-revision via the "Buat revisi" form; there is no delete (profiles are historical/immutable by design).
- SSO, Google Sheets export, and true windowed OTA throughput are deferred (R5/optional).
- Grafana dashboard conversion drops the two blank "New panel" placeholder panels and adapts the original `TEST` bucket to `powermeter-bucket`; all 19 real panels/queries are preserved.

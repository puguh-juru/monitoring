# Power Monitoring Platform — Rust rebuild

Rust + PostgreSQL + InfluxDB + MQTT + Docker replacement for the legacy Python
MQTT→InfluxDB worker, with a branded management console, gateway configuration,
safe MQTT/InfluxDB/bucket switching, signed OTA orchestration, firmware v2 for all
four ESP32 device classes, and a gateway-pair simulator.

- **PRD:** [`prd.md`](prd.md)
- **Agent entrypoint (read this first if you are an AI agent):** [`AGENTS.md`](AGENTS.md)
- **Protocols:** [`protocol/README.md`](protocol/README.md)
- **Firmware build/provisioning/HIL checklist:** [`firmware/README.md`](firmware/README.md)

The legacy Python backend and `.ino` sources outside this directory are untouched.

---

## Status — what is verified vs. what still needs hardware

**Verified in this workspace (local Docker stack + automated tests):**

| Area | Evidence |
|---|---|
| Rust workspace | `cargo test --workspace`: 28 core + 23 backend unit tests pass |
| Host protocol C++ | `scripts/host_tests.sh`: COBS/CRC/framing round-trip + corruption/resync tests pass |
| OTA crypto cross-check | Rust-signed canonical manifest verified by C `ed25519-donna`; tampered manifest rejected; SHA-256/image checks unit-tested |
| Monitoring pipeline | Legacy + canonical payloads → durable outbox → InfluxDB `panel_data_v2` (tagged site/gateway/panel) + dual-write legacy `panel_data` + `alert_data`; legacy provisioned dashboard and UI-managed 11-panel dashboards queried through Grafana's datasource proxy with live values |
| Outbox durability | InfluxDB stopped while simulator/legacy messages arrived; rows queued, then drained to zero after restart; no dead letters |
| Profiles & buckets | UI tests: bucket `powermeter-archive` created (90-day retention); revision profile saved; immediate switch wrote new points to the new bucket; a pending "after drain" switch activated automatically once the outbox emptied (audited); invalid Influx/MQTT credentials rejected without replacing active profiles |
| Gateway config | UI submission → MQTT command → simulator ACK → `applied`; unreachable MQTT host simulation returned `rolled_back` and history shows "Dikembalikan" with secret redaction |
| OTA (simulator) | Wrong-chip `.bin` rejected at upload; 4 signed artifacts uploaded/released/deployed one by one; Gateway 2, Gateway 1, panel, and alert node jobs reached **Berhasil** with trial/confirm states; real PlatformIO-built bins also accepted by the validator |
| Weekly report | Per-panel `.xlsx` generated for `PANEL-07` with capacity/tariff from node metadata, downloadable (valid ZIP/OOXML magic) |
| Multi-panel (11 panels) | Fresh stack seeds 11 panel nodes + 2 alert nodes; simulator publishes 11 unique identities; `panel_data_v2` has 11 tagged panel series; `gedungCv3` (UI-managed, v2) has `site`+`panel` filters on all 61 queries, with only the 14 load/power queries rescaled 1/10 (user-requested correction; Peak Demand unit corrected to MW) and the other 47 formulas identical to backup; load readings verified at ~29 kW / ~89% for a 33 kVA panel; dedicated UI-managed dashboards `gedungCv3-panel-02`…`gedungCv3-panel-11` each clone the same 61 queries with default `panel=PANEL-NN`; old URL defaults to `PANEL-01`; `PANEL-05` URL and dashboard render its own values; fleet dashboard lists all 11 panels with matching kW/kVA scaling; node capacity/tariff edits update the Grafana link and route each panel to its dedicated dashboard; backfill CLI copies untagged history into tagged `panel_data_v2` |
| Monitoring page (Grafana-like) | `/monitoring` for selected panel/bucket/range (6h/24h/2d/7d): 10 Summary cards, 18 SVG charts (power quality, load, energy, daily profile bars), daily summary table, alert-node status, and link to dedicated Grafana dashboard; power values use the corrected `/100` kW/kVA/kVAr scale; page loaded ~0.6s with live test stack |
| Telegram bot | `/settings/telegram` stores the BotFather token encrypted (real `getMe`/polling verified through UI, token never displayed/logged), validates chat IDs, tests connection/message. Mock Telegram API E2E: `/id`, `/status`, `/panels`, `/data PANEL-05` (engineering data: L-N/L-L voltage, phase/neutral current, total & per-phase power, PF, frequency, load %, no tariff/cost), `/alerts`, `/help`, unauthorized chat denied; node outage/restore with duration, panel lampu-mati alerts when voltage is missing or all phases < 5 V or telemetry times out, restore with duration, duplicate suppression; event log recorded; no plaintext token in DB/UI/audit |
| Docker | Multi-stage image builds; test stack Postgres, Mosquitto, InfluxDB, Grafana, powerd, simulator healthy |
| Firmware builds | All four PlatformIO envs SUCCESS; embedded app version `2.0.0` and project names match env; RAM 13–15%, flash 42–53% of 1,920 KB OTA slot |

**Not verified here — requires physical hardware (HIL):** USB flashing, real
flash/OTA write, trial-boot rollback and power-loss behaviour, ESP-NOW range and
real throughput, alert-node battery drain/wake timing/preemption on hardware,
MQTT/TLS with real CA, Secure Boot v2 + flash encryption. The simulator does not
flash flash partitions; OTA is **ready for HIL**, not field-proven. See
[`firmware/README.md`](firmware/README.md#limitations--hil-checklist).

---

## Architecture

```text
Panel node (DIRIS A-20 Modbus) ─┐
Alert A / Alert B (battery)  ───┼─ ESP-NOW ─► Gateway 1 (radio, ESP32)
                                │              │ framed UART2 115200
                                │              ▼
                                │            Gateway 2 (uplink, ESP32-ETH01)
                                │              │ MQTT/TLS
                                │              ▼
   Browser UI ◄── HTTP ──► powerd (Rust/Axum) ◄─► Mosquitto
                            │  MQTT ingest      ▲
                            │  config/OTA jobs ─┘ (small MQTT commands)
                            ├─► PostgreSQL (inventory, profiles, configs, OTA, audit, outbox)
                            ├─► InfluxDB v2 ──► Grafana (legacy provisioned + UI-managed gedungCv3, 10 panel dashboards, fleet)
                            └─► artifact volume (signed .bin, reports) served via short-lived HMAC URLs
```

- **Gateway 2** handles Ethernet/WiFi + MQTT + HTTPS OTA downloads + framed UART
  relay management. **Gateway 1** handles ESP-NOW + node registry + relay of
  config and OTA chunks to itself/nodes. Nodes receive metadata/image/end over
  ESP-NOW in 200/192-byte fragments with per-chunk ACKs, verify Ed25519 + SHA-256,
  write the inactive OTA slot, reboot trial, confirm or roll back via bootloader.
- Artifacts and large payloads never travel over MQTT. MQTT carries commands,
  short-lived URLs, progress, ACKs, telemetry, alerts and status.
- Alert nodes are battery/deep-sleep devices and can only receive while awake.
  They listen for a short window after each wake; OTA is gated by
  `ota_enabled`, battery ≥ `battery_min_percent` (default 35%), and aborts at
  the next chunk if PLN status changes. The alert is sent first and the job
  returns to `queued` (`preempted_by_alert`). Backend releases a queued
  alert-node OTA immediately when that node reports an alert.
- Legacy measurements/fields are preserved (`panel_data`, `alert_data`). For the
  11-panel fleet, telemetry is also written to tagged **`panel_data_v2`**
  (`site`, `gateway`, `panel` tags, identical fields/timestamps) in the same
  `powermeter-bucket`; legacy `panel_data` stays as a dual-write compatibility
  stream and can be disabled in InfluxDB settings. The original v13 schema-v2
  export is converted by `deploy/grafana/convert_v2_to_legacy.py` for file
  provisioning (bucket `TEST` → `powermeter-bucket`, datasource uid preserved).
  The `gedungCv3` dashboard is UI-managed (backup/export under
  `deploy/grafana/ui-managed/`) and selects one panel via `var-site` +
  `var-panel`; `gedungCv3-panel-02`…`gedungCv3-panel-11` are ten dedicated
  UI-managed dashboards cloned from it (same 61 queries, default
  `panel=PANEL-NN`), and `gedungcv3-fleet` is the UI-managed 11-panel overview.
  Load/power panels were corrected by 1/10 (Beban Aktif Total, Beban vs
  Kapasitas, Daya Total, Daya Aktif per Fasa, Load vs Kapasitas, Peak Demand,
  Rata-rata Beban, Profil Beban Harian, and the daily-summary load columns);
  voltage, current, PF, THD, energy, cost and status formulas are unchanged.
  The provisioned legacy dashboard remains available for the dual-written
  `panel_data` stream and rollback.

---

## Quick start — local test stack

Prerequisites: Docker + Compose, ~4 GB free RAM. Ports used on localhost: `8080`
(UI/API), `3000` (Grafana), `8086` (InfluxDB), `1883` (Mosquitto), `15432`
(Postgres).

```bash
docker compose -f deploy/compose.test.yaml up -d --build
docker compose -f deploy/compose.test.yaml ps     # wait for healthy
bash scripts/stack_smoke.sh                        # optional automated smoke test
```

| Service | URL / port | Dev-only credentials |
|---|---|---|
| Power Monitoring UI | http://127.0.0.1:8080 | `admin@juru.local` / `admin12345` |
| Grafana | http://127.0.0.1:3000 | `admin` / `admin-dev-password` — open **Monitoring Panel & Alert Gedung A & B** |
| InfluxDB | http://127.0.0.1:8086 | org `powermeter-org`, bucket `powermeter-bucket`, token `powerd-dev-token-super-secret`, admin `admin` / `admin-dev-password` |
| Mosquitto | `localhost:1883` | backend `powerd` / `powerd-pass-dev`; simulator `sim-gateway` / `gateway-pass-dev` |
| PostgreSQL | `localhost:15432` | `powerd` / `powerd-dev-password`, db `powerd` |

> These credentials are **development/test only**. Do not reuse them anywhere real.

The simulator (`sim-gateway`) behaves like one gateway pair (`site-1`/`gw-1`)
plus **11 panel nodes** (`SIM_PANEL_COUNT=11`) and two alert nodes. It publishes
legacy telemetry/alerts once on connect, then canonical telemetry for every
panel every 5 s and status periodically; it handles config ACK/rollback and
signed OTA commands per panel. Useful env overrides on the `sim-gateway`
service:

- `SIM_PANEL_COUNT=11` → number of simulated panels (default 11, 1–20).

- `SIM_BATTERY=20` → alert-node OTA jobs stay `queued` (`battery_low`).
- `SIM_PREEMPT_FIRST_ALERT=true` → first alert-node OTA attempt is preempted
  (`preempted_by_alert`) and returns to `queued`, later attempt succeeds.

Reset everything (including volumes/artifacts): `docker compose -f deploy/compose.test.yaml down -v`.

### UI walkthrough

1. **Ringkasan / Monitoring / Gateway / Node** — fleet stats; **Monitoring**
   mirrors the Grafana `gedungCv3` dashboard for the selected panel, bucket and
   period (6h/24h/2d/7d): Summary cards (PLN status, kW load, load vs capacity
   gauge, PF, Hz, unbalance, availability/outages/downtime), Power Quality
   charts (L-N/L-L voltage, frequency, neutral current, THD, unbalance), Load
   charts (total/per-phase power, load vs capacity, phase current, PF, hourly
   peak), Energy/cost cards and charts with 24-hour load-profile bars and a
   daily summary table, plus alert-node status and a link to the panel's
   dedicated Grafana dashboard. Gateway pair topology, node battery/PLN state,
   and per-entity detail pages with health and config history complete the
   operational view.
2. **Node detail** — for panel nodes: edit `panel_id`, `capacity_kva`, `tariff`
   and open **Buka Grafana** with all URL variables (`var-site`, `var-panel`,
   `var-capacity_kva`, `var-tariff`, `var-ds`, `var-bucket`, `var-gap_s`). Node
   list also has a Grafana button per panel. `PANEL-01` opens `gedungCv3`
   (default `panel=PANEL-01`, so old links still work); `PANEL-02`…`PANEL-11`
   open their dedicated `gedungCv3-panel-NN` dashboards.
3. **Gateway detail → Konfigurasi perangkat** — safe fields only. Secrets are
   encrypted at rest and never shown. Submitting creates an assignment → MQTT
   command → ACK states. Try changing an MQTT host to `unreachable.invalid` with
   the simulator to see `rolled_back` (last-known-good).
4. **Firmware & OTA** — upload `.bin` (draft) → Rilis → choose artifact + target →
   Jadwalkan OTA → watch `/ota` progress. Uploading a real firmware bin requires
   version equal to the embedded app descriptor (`2.0.0` for current builds) and
   matching hardware model (`esp32`).
5. **Konfigurasi MQTT / InfluxDB & Bucket** — create/test/activate profiles,
   create buckets with retention, switch immediately or after outbox drain.
   Use "Buat revisi" to derive a new profile (immutable history).
   A **dual-write legacy** toggle controls whether untagged `panel_data` is
   still written alongside `panel_data_v2`.
6. **Bot Telegram** — open **Konfigurasi → Bot Telegram**, paste the token from
   BotFather (encrypted AES-256-GCM, never shown again), enable the bot, save.
   Send `/id` to the bot from the target account/group, copy the returned Chat
   ID into **Chat ID penerima alert & pengguna perintah** (comma/space separated;
   group IDs are negative), then save again. Use **Uji koneksi (getMe)** and
   **Kirim pesan uji ke Chat ID** to verify. Alerts: PLN outage/restoration from
   alert nodes and panel power-failure/recovery from telemetry. Chat commands:
   `/status`, `/panels`, `/panel PANEL-05`, `/data PANEL-05`, `/alerts`, `/id`,
   `/help`. `/data PANEL-05` (or `/panel`) returns engineer-focused electrical
   data (voltages L-N/L-L, currents L1/L2/L3/N, total/per-phase active power,
   apparent/reactive power, PF, frequency, load %, status, timestamp) without
   tariff/cost. Outage/restore messages include the outage duration. Recent
   sends and command replies appear in the activity table.
7. **Laporan** — generate a weekly Monday–Sunday WIB Excel report per selected
   panel (uses that panel's capacity/tariff, queries `panel_data_v2`); download
   it. Scheduler generates for every active panel. (Outage events still come
   from building-level `alert_data`.)
8. **Audit / Pengguna** — append-only audit trail, local users/roles.

**Grafana dashboards (UI-managed):** after `docker compose down -v` the
UI-managed dashboards vanish from Grafana; restore/update all of them with
`python3 scripts/update_gedungcv3_dashboard.py --restore-backup --site site-1 --fleet --per-panel`
(backups under `deploy/grafana/ui-managed/`, per-panel exports under
`deploy/grafana/ui-managed/panels/`). `--restore-backup` imports the
pre-migration backup via the Grafana API before applying the multi-panel
transform (omit it if `gedungCv3` already exists); `--per-panel` creates/updates
`gedungCv3-panel-02`…`gedungCv3-panel-11`, one dedicated dashboard per remaining
panel with identical queries/default `panel=PANEL-NN` (including the 1/10
load/power correction). The script is not a provisioning provider; it edits live
dashboards through the Grafana API. Run
`scripts/stack_smoke.sh` after a fresh `up` and restore dashboards before
opening Grafana.

---

## Design decisions that matter

### Connection profiles, outbox and buckets

- MQTT and InfluxDB profiles are immutable revisions. Editing creates a new row;
  the active pointer moves only after a successful connection test.
- Every accepted telemetry/alert point is written to `telemetry_outbox` with the
  **Influx profile revision it was accepted for**. The writer batches rows to
  their pinned profile/bucket, so changing the active profile can never misroute
  buffered points. Invalid line protocol (HTTP 400/413) goes to `dead_letters`;
  transient failures retry with exponential backoff (cap 300 s) and show
  `last_error` + outbox depth in the UI.
- Default activation mode is **after outbox drains**: if rows are pending, a
  pending switch is stored in `settings.influx_pending_activate`; the writer
  activates it only when the outbox reaches zero. "Pindah sekarang" switches
  immediately (old rows still target the old profile).
- Switching buckets does **not** migrate historical data. Monitoring lets you
  read another bucket from the active Influx connection.
- **11 panels / multi-panel tags:** backend accepts up to any number of panel
  nodes, seeds 11 demo panels (`PANEL-01..11` + 2 alert nodes) and simulator
  publishes 11 unique identifiers (`SIM_PANEL_COUNT=11`). Each telemetry point
  is written to `panel_data_v2` with `site`, `gateway`, `panel` tags and dual-
  written to legacy `panel_data` while enabled. Existing history can be copied
  with `powerd backfill-panel-v2 --site site-1 --gateway gw-1 --panel PANEL-01 --start -30d`
  (Flux `to()`; numeric fields + tags, no string `device` field). With 11
  panels, legacy untagged series at identical timestamps overwrite each other,
  so only `panel_data_v2` is panel-accurate; disable dual-write after migrating
  old dashboards. New panels must carry unique `panel_id`/Node ID via firmware
  provisioning and be enrolled with their real MAC; one Gateway 1 supports up
  to 20 ESP-NOW peers, add up to 4 more gateway pairs (total 5 G2) as coverage
  requires. Capacity/tariff/panel_id are editable per node in the UI.

### Telegram bot and alert rules

- UI page `/settings/telegram` (admin only) manages the singleton bot config:
  encrypted BotFather token, bot username (from `getMe`), alert/command Chat ID
  allowlist, and three toggles (outage, power failure, restoration). The token is
  sealed with `MASTER_KEY` via AES-256-GCM, never returned to UI/API/audit, and
  `TELEGRAM_API_BASE` (default `https://api.telegram.org`) allows a local Bot API
  server. Long polling (`getUpdates`) runs in the backend worker; `deleteWebhook`
  is attempted on first connection/token rotation, and changing the token resets
  the stored update offset.
- **Alert pemadaman listrik (node alert)** is emitted on an `alert_data`
  transition: `power_status=0` (PLN padam) sends `⚠️ ALERT PEMADAMAN LISTRIK`;
  `0 → 1` sends `✅ LISTRIK KEMBALI` with `Durasi padam: …` computed from
  `outage_since`. Only registered alert nodes alert; duplicate OFF/ON reports
  are ignored. Periodic gateway/node status heartbeats no longer overwrite
  `power_status` (authoritative state stays from alerts).
- **Alert lampu mati / power failure (pembacaan panel)** is emitted per panel
  when its telemetry has **no voltage values** or **all reported phase voltages
  are `< 5 V`**, and also when panel telemetry times out in `presence_tick`
  (`power_failure=true`, `power_outage_since`, `power_outage_reason`). Recovery
  (`power_failure=false`) sends `✅ LISTRIK NYALA KEMBALI (PANEL)` with
  `Durasi padam: …`; repeated outage samples during the same outage do not
  resend. A subsequent separate outage alerts again.
- **Chat commands** are read-only and restricted to configured Chat IDs
  (`/id`, `/help` and `/start` reply to any chat so the ID can be discovered;
  other commands return an access-denied message). Data comes from Postgres
  inventory + active InfluxDB `panel_data_v2` filtered by `site`+`panel`; power
  values are scaled `/100` to kW/kVA/kVAr, capacity comes from node metadata,
  and `/data` shows engineering readings only (no tariff/cost). Chat replies and
  alerts are logged in `telegram_events` (last 1000).

### Config safety

- Allowed fields and ranges live in `crates/power-core/src/config.rs` and are
  validated on backend and device. Secrets (`mqtt_password`, `wifi_password`) are
  AES-256-GCM sealed inside persisted config JSON and opened only when publishing.
- **Local-provisioning-only** (rejected remotely, UI omits them): ESP-NOW channel,
  UART baud, node ID/MAC/gateway MAC, Ethernet mode/static IP, WiFi backup
  credentials. This intentionally deviates from the PRD's remote network-interface
  configuration: in v2.0 those remain USB serial provisioning to avoid lockout.
- G2 connectivity changes use two-phase apply: ACK `delivered` on the old broker →
  persist LKG + trial marker → reconnect. Success reports `applied`; failure
  within 90 s restores LKG and reports `rolled_back` on the old broker.
- Offline/sleeping alert-node configs stay `delivered` while G1 holds the pending
  config in RAM and delivers it at the next wake window (assignment expires after
  24 h if never acknowledged).

### OTA trust and safety

- Upload validation: ESP image magic, chip id vs selected hardware, app
  descriptor magic/version/project, size ≤ 8 MiB, embedded version == declared.
- Manifest is canonical JSON signed with Ed25519. Devices pin the public key
  (`OTA_PUBLIC_KEY_HEX`); they verify signature, key, kind, hardware model,
  version/anti-rollback floors, then SHA-256 over the full image. `dev-1` key is
  a deterministic development key shared by backend fallback seed `07…07` and the
  firmware default. **Rotate for production.**
- Per-device job state machine enforces legal transitions; one active job per
  gateway pair; staged single-target deployment UI (API supports multiple targets
  with distinct pairs); transient failures retry up to `max_attempts`;
  signature/hash/kind/hardware/version errors are permanent; deployments pause
  when failures reach `failure_threshold`; cancel only `queued`/`offered`;
  retry failed/rolled-back jobs. Artifact revoke cancels queued/offered jobs.
- Trial boot: G2 requires network+MQTT+G1 link; G1 reports after reboot; nodes
  report after reboot; failure/rollback is reported from the previous slot.
- OTA artifacts are served at `/api/v1/ota/artifacts/{id}/download?exp=…&token=…`
  with HMAC-SHA256 expiry; file hash is re-verified on every download.

### Brand identity

UI follows a `juru.id`-inspired supervision palette sampled from public CSS
(navy `#002C4E`, action blue `#006DC4`, teal `#00D78F`, deep indigo `#000A94`,
white), Plus Jakarta Sans + JetBrains Mono (self-hosted), original "PM" mark — no
third-party logo is used and no endorsement is implied. Copy is Bahasa Indonesia;
tokens are CSS variables in `web/static/style.css`.

---

## Production-shaped deployment

`compose.yaml` runs `powerd` + PostgreSQL by default, with an optional
`bundled` profile for Mosquitto, InfluxDB, and Grafana. Runtime MQTT/InfluxDB/Bucket
settings are created in the UI; on a fresh production DB no fake default profiles
are seeded unless endpoint env vars are explicitly supplied.

```bash
cp .env.example .env      # fill every placeholder, chmod 600
docker compose config     # validates interpolation/env file
docker compose up -d --build
```

Production checklist (details in `AGENTS.md#runbook-production`):

- Unique `MASTER_KEY`, `OTA_SIGNING_KEY` (+ matching firmware public key),
  database/admin/Influx/Grafana secrets; `APP_ENV=production` (set in compose),
  `SEED_DEMO=false`, `PUBLIC_BASE_URL=https://…`, `COOKIE_SECURE=true`.
- TLS reverse proxy in front of `POWERD_BIND=127.0.0.1:8080`. Set `GRAFANA_PUBLIC_URL` to the browser-reachable Grafana base URL and keep `GRAFANA_INFLUX_DS_UID` aligned with the InfluxDB datasource UID.
- External or bundled MQTT broker with **per-gateway** ACLs + TLS; external or
  bundled InfluxDB; dashboard already converted for legacy file provisioning.
- Provision `root_ca` on Gateway 2 for verified MQTT/TLS and HTTPS downloads.
- Back up `pgdata` and `artifacts`; keep legacy topics enabled on gateway ACLs if
  you need the old Python worker as an emergency rollback consumer. Allow
  outbound HTTPS from `powerd` to `api.telegram.org` (or set `TELEGRAM_API_BASE`)
  if Telegram alerts/commands are used; bot token and Chat IDs are managed in
  the UI and sealed with `MASTER_KEY`.
- Complete R5 hardening (Secure Boot v2, flash encryption, authenticated ESP-NOW,
  key rotation drill, HIL pilot) before field rollout. See `prd.md` §11.

---

## Firmware

```bash
# PlatformIO Core 6.x required
cd firmware
pio run                                    # all four envs
pio run -e gateway-uplink -t upload        # USB flash (one-time)
```

See [`firmware/README.md`](firmware/README.md) for wiring/pins, USB serial JSON
provisioning, OTA key pinning, partition layout, per-device behavior, and the HIL
checklist. Compiled v2.0.0 images are also copied to `firmware/build/` after
`pio run` + copy (git-ignored).

---

## Testing

```bash
make check          # cargo fmt check + cargo test + agent map + host protocol/Ed25519 tests
make firmware       # all four PlatformIO envs
make smoke          # smoke a running deploy/compose.test.yaml stack
docker compose -f deploy/compose.test.yaml up -d --build
```

CI (`.github/workflows/ci.yml`) runs Rust fmt/tests/clippy, agent-map validation,
host protocol/Ed25519 vector tests, Docker build + compose smoke test, and all
four PlatformIO builds + app descriptor checks.

---

## Repository layout

```text
power-monitoring-rust/
├── AGENTS.md                 # single agent entrypoint + validated capability map
├── prd.md                    # approved PRD
├── README.md
├── Cargo.toml / Cargo.lock
├── crates/
│   ├── power-core/           # pure domain: Influx mapping, config schema, OTA manifest/state, topics, COBS framing
│   ├── powerd/               # Axum API/UI, ingest, outbox/Influx, MQTT supervisor, config/OTA orchestrators, reports
│   └── sim-gateway/          # gateway-pair + node simulator speaking the production protocol
├── web/                      # Askama templates, CSS brand tokens, vendored fonts, small JS
├── firmware/                 # PlatformIO v2 firmware for 4 envs, shared headers, Ed25519, host tests, built bins
├── protocol/                 # MQTT topic/payload, serial-v2, ESP-NOW OTA specs
├── migrations/               # control-plane PostgreSQL schema
├── deploy/                   # test compose, Mosquitto ACL, Grafana provisioning/converter/dashboard
├── scripts/                  # check_agent_map.py, host_tests.sh, stack_smoke.sh
├── Dockerfile, compose.yaml, .env.example, Makefile
└── .github/workflows/ci.yml
```

---

## Known limitations & next steps

- **HIL** is the main pending gate for firmware/OTA (see checklist above).
- Firmware v2.0: stop-and-wait OTA chunks (no windowing yet), G2 Ethernet DHCP
  only, network interface/WiFi changes local-only, ESP-NOW commands not yet
  encrypted/authenticated, Secure Boot/flash encryption not provisioned. G1 holds
  one pending node config in RAM and relies on real MAC matching in backend
  inventory for node OTA/config.
- Inventory UI supports creating gateway pairs/nodes, editing node/panel
  metadata (`panel_id`, `capacity_kva`, `tariff`) and archiving nodes; gateway/
  site metadata editing and a JSON CRUD API remain open. Legacy `panel_data`
  dual-write overwrites points across panels at the same timestamp and is for
  old dashboards/rollback only; `panel_data_v2` is authoritative for multi-panel.
- Backfill uses Influx Flux `to()`: copies numeric measurement fields + tags,
  does not carry legacy string fields (`device`). Per-panel weekly reports use
  building-level `alert_data` for outage events (panel metrics/energy are
  per-panel).
- Multi-panel firmware identity (unique `panel_id` via NVS on panel nodes,
  G1 derivation of `PANEL-XX` nodes, 8 KB G2 MQTT buffer) compiles but still
  needs HIL/field validation; all 11 panels are simulated here.
- Telegram uses long polling (no webhook endpoint), one global bot config, and
  requires outbound HTTPS to `api.telegram.org` (or `TELEGRAM_API_BASE`). No Chat
  ID is preconfigured: send `/id` to the bot and add it in the UI before alerts
  or data commands work. Real token `getMe`/polling was verified through the UI;
  alert/command delivery E2E used a local mock Bot API because no recipient Chat
  ID was provided. Panel lampu-mati uses a fixed criterion (no voltage data or
  all phase voltages < 5 V) plus panel telemetry timeout; gateway/alert-node
  offline presence is not classified as lampu mati. Telegram send failures are
  logged in the event table but are not retried from a durable queue.
- SSO (JURU/PLN), Google Sheets export, and true windowed OTA throughput remain
  optional R5 scope.
- Grafana conversion excludes two blank placeholder panels from the original v2
  export and remaps the bucket to `powermeter-bucket`; all 19 real panels are kept.

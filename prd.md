# PRD — Rust Power Monitoring Platform with Gateway Management and OTA

| Field | Value |
|---|---|
| Status | Draft for review |
| Version | 0.1 |
| Date | 2026-12-28 |
| Legacy backend inspected | `PROGRAM_BACKEND_PYTHON_FLASK/power-monitoring-backend` |
| Companion firmware inspected | Gateway 1, Gateway 2, Panel Monitor (3-phase), Alert Gedung |
| Proposed new root | `power-monitoring-rust/` (sibling of the legacy backend; see §14) |

---

## 1. Executive summary

Replace the Python MQTT-to-InfluxDB worker with a Rust platform that keeps the existing monitoring pipeline working, adds an authenticated management UI, and makes the ESP32 fleet remotely configurable and updateable.

The platform has four outcomes:

1. **Monitoring parity** — consume the same gateway MQTT payloads and write the same InfluxDB measurements/fields so existing Grafana dashboards continue to work.
2. **Operational control** — manage sites, gateway pairs, nodes, MQTT and InfluxDB connection profiles (including bucket selection/creation), and device configuration from one UI.
3. **Safe OTA** — signed, resumable, rollback-capable firmware updates for both gateway ESPs, the mains-powered panel node, and (with constraints) the battery-powered alert nodes.
4. **Agent-friendly codebase** — one canonical `AGENTS.md` that maps capabilities → files → functions → tests so a coding agent reads one router file and only the files needed for its task.

**Critical boundary:** the current ESP firmware has no OTA receiver, no downlink command handling on sensor nodes, and no framed bidirectional serial protocol. OTA and remote configuration therefore require new firmware on all four device types. Each physical device needs a **one-time USB flash** of that OTA-capable firmware; only updates after that can be delivered remotely.

---

## 2. Current-state findings

These are facts from the existing code, not assumptions.

### 2.1 Backend

- Despite the directory name, there is **no Flask HTTP server or REST API**. `run.py` is a long-running worker: MQTT subscribe → validate JSON → synchronous write to InfluxDB.
- Runtime settings come only from `.env`: `MQTT_HOST/PORT/USERNAME/PASSWORD`, `INFLUXDB_URL/TOKEN/ORG/BUCKET`. There is no UI, no database, no config history, and no test-connection endpoint.
- Subscribed topics are literal:
  - `power meter/data`
  - `alert pemadaman/gedung`
- The writer stores measurements named **`panel_data`** and **`alert_data`**. The README mentions older names (`panel_3phase`, `outage_status`); the code and both Grafana dashboards use `panel_data` and `alert_data`. Code and dashboards are authoritative.
- `panel_data` fields include `voltage_l1_v…voltage_l31_v`, `current_l1_a…current_neutral_a`, `power_active_total_w`, `power_factor`, THD fields, `energy_wh`, `frequency_hz`, `panel_id`, `message_id`, `device`.
- `alert_data` fields include `device`, `node`, `status`, `power_status`, `battery_percent`.
- Writes are synchronous with short in-process retries. If InfluxDB is down beyond those retries, messages are lost. MQTT QoS is 0 on both topics.
- Device timestamps are often uptime milliseconds (e.g. `385000`, `547941`), not Unix epoch. The Python code replaces anything before 2020 or more than one day in the future with server time.
- `weekly_report.py` builds a weekly WIB Excel report from InfluxDB/Flux and optionally writes to Google Sheets.
- `mqtt_subscriber.py` is a troubleshooting subscriber.

### 2.2 Firmware / transport chain

```text
Panel monitor ──ESP-NOW binary 126 B──┐
Alert Gedung A ─ESP-NOW 21 B──────────┼──► Gateway 1 (radio ESP, no network stack in use)
Alert Gedung B ─ESP-NOW 21 B──────────┘          │ UART2, 115200 8N1
                                                  │ currently one-way: JSON lines + '\n'
                                                  ▼
                                       Gateway 2 (ESP32-ETH01, Ethernet + WiFi backup)
                                                  │ MQTT over PubSubClient
                                                  ▼
                                       Broker ──► Legacy Python backend ──► InfluxDB ──► Grafana
```

- **Gateway 1** owns ESP-NOW (channel 1) and forwards DIRIS panel and alert data as JSON over UART2. Pins: RX2 GPIO16, TX2 GPIO17. It has no MQTT code. It auto-restarts every 7 days.
- **Gateway 2** owns Ethernet/WiFi and MQTT. Pins: RX2 GPIO5, TX2 GPIO17, 115200 baud. Broker host, credentials, WiFi SSID/password, and topics are compile-time constants. It connects with `mqtt.connect(clientId, user, pass)` and publishes JSON. It has no MQTT subscribe callback, no config handler, no OTA code, and only one pending JSON slot when MQTT is down. It also restarts every 7 days.
- **Panel node** reads DIRIS A-20 over Modbus RTU every 5 s and sends a packed 126-byte struct via ESP-NOW. It has no ESP-NOW receive callback. Gateway MAC and Modbus settings are compile-time.
- **Alert nodes** read a relay-detected GPIO and battery ADC, send a packed 21-byte struct via ESP-NOW, then enter deep sleep (30 s retry or 300 s timer, plus GPIO wake). They have no ESP-NOW receive callback. Node ID and gateway MAC are compile-time. `timestamp` is device uptime, not wall-clock time.
- **Both alert nodes currently use the same `NODE_ID` (`GEDUNG_A`)** and the same gateway MAC. Identity must become unique and data-driven in v2.
- Gateway 1 and Gateway 2 both currently **print to `Serial` (USB-UART0) at 115200**, while the inter-ESP link is `GatewayUART` (UART2). Any new local provisioning/console protocol must account for this.

### 2.3 Repository state

- `git status` shows the legacy files as staged deletions relative to `HEAD` and present on disk as untracked files. The legacy tree must not be moved, reset, or overwritten during this work. Adding the new platform in a sibling directory avoids disturbing it.

---

## 3. Goals, non-goals, assumptions

### 3.1 Goals

| ID | Goal |
|---|---|
| G1 | Preserve existing monitoring data and dashboards during and after migration. |
| G2 | Replace env-only operation with versioned, testable, audited MQTT/InfluxDB profiles managed in the UI, including bucket selection/creation. |
| G3 | Give operators an accurate inventory and live state of gateway pairs, nodes, config revisions, and firmware versions. |
| G4 | Deliver remote configuration to online gateways/nodes with acknowledgement, last-known-good fallback, and no silent lockout. |
| G5 | Deliver signed OTA updates end-to-end: Gateway 2 directly, Gateway 1 through the serial bridge, panel nodes and alert nodes through the G2 → UART → G1 → ESP-NOW relay. |
| G6 | Never let an OTA update suppress or delay a power-outage alert; failed updates must not brick a device that has working OTA firmware. |
| G7 | Deploy with Docker Compose for both production and a complete local test stack (Mosquitto, InfluxDB, Grafana, PostgreSQL, simulator). |
| G8 | Make the repository navigable by agents through one `AGENTS.md` and a validated symbol/file relation map. |

### 3.2 Non-goals (v1)

- Administering broker users/ACLs inside the backend. The UI manages **connection profiles**; the broker itself remains Mosquitto or an external MQTT service. The test Compose stack supplies example ACLs.
- Updating bootloaders, partition tables, or `otadata` over the air. OTA updates application images only; bootloader-level work is USB-only.
- Migrating historical time-series data between InfluxDB buckets. Switching a bucket changes the write destination; old data stays in the old bucket.
- High availability / active-active backend instances. v1 runs one backend replica; scale-out is a later design.
- Replacing Grafana with a full BI/alerting suite. The UI provides operational visibility; Grafana remains the analytics dashboard.
- Controlling the alert relay output or changing safety thresholds on alert hardware.
- Native mobile apps.

### 3.3 Assumptions to confirm

- Initial sizing envelope: up to **50 gateway pairs**, **200 nodes**, panel cadence 1–5 s, alert bursts during outages, single backend replica. This is modest and drives concrete performance targets in §9.
- Production uses an external MQTT broker and InfluxDB; the Compose stack is for development, testing, and optional small on-prem installations.
- UI copy is **Bahasa Indonesia** by default; code, identifiers, logs, and this PRD are English. Strings are kept externalized for a later English locale.
- A hardware-in-the-loop (HIL) bench with at least one of each ESP32 board type is available before OTA is accepted for production. Agent-run simulation alone cannot approve real flashing.

---

## 4. Users and key journeys

| Role | Rights |
|---|---|
| Viewer | Read dashboards, inventory, status, firmware versions, OTA progress. |
| Operator | Viewer + apply approved configs, start/cancel OTA deployments within policy, acknowledge alerts. |
| Admin | Everything: manage users, connection profiles, secrets, artifacts, release policies, rollback, audit export. |
| Gateway device | Has its own MQTT credentials and limited topic ACLs; not an interactive UI user. |

### Journey A — Configure and switch InfluxDB bucket

1. Admin opens **Konfigurasi → InfluxDB**, edits URL/org/token, clicks **Uji koneksi**.
2. Backend checks health, org, token permissions, and lists buckets. Admin selects an existing bucket or fills **Buat bucket** with retention (e.g. 30/90/365 days or infinite).
3. Backend shows current outbox depth and estimated drain time, then activates the profile when the old target has drained (default), or warns if "switch now" is chosen.
4. New telemetry is written to the new bucket; the old bucket and data remain. Every save/activate is audited, and no secret is ever returned by the API.

### Journey B — Change a gateway's MQTT connection remotely

1. Admin edits the gateway's broker host/port/TLS/credentials/topics. Backend validates and shows a connectivity-risk warning.
2. On apply, Gateway 2 ACKs the revision on its current MQTT session, persists the new settings and the previous last-known-good (LKG) set, then attempts the new broker.
3. On success it reports the applied revision on the new connection. If it cannot connect within a configured timeout (default 90 s), it restores the LKG settings and reconnects to the old broker, reporting failure.
4. If neither old nor new broker is reachable, the only recovery is local USB provisioning. The UI states this before applying.

### Journey C — Update Gateway 2

1. Admin uploads a `.bin`, metadata, and compatibility range. Backend validates image format/version against a hardware profile, computes SHA-256, and signs the manifest with the OTA key.
2. Admin creates a deployment for one gateway pair (canary) in a maintenance window. Backend sends a small MQTT command containing a short-lived HTTPS artifact URL and signed manifest.
3. Gateway 2 downloads directly, verifies signature/hash/version/hardware, writes the inactive OTA partition, reboots into trial mode, self-checks, and confirms. Backend reports `healthy`; if the trial app fails to confirm, the bootloader rolls back and the device reports the failure on the previous firmware.

### Journey D — Update Gateway 1

1. Same release/deployment flow, but the active transport is G2 → UART → G1.
2. Gateway 2 downloads the artifact over HTTPS and streams it to Gateway 1 using the framed serial protocol with flow control. G1 writes its inactive partition, verifies, reboots, and confirms to G2 over UART once it is back. G2 relays progress/confirmation to the backend.
3. Telemetry relay is interrupted during the G1 reboot. The UI shows the expected gap and does not schedule child-node updates at the same time.

### Journey E — Update a panel or alert node

1. Backend schedules the update for the node. Gateway 2 fetches the artifact and relays it through Gateway 1 over ESP-NOW in acknowledged chunks.
2. The **panel node** pauses or interleaves Modbus sampling and reports progress, verification, trial boot, and confirmation.
3. The **alert node** can only receive while awake. It receives an update offer at its next wake, checks battery threshold and update window, keeps monitoring the power-status GPIO during transfer, and **aborts/yields the update** if an outage state change occurs so the alert is sent first. If it cannot finish safely, it sleeps and resumes/restarts later. A node with insufficient battery or no update window stays on its current firmware.

---

## 5. Proposed solution architecture

### 5.1 System context

```text
                         ┌──────────────────────── Browser (admin/operator) ───────────────────────┐
                         │  HTTPS UI (server-rendered + HTMX + charts)                              │
                         └───────────────────────────────────┬──────────────────────────────────────┘
                                                             │
┌─────────────────────────┐         MQTT/TLS           ┌─────▼───────────────────────────────────────┐
│ ESP32 Gateway 2         │◄──────────────────────────►│  powerd (Rust, single replica in v1)         │
│ Ethernet/WiFi, MQTT     │    telemetry, status,      │  • Axum API + web UI                         │
│ OTA initiator + bridge  │    config/OTA ack          │  • MQTT ingest                              │
└───────────┬─────────────┘                            │  • durable outbox → InfluxDB v2 writer      │
            │ UART2 115200, framed (v2)                │  • config + OTA orchestration               │
            ▼                                          │  • report jobs                               │
┌─────────────────────────┐         HTTPS artifact     │  • scheduler / audit                         │
│ ESP32 Gateway 1         │◄────────── download ───────┤                                             │
│ ESP-NOW radio + relay   │   (Gateway 2 pulls only)   └──────┬──────────────┬──────────────┬─────────┘
└───────────┬─────────────┘                                   │              │              │
            │ ESP-NOW (telemetry, config, OTA chunks)          ▼              ▼              ▼
     ┌──────┴───────┐                                  ┌────────────┐ ┌────────────┐ ┌────────────┐
     ▼              ▼                                  │ PostgreSQL │ │ InfluxDB 2 │ │ Artifacts  │
 Panel node    Alert A / Alert B                        │ metadata,  │ │ time series│ │ .bin files │
 (Modbus)      (battery, deep sleep)                    │ config, OTA│ │ + buckets  │ │ + signed   │
                                                        │ audit      │ └─────┬──────┘ │ manifests  │
                                                        └────────────┘       │        └────────────┘
                                                                             ▼
                                                                         Grafana (existing dashboards)
```

Design rules:

- **Gateway 1 is never exposed to MQTT or HTTP.** Gateway 2 is its only manager and its only source of artifacts.
- **Large binaries never travel over MQTT.** MQTT carries commands, URLs, manifests, acknowledgements, and progress only. The backend serves artifacts over HTTPS with short-lived download tokens; devices verify the Ed25519-signed manifest and SHA-256 regardless of transport.
- **PostgreSQL is the control-plane source of truth.** InfluxDB remains the time-series store. Firmware metadata and OTA jobs live in PostgreSQL; binaries live on an artifact volume.
- **Telemetry has priority over management traffic** on UART and ESP-NOW. Alert events have the highest priority everywhere.

### 5.2 Proposed repository layout

```text
power-monitoring-rust/
├── AGENTS.md                         # single agent entrypoint + live symbol/file map
├── Cargo.toml                        # workspace
├── crates/
│   ├── power-core/                   # pure domain: payload mapping, config schemas, OTA state machines, manifest verify
│   ├── powerd/                       # binary: API/UI, ingest, outbox, workers, CLI
│   └── sim-gateway/                  # fake G2/G1/nodes, fault injection, load generator
├── migrations/                       # SQL migrations owned by powerd
├── web/                              # Askama templates, CSS tokens, vendored HTMX/ECharts/fonts
├── firmware/                         # PlatformIO project (see §7.5)
│   ├── shared/                       # framed protocol, manifest parser, config schema, test vectors
│   ├── gateway-uplink/               # Gateway 2
│   ├── gateway-radio/                # Gateway 1
│   ├── node-panel/                   # Panel monitor
│   └── node-alert/                   # Alert node
├── protocol/                         # versioned wire specs + JSON/binary test vectors shared by Rust and firmware tests
├── deploy/
│   ├── compose.test.yaml             # Mosquitto + InfluxDB + Grafana + Postgres + powerd + simulator
│   ├── mosquitto/                    # auth/ACL examples for the test stack
│   ├── influxdb/                     # init scripts
│   └── grafana/                      # datasource + existing dashboard provisioning
├── Dockerfile
├── compose.yaml                      # production-shaped deployment
└── docs/                             # ADRs, runbooks, legacy parity notes (optional reading; AGENTS.md links them)
```

### 5.3 Technology choices

| Area | Choice | Reason |
|---|---|---|
| Language / runtime | Rust 1.93 (installed locally), Tokio | Requested; single static binary; safe concurrency. |
| HTTP/API | Axum + Tower | Mature, typed extractors, easy static/template serving. |
| UI | Askama server-rendered templates + HTMX + ECharts, vendored assets | One deployable; no Node toolchain required in the Docker build; forms/auth/CSRF stay server-side. |
| Database | PostgreSQL + SQLx migrations | Transactional inventory, config revisions, OTA jobs, audit. |
| MQTT | rumqttc, TLS via rustls | Auto-reconnect and explicit connection state. |
| InfluxDB | InfluxDB v2 HTTP API with batching, line protocol, Flux queries | Bucket management, retention, existing Flux dashboards. |
| Time-series durability | PostgreSQL-backed durable outbox, batched writes, bounded retention/backpressure | Removes silent loss during Influx outages. |
| Secrets at rest | AES-256-GCM envelope with master key from Docker secret/env | No plaintext credentials or tokens in DB, logs, or API responses. |
| OTA verification | SHA-256 + Ed25519 (`ed25519-dalek`) on backend; matching verifier on firmware | Device-side trust anchor; signing key injected as Docker secret. |
| Firmware | PlatformIO + Arduino framework with direct ESP-IDF APIs for OTA/ESP-NOW/UART | Closest path from existing `.ino` code; `esp_ota_ops` for dual-bank flashing. |
| Local test stack | Mosquitto 2.x, InfluxDB 2.7 OSS, Grafana OSS, PostgreSQL, `sim-gateway` | Exercises real protocols and existing dashboards. |

---

## 6. Data and protocol requirements

### 6.1 Compatibility contract

- **Do not rename** measurements `panel_data` / `alert_data` or any existing field consumed by `DASHBOARD_GRAFANA/*.json`. Existing field names and units remain unchanged.
- Keep ingesting legacy topics and payload shapes from Gateway 2 v1 firmware during rollout.
- Adding Influx tags (`site_id`, `gateway_id`) is allowed only if existing dashboards still render; fields remain the primary compatibility surface. Legacy messages without identity are bound to the single gateway configured as the legacy source for that site; ambiguous legacy mapping is rejected at configuration time.
- A checked-in fixture corpus of real payloads from the current code must round-trip through the Rust mapper to the exact expected line protocol in tests.

### 6.2 Canonical v2 identities and topics

The exact topic grammar is finalized in `protocol/README.md` during implementation; the required shape is:

```text
pm/<site>/<gateway>/telemetry        panel data (panel_id, message_id, gateway timestamp)
pm/<site>/<gateway>/alert            outage alert (node_id, power_status, battery, unique node MAC)
pm/<site>/<gateway>/status           heartbeat/state (online, firmware, config rev, network, UART/radio health, buffers)
pm/<site>/<gateway>/event            lifecycle events (boot, rollback, config result, link changes)
pm/<site>/<gateway>/config/ack       config apply result with revision
pm/<site>/<gateway>/ota/progress     OTA stage/progress/result for any device behind the gateway
pm/<site>/<gateway>/cmd/config       backend → gateway config revision
pm/<site>/<gateway>/cmd/ota          backend → gateway OTA command (manifest + artifact URL)
pm/<site>/<gateway>/cmd/reboot       backend → gateway controlled reboot
```

- Per-gateway MQTT credentials must be ACL-limited to its own `pm/<site>/<gateway>/#` plus legacy publish topics if still used.
- Gateway publishes status at least every 30 s and on every state change; Last Will marks it offline unexpectedly.
- MQTT QoS 1 with persistent session for commands/acks/progress; telemetry may remain QoS 0 initially to preserve behavior, with measured loss shown in the UI.

### 6.3 Time semantics

- Store time-series points at UTC. `panel_data`/`alert_data` compatibility points use:
  - gateway epoch time when the gateway has synchronized time and the value is plausible, otherwise backend receive time;
  - raw device uptime is stored as a separate field (e.g. `device_uptime_ms`), never interpreted as an epoch.
- Postgres records both `occurred_at` and `received_at` for alerts/events. Dashboard queries continue to use point time.
- WIB (Asia/Jakarta) is the display/report timezone.

### 6.4 Core PostgreSQL entities

`users`, `sessions`, `sites`, `gateway_pairs`, `gateways` (role `uplink`/`radio`), `nodes` (kind `panel`/`alert`, unique `node_id` + ESP-NOW MAC, parent pair), `mqtt_profiles` + revisions, `influx_profiles` + revisions, `active_profiles`, `device_config_revisions`, `config_assignments`, `firmware_artifacts`, `firmware_deployments`, `ota_jobs`, `ota_job_events`, `telemetry_outbox`, `audit_log`, `report_schedules`.

Config and deletion rules:

- Revisions are immutable once referenced by a deployment/assignment. Editing creates a new revision.
- A node/gateway cannot be hard-deleted while referenced by an active job or audit record; archive instead.
- Unique constraints reject duplicate node IDs, duplicate MAC addresses within a pair, and two active MQTT profiles.
- Secret fields in profile/revision tables are ciphertext; list/detail APIs return only `has_secret: true` and a masked hint.

---

## 7. Functional requirements

### 7.1 Monitoring ingestion — `FR-ING`

| ID | Requirement |
|---|---|
| FR-ING-01 | Subscribe to configured MQTT profiles and both legacy and canonical topic maps; reconnect automatically with visible state. |
| FR-ING-02 | Validate and normalize payloads with strict typed parsing, finite-number checks, unit/scaling checks, and per-source rate/sanity guards. |
| FR-ING-03 | Write existing `panel_data` and `alert_data` fields to InfluxDB in batches; preserve all currently mapped fields listed in §2.1. |
| FR-ING-04 | Buffer accepted points durably when InfluxDB is unavailable. Retries must be idempotent (stable point time + series so rewriting the same point does not duplicate it). Show outbox depth, oldest age, and drop counters. Apply configured capacity limits; never silently drop — surface it. |
| FR-ING-05 | Invalid/unknown messages go to an inspectable dead-letter log (bounded) with reason and redacted payload, not to InfluxDB. |
| FR-ING-06 | Live charts use the selected InfluxDB profile/bucket; the UI clearly labels the active destination and allows reading another configured bucket for history. |
| FR-ING-07 | Outage alerts are never held behind a full telemetry batch for longer than one flush interval; alert writes get a priority path. |

### 7.2 Inventory and gateway management — `FR-INV`

| ID | Requirement |
|---|---|
| FR-INV-01 | CRUD for sites, gateway pairs, gateways, and nodes; enrollment fields include IDs, hardware SKU/revision, ESP-NOW MAC, expected firmware, and parent pair. |
| FR-INV-02 | Show topology (site → pair → G2/G1 → nodes) with per-entity state, last seen, firmware version, config revision, and active OTA job. |
| FR-INV-03 | Online rules are explicit: G2 online if status within 90 s; G1 follows its pair's link state; panel nodes if telemetry within 3× cadence; alert nodes if seen within 2× backup wake interval + grace. Otherwise show `unknown`/`offline` with reason. |
| FR-INV-04 | Display reported health: network interface/IP/RSSI, MQTT reconnects, free heap, reset reason, uptime, UART link counters, ESP-NOW peer state, buffer depths, OTA partition state. |
| FR-INV-05 | Allow safe commands: request status/config, controlled reboot (maintenance only, blocked during OTA/config apply), and cancel a pending OTA job. |

### 7.3 Connection profiles: MQTT and InfluxDB — `FR-CONN`

| ID | Requirement |
|---|---|
| FR-CONN-01 | Admin can create, edit (new revision), clone, archive, test, and activate MQTT profiles: host, port, TLS, CA verification, optional client cert, username, password, client ID, keepalive, clean-session flag, topic map. |
| FR-CONN-02 | "Test MQTT" connects, authenticates, subscribes to needed topics, publishes a harmless probe/retained status if configured, and reports a specific failure reason without exposing secrets. |
| FR-CONN-03 | Admin can create, edit, test, and activate InfluxDB profiles: URL, org, token, timeout, batch size, default bucket, retention default, TLS verification. |
| FR-CONN-04 | Bucket management: list buckets; select one; optionally create a missing bucket with a retention period; show whether the token has sufficient read/write/create permission. |
| FR-CONN-05 | Activation is a two-step state change. Default is **activate after outbox drains**; forced immediate switch is an explicit, audited action. Old profile remains available for rollback. |
| FR-CONN-06 | MQTT activation switches the ingest subscriber without restarting `powerd`; Influx activation switches the writer without restarting `powerd`. A failed new connection restores the prior profile and keeps buffering. |
| FR-CONN-07 | Environment variables only bootstrap the database/admin/master key or provide emergency recovery. After bootstrap, runtime MQTT/Influx settings come from the active profiles, not from `.env`. Effective source is shown in the UI. |
| FR-CONN-08 | Never return tokens/passwords in APIs, HTML, logs, audit diffs, or error messages. Write-only secret fields; blank input during edit means "unchanged". |

### 7.4 Device configuration management — `FR-GCFG`

| ID | Requirement |
|---|---|
| FR-GCFG-01 | Gateway 2 remote-configurable fields: MQTT profile (host/port/TLS/credentials/topics/identity), Ethernet mode (DHCP/static), WiFi backup, NTP servers, status interval, telemetry buffering limits, G1 link settings that are safe to change. |
| FR-GCFG-02 | Gateway 1 remote-configurable fields: peer allowlist, node forwarding, sampling/forwarding limits, logging level, maintenance reboot interval (default 7 days with update/apply lockouts). ESP-NOW channel and UART baud are **local-provisioning-only** in v1 because changing them remotely can orphan all nodes. |
| FR-GCFG-03 | Node remote-configurable fields: panel sampling cadence and Modbus scaling sanity bounds; alert debounce, backup wake interval, retry interval, battery thresholds, OTA window/behavior. Node ID and MAC are immutable after enrollment (replacement = archive + enroll). |
| FR-GCFG-04 | Every assignment has a revision, target device(s), desired state, status (`pending`, `delivered`, `applied`, `rejected`, `rolled_back`, `expired`), timestamp, and reason. Validation happens on backend and device. |
| FR-GCFG-05 | Apply with ACK and LKG rollback. G2 config apply uses the two-phase flow in §4 Journey B. G1 config applies over the framed serial protocol and ACKs. Offline nodes receive pending config at next contact; assignments expire after a configurable deadline. |
| FR-GCFG-06 | Config commands are serialized with OTA jobs per device/pair (no config apply while updating). The 7-day automatic restart pauses while an apply/OTA is active and resumes afterward. |
| FR-GCFG-07 | Factory reset / re-provisioning is a documented USB-serial procedure; UI shows instructions and never claims remote recovery of an offline, misconfigured device. Initial gateway setup can also use a time-limited local setup hotspot if implemented and tested, but USB is the guaranteed fallback. |

### 7.5 OTA system — `FR-OTA`

#### 7.5.1 Artifacts and releases

| ID | Requirement |
|---|---|
| FR-OTA-01 | Upload firmware `.bin` for a device kind (`gateway-uplink`, `gateway-radio`, `node-panel`, `node-alert`) with semantic version, monotonically increasing version code, hardware SKU/revision constraints, minimum bootloader/protocol version, release notes. Artifacts are immutable; replacement creates a new artifact. |
| FR-OTA-02 | Validate the image before it can be released: ESP32 image magic/checksum, chip type, flash size/partition compatibility against the registered hardware profile, embedded app version matching declared version, and size limit. Reject bootloader/partition-table images in v1. |
| FR-OTA-03 | Compute SHA-256 and sign a canonical manifest with Ed25519. The manifest covers artifact ID, device kind, version/version code, hardware constraints, size, SHA-256, min protocol/bootloader, anti-rollback counter, and key ID. Signing key comes from a Docker secret; public key(s) are pinned in firmware. |
| FR-OTA-04 | Artifacts can be `draft`, `released`, `deprecated`, `revoked`. Revocation stops new jobs but does not alter a running device. Deleting an artifact referenced by an active job is forbidden. |

#### 7.5.2 Deployments, jobs, and state machine

| ID | Requirement |
|---|---|
| FR-OTA-05 | A deployment selects an artifact, target devices/cohorts, maintenance window, staged rollout (e.g. 1 → N or explicit percentage), failure threshold for auto-pause, and max attempts. |
| FR-OTA-06 | Per-device job state machine: `queued → offered → downloading → transferring → verifying → rebooting → trial → healthy | rolling_back → rolled_back | failed | canceled | expired`. Every transition is timestamped and audited. |
| FR-OTA-07 | Only one active OTA/config operation per gateway pair and per target device. Offline devices keep `queued` until online or expiry. Retries are bounded (default 3); automatic rollback always uses the previous slot and needs no network. |
| FR-OTA-08 | Progress is reported at least every 10% or 5 s during transfer, including stage, bytes/total, attempt, and error code. The UI shows per-device and aggregate progress. |
| FR-OTA-09 | Backend enforces rollout gates: pause automatically when failure threshold is hit; operators can cancel queued/pending jobs. Canceling an in-progress flash does not interrupt an unsafe write; the device finishes or safely abandons on the inactive slot. |
| FR-OTA-10 | After a trial boot, firmware must pass health checks before confirming: G2 = network + MQTT connected + G1 UART link up; G1 = serial hello + radio initialized + at least one expected node seen (or explicit grace timeout); panel = Modbus read OK + ESP-NOW send OK; alert = sensor/adc read OK + send path OK. On failure or watchdog reset before confirmation, rollback the boot slot. |

#### 7.5.3 Transport matrix

| Target | Artifact path | Update mechanism | Constraints |
|---|---|---|---|
| Gateway 2 (uplink) | Backend → MQTT command → G2 pulls HTTPS | Dual OTA partition, signed manifest verified on device, trial boot + rollback | Relays and child OTA paused; brief telemetry gap visible in UI. Requires TLS-capable HTTPS client and CA/time setup. |
| Gateway 1 (radio) | G2 downloads HTTPS → framed UART → G1 | G1 writes inactive slot, verifies, reboots, confirms via UART after boot | UART 115200 is the bottleneck (~1 MB image ≈ 2–3 min theoretical, more with framing/ACKs; measure on bench). Telemetry pauses during reboot. G2 must not reboot while relaying G1 OTA. |
| Panel node | G2 HTTPS → UART → G1 → ESP-NOW chunks | Dual slot on node, windowed ACK chunks ≤ ESP-NOW payload limit, trial boot + rollback | Mains powered. Modbus sampling pauses or interleaves; maintenance window required. Throughput to be benchmarked on hardware. |
| Alert node (Gedung A/B) | Same relay as panel node | Dual slot, ESP-NOW receiver active only while awake; signed chunks; trial boot + rollback | Battery and deep sleep make push OTA impossible. Requires v2 wake/announce window. Deferred/aborted if battery below threshold, if no maintenance window, or if a power-status change must be reported. OTA must never delay an outage alert. |

#### 7.5.4 Firmware v2 prerequisites (all four device types)

- OTA-capable partition table with two app slots + OTA data; verify actual flash size (assumed 4 MB minimum, must be confirmed per board). Bootloader rollback enabled.
- Ed25519 manifest verification, SHA-256 stream verification, hardware/version/anti-rollback checks **before** marking the new slot bootable. Reject unsigned, revoked-key, wrong-chip, wrong-kind, and older-version images.
- App-level confirmation after health checks; boot-loop watchdog; reset reason reporting.
- G2: MQTT subscribe/callback, persistent session, TLS option, NTP, bounded telemetry queue, HTTPS download with CA validation, OTA state persistence across reboot, config apply/LKG/rollback, framed serial manager, serial console provisioning.
- G1: framed bidirectional serial protocol, command handler, OTA writer, status/capability reporting, ESP-NOW peer/nodes registry with MAC identity, node config/OTA relay with ACK/timeout/retry and bounded queues.
- Nodes: ESP-NOW receive callback, downlink config handler, ESP-NOW OTA receiver, identity + firmware version/capability reporting, unique node IDs, LKG config. Alert nodes add wake announce, update window, battery gate, and monitor-priority abort. Panel nodes add configurable cadence and safe Modbus pause/interleave.
- ESP-NOW transport must not accept unauthenticated firmware (signature mandatory). Command/config messages need authenticity and replay protection (per-node key established at provisioning or encrypted ESP-NOW); exact mechanism is an ADR in R3 before field deployment.
- Production devices require Secure Boot v2 + flash encryption provisioning (irreversible eFuse steps) as a production gate; lab devices may run without for bring-up only. This is explicitly documented as a provisioning procedure, not done by the backend.

#### 7.5.5 Serial protocol (G2 ↔ G1)

- Replace newline JSON on UART2 with a framed binary protocol: COBS-framed `[version, type, flags, seq, ack, payload_len, payload, crc32]` (exact layout in `protocol/serial-v2.md`). Types: `HELLO/CAPS`, `TELEMETRY_JSON`, `ALERT`, `STATUS`, `CONFIG`, `CONFIG_ACK`, `OTA_BEGIN`, `OTA_CHUNK`, `OTA_ACK/NACK`, `OTA_END/RESULT`, `HEARTBEAT`, `EVENT`.
- Credits/window flow control (e.g. 4–8 outstanding chunks); chunk payload ~256–512 bytes; explicit ACK/NACK and retransmit; CRC failure is NACKed, not guessed.
- Priority classes: alerts > telemetry > config/OTA. Alerts and telemetry must not be starved by a long transfer. Bounded queues with drop/backpressure metrics; heartbeats detect a hung peer.
- Rolling-upgrade compatibility: G2 v2 detects legacy line-JSON from a G1 v1 and continues relaying. Rollout order is G2 v2 first, then G1 v2, then nodes.
- During G1 OTA, G1 does not forward telemetry; G2 marks the gap and reports progress by bytes acknowledged by G1. During G2 OTA, no relay is possible; G1 and nodes continue sensing, and G1 buffers only what fits in its bounded queue.

### 7.6 UI and brand identity — `FR-UI`

Reference: `juru.id` ("JURU — Your Supervision Partner", PT Juru Supervisi Indonesia). Public CSS sampled on 2026-12-28 contains navy `#002C4E`, deep blue `#000A94`, action blue `#006DC4`, teal-green `#00D78F`, and white. These are **reference tokens**, not a claim about an official brand guideline; product owners should confirm usage and supply any approved assets. Do not use the JURU logo or imply endorsement; use an original product mark.

| Token | Value | Use |
|---|---|---|
| `--navy-900` | `#002C4E` | Sidebar/nav, headings, dark surfaces |
| `--blue-600` | `#006DC4` | Primary actions, links, selected state |
| `--indigo-700` | `#000A94` | Deep accents, gradients with blue |
| `--teal-400` | `#00D78F` | Success/active accents, chart highlight (never small text on white without contrast check) |
| `--slate-*`, `--white` | neutral scale | Backgrounds, tables, dividers |
| `--danger`, `--warning` | to define and contrast-check | Outage, failed OTA, warnings |

- Typography: Plus Jakarta Sans (open-source) for UI, JetBrains Mono for IDs, topics, hashes, and telemetry values; both vendored/self-hosted.
- Tone: supervision/command-center clarity — calm navy framing, strong status chips, high-information tables, restrained motion, clear before/after diffs for config changes.
- Information architecture (Bahasa Indonesia labels):
  - **Ringkasan** — fleet health, active outages, ingestion/outbox state, running OTA/configs.
  - **Monitoring** — live panel data by site/panel, alert/outage timeline, bucket selector, links to Grafana.
  - **Gateway** — list, detail, topology pair view, config tab, commands, health.
  - **Node** — panel/alert nodes, identity/MAC, battery, last seen, firmware, config.
  - **Konfigurasi** — MQTT profiles, InfluxDB profiles + buckets, topic mapping, device config templates.
  - **Firmware & OTA** — artifacts, releases, deployments, per-device progress, rollback/failure reasons.
  - **Laporan** — weekly report status/download.
  - **Audit & Pengguna** — audit log, users/roles, sessions.
- Config editors show validation inline, redact secrets, present a review step with changed fields, and warn on connectivity-impacting changes.
- OTA views must make "queued because device is asleep/low battery" distinct from "failed".
- Accessibility: WCAG 2.2 AA for contrast/focus/forms, keyboard-operable primary flows, status not conveyed by color alone. Desktop-first (1280 px+), usable on tablet; no phone-first optimization in v1.

### 7.7 Auth, authorization, audit — `FR-AUTH`

- Local accounts: initial admin bootstrapped from a one-time CLI/secret; Argon2id password hashing; secure, HttpOnly, SameSite cookies; session rotation; CSRF protection on state-changing requests; login rate limiting; no public self-registration.
- RBAC as defined in §4, enforced server-side on every route and action, not only hidden in the UI.
- Audit every login/security event, profile/secret change (without secret values), device config assignment/ACK/rollback, artifact upload/release/revoke, OTA job transition, user/role change, and manual command. Audit log is append-only through the app and filterable/exportable.
- Security headers, TLS termination via reverse proxy for production, secure defaults for cookies. SSO (JURU/PLN identity provider) is out of scope unless confirmed as required.

### 7.8 Reporting parity — `FR-REP`

- Reproduce `weekly_report.py` as a Rust job/endpoint: same weekly WIB window (Monday–Sunday), same metrics/sheets (summary, daily, outage events, hourly profile), XLSX download.
- Scheduler defaults to Monday 06:00 WIB, per-site capacity/tariff settings, retained generated files with cleanup.
- Google Sheets export is optional Phase 2 unless still actively used; it requires service-account credential management and external API failure handling.

### 7.9 Agent enablement — `FR-AGT`

Single canonical file: **`AGENTS.md`** at the new project root. It is the only file an agent must read before working; it links to everything else.

Required sections:

1. **Start here** — what the system is, current release slice, 5-line architecture, safety rules (never commit secrets, never break measurement names, never claim OTA works without HIL evidence).
2. **Commands** — bootstrap, dev run, test, lint/format, migrations, Compose up/down, simulator scenarios, firmware build/test/flash, log locations.
3. **Task router** — "If you need to change X, read these files/symbols": ingest payload mapping, outbox, connection profiles, bucket logic, config assignment, OTA state machine, artifact signing, serial protocol, ESP-NOW relay, alert node behavior, UI tokens/pages, Docker deploy.
4. **Capability → file → function → tests map** — stable capability IDs matching this PRD (e.g. `FR-OTA-06` → `crates/power-core/src/ota/state.rs::transition` → tests), plus dependencies/callers and related firmware files.
5. **Data compatibility contract** — measurement/field tables and where fixtures live.
6. **Protocol index** — serial/ESP-NOW/MQTT command schemas and where each side is implemented.
7. **Definition of done and map-update rule** — any PR that adds/renames/removes a mapped file, function, route, topic, or state must update `AGENTS.md` in the same PR.
8. **Open risks / local-only procedures** — USB recovery, channel/baud changes, eFuse provisioning.

The map uses a small, open, vendor-neutral relation model (capability → requirement IDs → files → symbols → relations → tests → runbook) embedded as structured tables/YAML in `AGENTS.md`, so it works with OpenCode or any other agent. A CI check (`powerd-agent-map` or test) parses the map and fails if a referenced path/symbol/test no longer exists; links and requirement IDs are checked too. Optional tool-specific skill wrappers, if added later, only point to `AGENTS.md#anchor` and contain no unique knowledge.

---

## 8. Key flows and edge cases

### 8.1 Config apply failure and recovery

- G2 rejects invalid schema/out-of-range values before persisting; job ends `rejected` with field errors.
- Persisting new config then failing to connect triggers LKG restore. The rollback result is queued and sent when any backend connection is restored.
- G1 serial config ACK timeout (default 5 s, 3 tries) restores G1's LKG and G2 reports `failed`; G1 may reboot into LKG if it loses the serial link after an unsafe change (only safe fields are remotely allowed).
- Alert node applies config on next wake and reports on the wake after that (or immediately before sleeping if delivery allows); UI shows `delivered, awaiting confirmation` distinctly.

### 8.2 Outage alert during OTA

1. Alert node is awake receiving chunks; relay GPIO changes to OFF.
2. Node stops OTA at the next chunk boundary, leaves the inactive slot incomplete, sends the alert immediately, and enters normal sleep/retry behavior.
3. G1 forwards the alert ahead of any OTA traffic; G2 publishes it ahead of telemetry.
4. The OTA job returns to `queued` (reason `preempted_by_alert`) and retries in a later window from a safe chunk offset or restart.

### 8.3 Artifact download token expires or network drops

- Device reports the failing stage; job retries with a fresh URL up to the attempt limit. Already verified bytes are not trusted across a session unless the device can resume and still verifies the full-image SHA-256 at the end. Backend never marks a device updated from download completion alone.

### 8.4 Bucket switch with pending points

- Default activation waits until the outbox for the old profile is empty. Each outbox row pins its target profile revision, so a forced switch cannot accidentally write old points into the new bucket.

### 8.5 Duplicate or replayed messages

- Telemetry with stable point time overwrites the same Influx series/point rather than duplicating. Config commands carry revision + nonce and are idempotent; devices ignore an already-applied revision. OTA commands carry job ID + attempt; duplicate delivery does not start a second flash.

---

## 9. Non-functional requirements

| ID | Area | Target |
|---|---|---|
| NFR-01 | Ingestion durability | No accepted point is lost while PostgreSQL and disk are available; outbox survives `powerd` restart. Unavailable InfluxDB is tolerated for at least 24 h at the sizing envelope with configured capacity, with visible metrics. |
| NFR-02 | Performance | At 50 pairs / 200 nodes / 1 s panel cadence plus alert bursts, sustained ingest is well under 250 msg/s; UI read pages p95 < 500 ms at 50 concurrent operators; status reflects MQTT events within 2 s. Benchmarks recorded in repo. |
| NFR-03 | Alert priority | Alert publication/write begins within 1 s of receipt under normal load; never blocked by an active OTA transfer or large telemetry batch. |
| NFR-04 | Security | Secrets encrypted at rest and redacted everywhere; OWASP ASVS L2-oriented controls for auth/session/input handling; TLS required for non-local MQTT/HTTPS; signed OTA mandatory. |
| NFR-05 | Observability | Structured JSON logs with request/job IDs; `/healthz` liveness and `/readyz` readiness (DB, MQTT, Influx/outbox); counters/gauges for ingest, invalid messages, outbox depth/age, MQTT reconnects, config jobs, OTA outcomes, per-gateway last-seen. |
| NFR-06 | Operability | Compose services have healthchecks, restart policies except one-shot jobs, non-root backend container, read-only root FS where practical, persistent named volumes, documented backup/restore for Postgres, InfluxDB, artifacts. Graceful shutdown drains/stops MQTT and flushes state. |
| NFR-07 | Maintainability | Pure domain logic in `power-core` with unit tests; no network in state-machine tests; migrations forward-only and tested from empty DB; `cargo fmt`, `cargo clippy -D warnings`, tests in CI. |
| NFR-08 | Compatibility | Existing Grafana dashboards render without edits against the test stack; all legacy field fixtures pass. |
| NFR-09 | Recoverability | A device with working v2 firmware and a valid old slot recovers automatically from a failed trial. A gateway with bad network/MQTT settings recovers to LKG when the old path is reachable; USB recovery is documented for when it is not. |
| NFR-10 | Testability | Full stack runs locally without physical hardware via simulator; hardware-dependent claims have a HIL checklist and evidence (logs/screenshots/serial output) attached to release notes. |

---

## 10. Docker deployment and test stack

### 10.1 Production-shaped deployment (`compose.yaml`)

| Service | Purpose | Notes |
|---|---|---|
| `powerd` | API, UI, ingest, workers | Multi-stage Rust build; non-root; artifact volume; secrets via files; healthcheck; single replica in v1. |
| `postgres` | Control-plane DB | Pinned image, volume, healthcheck; migrations run as an explicit init step or one-shot job. |
| `influxdb` | Time series | Optional built-in service; can be disabled in favor of external InfluxDB via profile. |
| `grafana` | Dashboards | Optional built-in service with provisioned datasource and existing dashboards. |
| `mosquitto` | MQTT | Optional built-in broker; production may point to external broker. |
| `proxy` (optional) | TLS termination | Caddy/Traefik/nginx; backend not exposed directly. |

Profiles separate "bundled dependencies" from "external services". Required secrets: `MASTER_KEY`, `POSTGRES_PASSWORD`, `OTA_SIGNING_KEY` (Ed25519 private key), initial admin bootstrap secret, Influx admin/token bootstrap, Grafana admin. No production `.env` with real credentials is committed; `.env.example` holds placeholders only.

### 10.2 Local/test stack (`deploy/compose.test.yaml`)

- Starts Mosquitto (auth + ACL), InfluxDB 2.7 with org/bucket bootstrap, Grafana with the existing two dashboards provisioned, PostgreSQL, `powerd` on localhost, and `sim-gateway`.
- Used by integration tests and manual verification. Test credentials are clearly dev-only and distinct from any real broker/Influx token.
- During implementation, this stack is actually started to verify: legacy fixture publish → Influx fields → Grafana queries, profile switch, outbox during Influx stop/start, bucket creation/switch, config/OTA flows with simulator, and Docker image health.
- `sim-gateway` implements the same protocol state machines and fault injection: MQTT disconnect, Influx unavailable, serial CRC errors/retries, ESP-NOW loss/duplication, battery thresholds, alert preemption, power loss at each OTA stage, rollback. It does not replace HIL.

### 10.3 Deployment acceptance

- Fresh `docker compose up` on a clean host reaches healthy state with documented bootstrap steps.
- Restarting any service preserves state; restarting `powerd` during outbox backlog loses no accepted points.
- Backup/restore runbook is exercised for Postgres and artifacts; Influx bucket retention and Grafana datasource provisioning are verified.

---

## 11. Release slices and acceptance criteria

Each slice must leave the system deployable and tested. OTA slices depend on the previous slice's firmware/protocol work.

### R0 — Foundations and agent map

- Workspace, CI (fmt/clippy/test), Dockerfile skeleton, Compose skeleton, `AGENTS.md` with structure and validation test, protocol directory, migrations baseline.
- **AC:** `cargo test` passes including map validation; a deliberate rename of a mapped symbol makes the map check fail with a clear message.

### R1 — Monitoring parity + connection management + UI shell

- Rust ingest + Influx writer + outbox; legacy/canonical mapping; Postgres profiles; auth/RBAC/audit; base brand UI; settings for MQTT/Influx + buckets; local test stack with Mosquitto/Influx/Grafana and provisioned dashboards.
- **AC-ING:** Fixtures covering every mapped field produce the expected `panel_data`/`alert_data` line protocol and render on existing Grafana dashboards. Alert fixture produces expected `power_status`/`battery_percent`.
- **AC-ING:** Stop InfluxDB for 5 minutes while publishing at test rate; restart; all accepted points appear once; outbox returns to zero.
- **AC-CONN:** Invalid MQTT/Influx credentials fail the test with specific errors. Valid profiles activate without backend restart. Influx bucket can be listed, created with retention, selected, and written to. Forced switch does not misroute queued points. Secrets are absent from API responses, HTML, and logs.
- **AC-AUTH:** Unauthenticated and unauthorized role actions are rejected server-side; audit contains the action without secret values.
- **AC-REP:** Weekly report output matches legacy metrics for a fixed fixture dataset and downloads as XLSX.
- **AC-DOCKER:** Fresh Compose test stack is healthy and a scripted publish→Influx→Grafana smoke test passes.

### R2 — Inventory, gateway status, and Gateway 2 OTA/config (v2 firmware)

- Firmware v2 for G2: MQTT commands, status, TLS/NTP, bounded queue, config apply/LKG, HTTPS OTA, dual slot, rollback, serial provisioning; backend inventory/config/OTA domain + UI + artifact signing; simulator support.
- **AC-INV:** G2 appears with hardware/firmware/network state; Last Will/stale status shows offline; topology shows G1/node state from G2 relay.
- **AC-CFG2:** Changing safe G2 config applies and ACKs; an unreachable new broker rolls back to LKG and reconnects within timeout; invalid config rejected on-device too.
- **AC-OTA2 (sim + HIL):** Signed G2 update succeeds and confirms; tampered image, wrong hardware/kind, wrong key, and revoked artifact are rejected before boot slot switch; crash-loop in trial firmware rolls back and reports old version; power loss during download/write/reboot recovers safely; repeated command does not re-flash.

### R3 — Framed serial protocol, Gateway 1 config and OTA, topology relay

- G2 v2 accepts legacy G1 JSON; G1 v2 implements framing, config, OTA writer, node registry, alert priority; G2 relays G1 jobs. ESP-NOW command authentication/replay design accepted in ADR. G2/G1 firmware v2 flashed via USB.
- **AC-SER:** Link runs with injected CRC errors/drops/restarts without corrupting telemetry or OTA; alert/telemetry priority is demonstrated under saturating transfer; legacy G1 works with G2 v2.
- **AC-OTA1 (sim + HIL):** G1 signed update completes via G2 relay, confirms after serial reconnect, and rolls back on invalid trial; G1 auto-restart is blocked during transfer; power/MQTT loss during transfer resumes or safely retries per state machine.
- **AC-CFG1:** Remote safe G1 config ACKs; channel and baud are rejected by API as remote changes; local USB procedure changes them.

### R4 — Node config and OTA (panel + alert)

- Firmware v2 for panel and alert nodes (one-time USB flash): downlink config/OTA, unique IDs/MAC enrollment, version/capability telemetry, dual slot, signature verify, confirm/rollback. Alert node adds wake announce, battery gate, OTA window, monitoring-priority abort. Backend node assignments/jobs, UI state differentiation.
- **AC-NODE:** Panel and both alert nodes have unique identities and report firmware version, battery, and config revision. Node config applies at next contact/wake with correct pending/applied semantics.
- **AC-OTA-N (sim + HIL):** Panel update completes over G2→UART→G1→ESP-NOW with loss/retry injection; bad/truncated image rejected; trial failure rolls back. Alert update completes in a wake window above battery threshold; below threshold it stays queued and powers down; an outage edge during transfer produces an alert first and the job returns to `queued`; repeated failed cycles do not drain the battery through endless retries.
- **AC-SAFETY:** No alert delay caused by OTA in the fault-injection matrix; telemetry gaps are recorded and visible.

### R5 — Hardening and field pilot

- Secure Boot v2 + flash encryption provisioning documented and exercised on pilot hardware; key rotation/revocation drill; rate/load/soak tests; backup/restore drill; runbooks; optional SSO and Google Sheets if confirmed; pilot rollout starting with one gateway pair and one alert node.
- **AC-PILOT:** A pilot pair (G2, G1, panel, one alert node) runs 7 days with no unplanned reboot loop, alert loss, or OTA brick; rollback and USB recovery drills pass. Only then is fleet rollout allowed.

**Definition of done for any OTA claim:** unit/integration tests + simulator scenario + HIL evidence attached. Backend-only completion is reported as "ready for HIL", not "OTA works".

---

## 12. Risks and mitigations

| Risk | Impact | Mitigation |
|---|---|---|
| Existing devices cannot receive OTA | Remote OTA impossible until each device is flashed once via USB | Treat USB bootstrap of v2 firmware as an explicit rollout task; keep recovery instructions; do not advertise OTA for stock firmware. |
| Alert nodes are battery-powered and asleep | Push OTA unreachable; update could drain battery or delay outage detection | Wake-announce + update window, battery threshold, resumable/restartable job, monitoring-priority abort, bounded retries, HIL battery measurement. If constraints unacceptable, ship alert OTA disabled and USB-only. |
| ESP32 flash size/partition/bootloader unknown | Dual-slot images may not fit or boot | Confirm flash/board per device before R2; add hardware profiles; validate partition table at build/upload; fall back to USB-only for under-provisioned boards. |
| UART 115200 bottleneck and single link | Slow G1/node updates; telemetry gap; relay head-of-line blocking | Streamed chunks with window/ACK, priority queues, one job per pair, progress based on target ACKs, maintenance windows, measure real throughput; baud change is local-only unless validated. |
| Remote config locks out a gateway | Device unreachable until site visit | Two-phase apply + LKG auto-rollback, restrict risky fields to local provisioning, USB serial recovery, pre-apply warnings and audit. |
| Changing ESP-NOW channel or UART baud remotely | G1 loses all nodes or G2 loses G1 | Explicitly unsupported remotely in v1. |
| Secure OTA bypassed or malicious ESP-NOW commands | Rogue firmware/config | Mandatory manifest signature + hash + anti-rollback, per-node authenticated commands/replay protection, peer allowlist; Secure Boot + flash encryption gate for production. |
| Signing key or connection secrets leaked | Fleet compromise | Docker secrets, encrypted DB fields, redaction, least-privilege roles, key rotation/revocation, no secrets in source/logs/audit. |
| Influx outage/bucket switch loses or splits data | Gaps or wrong destination | Durable outbox pinned to profile revision, drain-before-switch default, idempotent timestamps, visible backlog/drop metrics. |
| Legacy ambiguity (multiple gateways on one legacy topic) | Data attributed to wrong site | Legacy mapping bound to one gateway per site; canonical topics with IDs for v2; reject ambiguous config. |
| Legacy schema/docs conflict and timestamp issues | Dashboard breakage or wrong event times | Fixtures + dashboard render test; `panel_data`/`alert_data` authoritative; gateway/server time policy with uptime stored separately. |
| No HIL access for automated work | OTA falsely declared done | Simulator completion is labeled "ready for HIL"; HIL checklist and evidence required for release. |
| Git working tree has all legacy files untracked while `HEAD` has them deleted | Accidental loss of legacy reference | Build in sibling directory; do not run git reset/clean or move legacy files; review git state with owner before any commit/repo migration. |
| Single backend replica | Restart/outage briefly stops config/OTA dispatch | Durable Postgres state and outbox, systemd/Compose restart, readiness checks; HA as later work. |

---

## 13. Migration and rollout strategy

1. **Build alongside, not on top.** Keep the Python backend and Grafana assets untouched as reference. Develop the Rust platform in the new root.
2. **Verify parity in the local stack.** Publish captured legacy payloads, compare Influx output, render existing dashboards, validate the weekly report dataset.
3. **Pilot backend cutover.** Point a non-production broker/Influx profile at the new backend; keep Python stopped or running only as documented fallback. Configure real production connections through the UI, not `.env`.
4. **Flash Gateway 2 v2 via USB** at one canary site. Keep legacy publish topics enabled; verify telemetry parity and status in the UI. Do not deploy OTA to gateways until G2 v2 is proven stable.
5. **Flash Gateway 1 v2 via USB**; verify serial framing, relay, and legacy fallback behavior.
6. **Flash panel node v2 and alert nodes v2 via USB**; enroll unique node IDs/MACs; verify config and OTA readiness on HIL.
7. **Run R2→R4 canaries**, then staged fleet rollout. Roll back to the Python backend if needed: it still consumes the legacy topics published by G2 v2, provided those topics remain enabled.

---

## 14. Open decisions for the owner

| # | Decision | Recommended default | Why it matters |
|---|---|---|---|
| 1 | Place the new platform in a sibling `power-monitoring-rust/` root, or replace the existing backend directory? | Sibling root; keep legacy untouched | The legacy tree is currently untracked vs `HEAD`; avoid destructive changes and keep a rollback path. |
| 2 | For battery alert nodes, accept wake-window OTA with battery threshold and alert preemption, or mark them USB-only in the first release? | Build wake-window OTA, gate it per node; allow disabling per site | This is the main feasibility/safety trade-off; both require a one-time USB flash of v2 base firmware. |
| 3 | Is local RBAC login sufficient for v1, or is JURU/PLN SSO required? | Local RBAC for v1; design auth boundary for later SSO | Changes auth scope and test setup. |
| 4 | Exact hardware profiles (ESP32 module, flash size, partition table, board revision, Secure Boot feasibility) and availability of HIL units? | Confirm before R2/R4 acceptance | Node/gateway OTA partitions and image sizes depend on real flash layouts. |
| 5 | Is weekly Google Sheets export still used? Confirm UI language (Bahasa Indonesia default) and whether production uses the bundled Mosquitto/InfluxDB or external services. | XLSX + dashboard parity in R1; Google Sheets optional R5; Compose stack for test | Prevents building unused integrations or wrong deployment assumptions. |

---

## 15. Definition of success

The PRD is satisfied when:

- A fresh Docker deployment runs the Rust backend, ingests legacy and v2 telemetry, and the existing Grafana dashboards render correctly.
- An admin can test and switch MQTT and InfluxDB profiles and manage buckets from the UI without editing files, restarting the service, exposing secrets, or losing buffered data.
- Gateway pairs and nodes appear with trustworthy state, config revisions, and firmware versions; approved settings apply with ACK and rollback on failure.
- A signed firmware update can be deployed and verified for Gateway 2, Gateway 1, a panel node, and a battery alert node on HIL hardware, including rejected-image, interrupted-transfer, alert-preemption, and rollback cases.
- Any coding agent can start at `AGENTS.md`, follow the task router for a capability, and reach the exact files, functions, protocol sides, and tests without reading the whole repository; CI keeps that map truthful.

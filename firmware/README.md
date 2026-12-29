# Firmware v2 — Power Monitoring Platform

PlatformIO project for the four ESP32 device classes:

| Env | Device | Role |
|---|---|---|
| `gateway-uplink` | Gateway 2 (ESP32-ETH01) | Ethernet/WiFi, MQTT, HTTPS OTA initiator, UART relay manager |
| `gateway-radio` | Gateway 1 (ESP32 DevKit) | ESP-NOW collector/relay, framed UART, config/OTA relay |
| `node-panel` | Panel 3-phase node | DIRIS A-20 Modbus RTU → ESP-NOW telemetry + config/OTA receiver |
| `node-alert` | Alert Gedung node | PLN outage detector, deep sleep, battery, ESP-NOW alert + wake-window config/OTA |

> **One-time USB flash required.** The stock legacy firmware has no OTA
> receiver/dual-slot handling. Flash this v2 base firmware via USB once to every
> device; only later updates can use the OTA flow.

## Build

```bash
# PlatformIO Core 6.x; from power-monitoring-rust/firmware
pio run                              # builds all four envs
pio run -e gateway-uplink            # single env
pio run -e gateway-radio -t upload   # flash via USB (adjust upload_port / board)
```

Outputs: `.pio/build/<env>/firmware.bin` and a copy under `firmware/build/`
(git-ignored) named `<env>-2.0.0.bin`.

The `default_envs` in `platformio.ini` builds all four environments. The build
uses `espressif32@6.9.0` (Arduino ESP32 2.0.17), `ArduinoJson`, `PubSubClient`,
`ModbusMaster`, and vendored `ed25519-donna` in `lib/ed25519-donna/`.

### Partition layout

`partitions_ota.csv` (4 MB flash): NVS 20 KB, otadata 8 KB, `app0`/`app1`
1,920 KB each, spiffs 192 KB. All four v2.0.0 images fit (G2 is the largest at
~1.03 MB; see build output for RAM/Flash usage). The bootloader's default
rollback support is used: a new slot must pass trial boot/confirmation or the
bootloader returns to the previous slot.

### Real app descriptor override

The prebuilt Arduino SDK embeds an `esp_app_desc` naming "arduino-lib-builder".
`shared/include/app_desc.hpp` defines a strong `esp_app_desc` in `.rodata_desc`
with the real `FW_VERSION` (`2.0.0`) and `FW_PROJECT_NAME`
(`gateway-uplink`, `gateway-radio`, `node-panel`, `node-alert`). Linker flag
`-Wl,--allow-multiple-definition` is required because the SDK archive still
pulls its object for other functions; our definition appears first and wins.
The backend image validator confirmed all four compiled bins (magic, chip id,
embedded version/project).

## Wiring summary

- **Gateway 2 ↔ Gateway 1 UART2:** G2 RX GPIO5 / TX GPIO17; G1 RX GPIO16 / TX
  GPIO17; common GND; 115200 8N1. USB serial (UART0) remains 115200 for logs and
  local provisioning.
- **Gateway 2 Ethernet (ESP32-ETH01):** LAN8720, PHY addr 1, power GPIO16, MDC
  GPIO23, MDIO GPIO18, clock GPIO0 input. DHCP only in v2.0; WiFi backup uses
  provisioned SSID/password.
- **Panel node Modbus:** TX GPIO19, RX GPIO18, DE/RE GPIO4, 9600 8N1, DIRIS
  A-20 slave ID from config (default 5). ESP-NOW channel 1 (compile-time).
- **Alert node:** relay detect GPIO4 (LOW = PLN ON, HIGH = OFF, `INPUT_PULLUP`,
  ext0 deep-sleep wake on opposite level), battery ADC GPIO32 (10k+10k divider),
  ESP-NOW channel 1.

## Local USB provisioning

All provisioning lines are single-line JSON at 115200 baud on USB serial.

### Gateway 2
Wait for boot log, then send (examples):

```json
{"cmd":"provision","site":"site-1","gateway":"gw-1","mqtt_host":"192.168.10.50","mqtt_port":8883,"mqtt_tls":true,"mqtt_username":"gw-site-1","mqtt_password":"secret","mqtt_client_id":"gw-site-1-01","root_ca":"-----BEGIN CERTIFICATE-----\n...","wifi_ssid":"BackupWiFi","wifi_password":"secret"}
```

`{"cmd":"show"}` prints the stored config; `{"cmd":"factory_reset"}` clears NVS;
`{"cmd":"reboot"}` restarts. Network interface/DHCP settings are not applied
remotely. For production MQTT/TLS and HTTPS artifacts, provision `root_ca`;
without it TLS connections are rejected (lab builds may define
`-DPM_INSECURE_TLS`, never for production). Device MQTT credentials must match
the broker ACL for its own `pm/<site>/<gateway>/#` subtree + legacy publish
topics if used.

### Gateway 1
No mandatory provisioning: UART pins, ESP-NOW channel 1 and default node
registry (legacy placeholder MACs `AA:BB:CC:00:00:01..03` → `PANEL-01`,
`GEDUNG_A`, `GEDUNG_B`) are compiled in. Unknown ESP-NOW senders are learned
by their real station MAC on first telemetry. OTA/config for nodes requires the
backend inventory `nodes.mac` to match the real ESP32 station MAC (update the
inventory row for HIL; an enrollment UI/API is still R4 work).

### Panel node
Within ~1.2 s of boot, send:

```json
{"cmd":"provision","panel_id":2,"node_id":"PANEL-02","g1_mac":"80:F3:DA:AC:F3:F0"}
```

The G1 MAC must be the real station MAC of the Gateway 1 board (the legacy
value above is only a default for existing installations). Each panel node must
have a unique 16-bit `panel_id` (1–65535) and matching unique `node_id`
(e.g. `PANEL-02` … `PANEL-11`); the 126-byte ESP-NOW payload carries
`panel_id`, and Gateway 1 derives `PANEL-XX` node identity from it for unknown
MACs, includes `node_id` in telemetry JSON, and reports every panel in status.
Enroll each physical node in the backend with its real station MAC and the same
`node_id`; the backend writes `panel_data_v2` tags `site`, `gateway`, `panel`.
Gateway 2 MQTT buffer is raised to 8192 bytes for multi-node status payloads.
Up to 20 ESP-NOW peers are supported per Gateway 1; use additional gateway pairs
(up to 5 total Gateway 2) for coverage or larger fleets.

### Alert node
Within ~1.2 s of boot, send:

```json
{"cmd":"provision","node_id":"GEDUNG_B","g1_mac":"80:F3:DA:AC:F3:F0"}
```

Default node ID is `GEDUNG_A` (env `node-alert`, `-DPM_DEFAULT_NODE_ID`). Build
a second image for Gedung B with `-DPM_DEFAULT_NODE_ID=\"GEDUNG_B\"` or provision
it via serial. Each node needs its own unique ID and real MAC in the backend.

## OTA keys and security

- Default build pins the **development** public key `dev-1`:
  `ea4a6c63e29c520abef5507b132ec5f9954776aebebe7b92421eea691446d22c`
  (matches backend default seed `07…07` when `OTA_SIGNING_KEY` is unset).
- Production: generate an Ed25519 key pair (`powerd mock-image`/`print-ota-pubkey`
  helper or your KMS), set the 64-hex seed in `OTA_SIGNING_KEY`, compile firmware
  with `-DOTA_PUBLIC_KEY_HEX=\"<public key hex>\"` and `OTA_KEY_ID`.
- Manifest verification happens on G2/G1/nodes with `ed25519-donna`
  (`ED25519_REFHASH` pure C SHA-512; verify-only). The C verifier was checked
  against a Rust-signed vector. SHA-256 is checked over the full streamed image
  before `Update.end(true)`.
- **Not yet production-hardened:** Secure Boot v2 + flash encryption eFuse
  provisioning, encrypted/authenticated ESP-NOW command transport, and
  per-node command keys. These are R5 gates in `prd.md`. Do not expose devices
  to untrusted radio environments before that hardening.

## Config domains enforced by firmware

- G2 remote (`cmd/config` for `gateway-uplink`): MQTT host/port/TLS/credentials/
  client ID, legacy topics, NTP servers, status interval, buffer limit,
  maintenance reboot interval, log level, root CA (via API/provisioning; not in
  UI form). Connectivity-affecting changes use two-phase apply: ACK `delivered`,
  persist LKG + trial marker, reconnect; success reports `applied`, failure
  within 90 s restores LKG and reports `rolled_back`.
- G1 remote (`gateway-radio`): forward flags, peer allowlist (add-only peers),
  max node queue, reboot interval, log level.
- Nodes: see `protocol/espnow-ota.md`. Alert-node config is kept pending by G1
  until the next wake window; backend assignment stays `delivered` until ACK.
- Rejected remotely in v2.0: ESP-NOW channel, UART baud, node ID/MAC, Ethernet
  static/DHCP mode and WiFi credentials (local USB provisioning only).

## OTA behavior in firmware

- **Multi-panel identity:** stock v2.0.0 panel builds default to `panel_id=1` / `PANEL-01`; provision a unique `panel_id` + `node_id` via USB serial before enrollment. `panel_id` is stored in NVS; the 126-byte payload remains wire-compatible.
- **G2 direct:** verify manifest → HTTP(S) download with streaming `Update.write`
  + SHA-256 → `Update.end(true)` → NVS trial record → reboot. On boot, health =
  network + MQTT + G1 link seen; then `esp_ota_mark_app_valid_cancel_rollback()`
  and `healthy` progress. If health fails within 35 s it calls
  `esp_ota_mark_app_invalid_rollback_and_reboot()`; if the bootloader rolled back,
  the old firmware reports `rolled_back`.
- **G1 via G2 relay:** verify manifest → `Update` on inactive slot per chunk →
  SHA-256/`Update.end` → NVS trial → reboot → post-boot `OTA_RESULT` healthy or
  rolled_back (sent multiple times).
- **Nodes via G2→G1:** verify signed manifest from fragmented metadata → stream
  inactive slot with per-chunk ACK → verify hash → NVS trial → reboot → result.
- **Alert node preemption:** while awake, relay GPIO4 is checked continuously.
  On status change the node aborts the inactive slot, sends the alert first and
  emits `queued/preempted_by_alert`; backend returns the job to `queued`.
- **Battery/awake gate:** G1 starts alert-node OTA only when heard within 3.5 s
  and last battery ≥ 35% (or the node's configured `battery_min_percent`).
  Alert node stays 6 s awake after each wake to listen for OTA/config; once OTA
  starts it extends up to `ota_window_secs` (default 600 s). Backend releases a
  queued alert-node OTA job immediately when an alert arrives from that node.

## Limitations / HIL checklist

Compiled and simulator-verified; **not yet flashed on physical hardware** in
this workspace. Before production acceptance:

1. Flash each image via USB, confirm boot logs, partition table and app
   descriptor (`esptool image_info`).
2. Verify G2 Ethernet DHCP + MQTT/TLS with provisioned root CA and per-gateway
   ACL; test broker change rollback (including 90 s timeout and LKG reconnect).
3. Verify UART framing with injected noise/disconnects; G1↔G2 alert priority
   under saturating relay; G1 self-OTA reboot/confirm/rollback; power loss during
   write.
4. Verify node config + OTA on panel, including Modbus sampling pause/restore and
   full-image hash; measure real throughput.
5. Alert node: measure battery drain per wake/listen window and OTA; verify
   outage-edge preemption sends alert first and job returns `queued`; verify
   low-battery deferral and deep-sleep rollback reporting.
6. Confirm Secure Boot v2 + flash encryption + authenticated ESP-NOW before
   field deployment.

Known v2.0 firmware limits: stop-and-wait chunks (no windowing); G2 Ethernet is
DHCP only; no static-IP runtime apply; G1 holds a single pending node config at
a time; G1 node registry defaults to legacy IDs and relies on real MAC matching
in backend inventory for OTA/config; ESP-NOW peer commands are not encrypted yet.

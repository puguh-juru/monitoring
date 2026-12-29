# Protocol index

The backend, simulator, and firmware share three wire contracts. Machine-readable
constants live in `crates/power-core/src/{topic,protocol,ota}.rs`; firmware
mirrors them in `firmware/shared/include/*.hpp`.

## 1. MQTT topics

Legacy topics (still subscribed and mapped to the same Influx fields):

| Topic | Direction | Payload |
|---|---|---|
| `power meter/data` | gateway → backend | DIRIS A-20 JSON (legacy shape) |
| `alert pemadaman/gedung` | gateway → backend | outage alert JSON (legacy shape) |

Canonical v2 topics (`pm/<site>/<gateway>/...`):

| Suffix | Direction | Payload |
|---|---|---|
| `telemetry` | gateway → backend | Panel JSON + `gateway_ts`, `gateway_id`, `node_mac`, `node_id` |
| `alert` | gateway → backend | `{device,node,node_id,node_mac,status,power_status,battery_percent,gateway_ts}` |
| `status` | gateway → backend | Heartbeat/state + `radio` + `nodes[]` (retained, LWT `{online:false}`) |
| `event` | gateway → backend | Lifecycle events; `{type:"ota_awake",node_id}` releases queued alert-node OTA |
| `config/ack` | gateway → backend | `{assignment_id,target_kind,target_id,revision,nonce,status,reason?}` |
| `ota/progress` | gateway → backend | `{job_id,state,progress,bytes_done,bytes_total,error?,reason?}` |
| `cmd/config` | backend → gateway | `{assignment_id,target_kind,target_id,target_name,target_mac,node_id,revision,nonce,config}` |
| `cmd/ota` | backend → gateway | `{job_id,artifact_id,kind,target_kind,target_id,target_name,target_mac,node_id,version,version_code,manifest,signature,public_key,url,expires_at,attempt}` |
| `cmd/reboot` | backend → gateway | controlled reboot request (blocked while busy in firmware) |

- Backend subscriptions: `pm/+/+/telemetry`, `alert`, `status`, `event`, `config/ack`,
  `ota/progress` plus the two legacy literal topics.
- ACLs: backend reads only events + writes only `cmd/*`; each gateway should have
  credentials restricted to its own `pm/<site>/<gateway>/#`. Test ACLs are in
  `deploy/mosquitto/acl_file`.

### Config states

`pending → delivered → applied | rejected | rolled_back | expired` (backend);
device ACKs use `delivered`, `applied`, `rejected`, `rolled_back`.

### OTA job states

`queued → offered → downloading → transferring → verifying → rebooting → trial → healthy`
with branches `rolling_back → rolled_back`, `failed`, `canceled`, `expired`, and
deferral back to `queued` for `device_asleep`, `battery_low`, `outside_window`,
`preempted_by_alert`, `gateway_busy`, `gateway_offline`.

## 2. Serial protocol v2

See [serial-v2.md](serial-v2.md).

## 3. ESP-NOW OTA/config relay

See [espnow-ota.md](espnow-ota.md).

## 3b. InfluxDB measurement schema (multi-panel)

- **`panel_data_v2`** (authoritative multi-panel telemetry, same bucket):
  - tags: `site=<site slug>`, `gateway=<gateway/pair slug>`, `panel=<panel node_id, e.g. PANEL-05>`
  - fields: identical to legacy `panel_data` (`panel_id`, `message_id`, device metrics,
    `device`, `node_mac`, `gateway_id`, optional `device_uptime_ms`); timestamp ns.
  - Every query in the multi-panel Grafana dashboard filters `r.site == "${site}" and
    r.panel == "${panel}"` and reads `panel_data_v2`.
- **`panel_data`** (legacy compatibility): same fields, no tags, dual-written while
  setting `panel_dual_write` != `false`. With multiple panels writing the same
  timestamp, untagged points overwrite each other; use v2 for panel-accurate data
  and disable dual-write after old dashboards are migrated.
- **Backfill**: `powerd backfill-panel-v2 --site S --gateway G --panel P [--start -30d] [--bucket B]`
  runs Flux `from(panel_data) |> set(tags) |> to(bucket, tagColumns:[site,gateway,panel])`.
  Numeric measurement fields and tags are copied; legacy string fields (`device`)
  are not carried by Flux `to()`.
- **`alert_data`** remains building-level (`GEDUNG_A/B`) and is unchanged; per-panel
  outage events in reports still use building alert data.

## 4. OTA manifest and image validation

`OtaManifest` canonical JSON (field order fixed, no whitespace):

```json
{"manifest_version":1,"artifact_id":"<uuid>","kind":"node-panel","version":"2.0.0","version_code":20000,"hardware_model":"esp32","hardware_revision":null,"anti_rollback":20000,"size":829072,"sha256":"<64 hex>","key_id":"dev-1"}
```

Signed with Ed25519 over those exact UTF-8 bytes. Devices pin the public key
(`OTA_PUBLIC_KEY_HEX`, default is the development key `dev-1`). Verification
checks signature, pinned key, kind, hardware model, version floor, anti-rollback
floor and size before downloading or switching slots.

The backend additionally validates raw ESP-IDF images before release:

- byte 0 = `0xE9`, plausible segment count;
- chip id at bytes 12–13 matches chosen hardware model;
- `esp_app_desc_t` magic `0xABCD5432` at offset 32, with embedded `version` and
  `project_name`. Firmware overrides the SDK's generic descriptor in
  `shared/include/app_desc.hpp`; PlatformIO builds produce version `2.0.0` and
  project names `gateway-uplink`, `gateway-radio`, `node-panel`, `node-alert`.

The C verifier (`ed25519-donna`, `ED25519_REFHASH`, verify-only) was checked
against a Rust-generated manifest/signature vector (see
`crates/power-core/examples/manifest_vector.rs`).

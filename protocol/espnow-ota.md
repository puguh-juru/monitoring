# ESP-NOW OTA & config relay (Gateway 1 ↔ nodes)

ESP-NOW application payload limit is 250 bytes. Header (14 bytes, little-endian,
packed) is followed by up to 200 bytes of data:

```c
struct EspNowOtaHeader {
  uint32_t magic;   // 0x4F544132 ("OTA2")
  uint8_t  type;    // EN_OTA_META=1, EN_OTA_DATA=2, EN_OTA_END=3,
                    // EN_OTA_ACK=4, EN_OTA_RESULT=5, EN_CONFIG=6
  uint8_t  flags;   // 0x01 OK, 0x02 NACK, 0x04 LAST fragment
  uint16_t seq;     // fragment/chunk index (data chunks are 0-based)
  uint32_t total;   // total metadata bytes or image size
  uint16_t len;     // payload length (<= 200)
};
```

Header definitions: `firmware/shared/include/espnow_ota.hpp`. Receiver:
`firmware/shared/include/node_ota.hpp` (`NodeOtaReceiver`).

## Metadata (`EN_OTA_META`)

Sent first, fragmented at 200 bytes:

```json
{"job_id":"<uuid>","kind":"node-panel|node-alert","manifest_json":"<canonical manifest>","signature":"<128 hex>","public_key":"<64 hex>"}
```

- `seq` starts at 0 and increments; each fragment is ACKed by the node
  (`EN_OTA_ACK` with the same seq, flags OK/NACK).
- On the LAST fragment the node reassembles, verifies the manifest with the
  pinned key (`verifyManifest`), checks kind, version/anti-rollback floors and
  `ota_enabled`, then calls `Update.begin(manifest.size)`.
- Rejection NACKs the last fragment and sends `EN_OTA_RESULT {state:"failed", error}`.

## Image (`EN_OTA_DATA`)

- `seq` = 0-based chunk index, payload ≤ 192 bytes; `total` = image size.
- Node accepts only the expected next chunk; retransmitted older chunks are
  ACKed without rewriting (lost ACK case); gaps NACK.
- Each chunk is written to the inactive OTA slot and hashed incrementally with
  mbedTLS SHA-256, then ACKed after flash write completes.
- G1 waits for ACK per chunk, retries up to 5 times, and forwards NACK/failure
  as `OTA_RESULT`.

## Finish (`EN_OTA_END`)

- Node verifies byte count + SHA-256 against the signed manifest, calls
  `Update.end(true)`, persists an NVS trial record
  `{job_id, version, version_code}`, ACKs with `seq=0xFFFF, flags=OK`, waits
  120 ms and reboots into the trial slot.
- G1 waits for the ACK and then for an asynchronous `EN_OTA_RESULT` from the
  rebooted node (within the backend's 600 s node timeout).
- On first boot, the node compares its compiled firmware with the trial record:
  - matches → `esp_ota_mark_app_valid_cancel_rollback()`, sends `healthy`;
  - differs (bootloader rolled back) → sends `rolled_back` / `trial_failed`.
- Result frames are sent multiple times and forwarded by G1 as `OTA_RESULT`.

## Alert-node power events

While awake and receiving, the alert node polls relay detect GPIO4 between
chunks. If the PLN status changes:

1. `Update.abort()` leaves the inactive slot incomplete;
2. `abortForPreemption("preempted_by_alert")` sends `EN_OTA_RESULT state:"queued"`;
3. the node immediately sends the legacy 21-byte alert packet (twice);
4. G1 clears its OTA session when it sees the queued result, forwards it to G2,
   and the backend returns the job to `queued` (`preempted_by_alert`).

G1 also refuses to start node OTA when the alert node has not been heard within
3.5 s (`device_asleep`), or when the last reported battery is below the node's
`battery_min_percent` (default 35%, `battery_low`).

## Config (`EN_CONFIG`)

The backend `cmd/config` JSON is fragmented into `EN_CONFIG` frames (same 200-byte
fragmentation and ACK pattern). The node validates `target_kind`, applies only
safe fields into its NVS config, increments `config_revision`, sends ACK for
the fragments and emits an `EN_OTA_RESULT` packet whose payload has
`type:"config_ack"` and the same fields as a backend config ACK. G1 translates
that into `FRAME_CONFIG_ACK` toward G2.

Node-side safe fields:

- `node-panel`: `cadence_secs` (1–300), `modbus_slave_id` (1–247), `ota_enabled`, `log_level`.
- `node-alert`: `debounce_ms` (100–10000), `backup_wake_secs` (60–3600),
  `retry_wake_secs` (10–600), `battery_min_percent` (10–100), `ota_window_secs`
  (60–1800), `ota_enabled`, `log_level`.

Local-only fields (`node_id`, `mac`, `node_mac`, `espnow_channel`, `uart_baud`)
are rejected remotely.

## Limits and HIL items

- v2.0 uses stop-and-wait chunk ACKs; no windowing yet.
- ESP-NOW peers are added without encryption/authentication in this bring-up
  version; security relies on signed manifests + local-only identity/enrollment
  and production peer allowlists. Per-node command authentication and encrypted
  ESP-NOW are planned hardening items before untrusted-network deployment.
- Real throughput, range, battery drain and rollback timing must be measured on
  hardware (HIL); simulator runs do not validate flash/brown-out behaviour.

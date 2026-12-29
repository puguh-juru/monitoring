# Serial protocol v2 — Gateway 2 ↔ Gateway 1

UART2, 115200 baud, 8N1.

| Signal | Gateway 2 (ESP32-ETH01) | Gateway 1 (ESP32 DevKit) |
|---|---|---|
| TX | GPIO17 → G1 RX | GPIO17 → G2 RX |
| RX | GPIO5 ← G1 TX | GPIO16 ← G2 TX |
| GND | common ground required | common ground required |

USB serial (UART0) stays at 115200 for logs and local provisioning.

## Frame

Before COBS:

```
version(1)=2 | kind(1) | flags(1) | seq(2 LE) | ack(2 LE) | len(2 LE) | payload(len) | crc32(4 LE)
```

- `crc32` is IEEE 802.3 (reflected polynomial `0xEDB88320`, init/xorout `0xFFFFFFFF`) over all preceding bytes.
- Frame is COBS-encoded and terminated by one `0x00` delimiter. Max payload 4096 bytes.
- Flags: `0x01 ACK_REQUIRED`, `0x02 RETRANSMIT`, `0x04 PRIORITY`.
- Decoder skips garbage until the next `0x00`, NACKs/retries at session layer, and counts corrupt/oversized frames.

Frame kinds (1–13):

| # | Name | Direction | Payload |
|---|---|---|---|
| 1 | `HELLO` | both | JSON role/firmware/capabilities |
| 2 | `TELEMETRY_JSON` | G1 → G2 | DIRIS JSON (legacy field names) |
| 3 | `ALERT` | G1 → G2 | alert JSON (legacy field names) |
| 4 | `STATUS` | G1 → G2 | radio status + `nodes[]` inventory |
| 5 | `CONFIG` | G2 → G1 | backend `cmd/config` payload verbatim |
| 6 | `CONFIG_ACK` | G1 → G2 | backend `config/ack` payload verbatim |
| 7 | `OTA_BEGIN` | G2 → G1 | `{job_id,target_kind,target_id,target_name,target_mac,node_id,version,size,sha256,manifest_json,signature,public_key}` |
| 8 | `OTA_CHUNK` | G2 → G1 | raw image bytes (320 B), `seq` = 1-based chunk number |
| 9 | `OTA_ACK` | G1 → G2 | `ack` = chunk seq, `payload[0]` = 0 OK / 1 NACK, optional reason text |
| 10 | `OTA_END` | G2 → G1 | empty, `ack` = 0 |
| 11 | `OTA_RESULT` | G1 → G2 | JSON `{job_id,state,progress?,bytes_done?,bytes_total?,version?,version_code?,error?,reason?}` |
| 12 | `HEARTBEAT` | both | empty, `ack` = heartbeat seq (G1 ACKs G2 heartbeat) |
| 13 | `EVENT` | G1 → G2 | JSON lifecycle event |

### Priority

Alerts (`ALERT`/priority 0) are always forwarded before telemetry; telemetry is
queued in a bounded ring when MQTT is down and alerts have their own lane so
they cannot be dropped behind telemetry. Config/OTA traffic uses stop-and-wait
ACKs (v2.0) to keep RAM usage low on G1/nodes; chunking and ACK semantics allow
windowing to be added without a format change.

### G2 → G1 OTA relay

1. G2 verifies the Ed25519 manifest as a bridge, fetches the artifact over HTTP(S),
   and sends `OTA_BEGIN`.
2. G1 verifies the manifest for the target, then ACKs `ota_ack(seq=0, OK)`.
   For an alert node that is asleep/low battery it instead emits `OTA_RESULT`
   with `state:"queued"` and reason `device_asleep`/`battery_low`; G2 stops
   immediately because `waitRelayAck` observes the result for the active job.
3. G2 sends `OTA_CHUNK(seq=1..N)` and waits for `OTA_ACK(seq, status)`, retrying up
   to 5 times per chunk. Gateway 1 either writes its own inactive OTA slot
   (`gateway-radio`) or forwards the chunk to the target node over ESP-NOW.
4. G2 sends `OTA_END`, then waits for `OTA_RESULT`:
   - `gateway-radio`: up to 90 s (includes G1 reboot and post-boot result frames);
   - nodes: up to 600 s (the node sends its trial-boot result after reboot).

`OTA_RESULT` from G1 is also forwarded asynchronously if it arrives outside an
active relay (e.g. delayed node result). Duplicate result frames are harmless:
the backend ignores transitions from terminal OTA states.

### Config relay

- `gateway-radio`: G1 validates, persists (NVS) and emits `CONFIG_ACK`.
- nodes: G1 fragments the `cmd/config` JSON into ESP-NOW `EN_CONFIG` packets;
  the node validates/apply and emits a `config_ack` result, which G1 forwards as
  `CONFIG_ACK`. If the alert node is asleep, G1 keeps one pending node config in
  RAM and delivers it during the next wake window; the backend keeps the
  assignment `delivered` because no terminal ACK was sent.

### Local-only fields

ESP-NOW channel and UART baud are compile-time/local-provisioning-only. Backend
and firmware reject `espnow_channel`, `uart_baud`, `node_id`, `mac`,
`gateway_mac` and network-interface/WiFi fields in remote config assignments.

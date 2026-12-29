// Gateway 1 (radio): ESP-NOW collector/relay + framed UART bridge + config/OTA relay.
// Target: ESP32 DevKit, PlatformIO env:gateway-radio.
//
// UART2 pins: RX=GPIO16 (from G2 TX), TX=GPIO17 (to G2 RX), 115200 8N1.
// ESP-NOW channel is compile-time/local-provisioning-only in v2.0.
#include <Arduino.h>
#include <WiFi.h>
#include <esp_now.h>
#include <esp_wifi.h>
#include <Preferences.h>
#include <Update.h>
#include <esp_ota_ops.h>
#include <ArduinoJson.h>
#include <mbedtls/sha256.h>
#include <freertos/FreeRTOS.h>
#include <freertos/queue.h>
#include "app_desc.hpp"
#include "protocol.hpp"
#include "ota_verify.hpp"
#include "espnow_ota.hpp"

#ifndef PM_ESPNOW_CHANNEL
#define PM_ESPNOW_CHANNEL 1
#endif

static const int PIN_UART_RX = 16;
static const int PIN_UART_TX = 17;
static const size_t DIRIS_DATA_SIZE = 126;
static const size_t ALERT_DATA_SIZE = 21;

HardwareSerial G2Uart(2);
Preferences prefs;
pmp::StreamDecoder g2Decoder;

#pragma pack(push, 1)
struct ModbusData {
  uint16_t header; uint16_t panel_id; uint32_t message_id; uint32_t timestamp;
  int32_t v12, v23, v31; int32_t v1, v2, v3; int32_t freq;
  int32_t i1, i2, i3, i_n; int32_t kw_total, kvar_total, kva_total;
  int32_t kw_l1, kw_l2, kw_l3; int32_t pf_total;
  int32_t thd_v12, thd_v23, thd_v31; int32_t thd_v1, thd_v2, thd_v3;
  int32_t thd_i1, thd_i2, thd_i3; int32_t kwh_total; uint16_t checksum;
};
struct AlertData { char nodeID[12]; uint8_t powerStatus; float batteryPercent; uint32_t timestamp; };
#pragma pack(pop)
static_assert(sizeof(ModbusData) == DIRIS_DATA_SIZE, "ModbusData must be 126 bytes");
static_assert(sizeof(AlertData) == ALERT_DATA_SIZE, "AlertData must be 21 bytes");

struct RawPacket { uint8_t mac[6]; uint16_t len; uint8_t data[250]; };
QueueHandle_t espNowQueue = nullptr;

struct NodeRec {
  uint8_t mac[6];
  String macStr;
  String nodeId;
  String kind;  // node-panel / node-alert
  String name;
  uint32_t lastSeenMs = 0;
  float battery = -1;
  uint16_t panelId = 0;
  String firmwareVersion = "2.0.0";
  uint32_t firmwareCode = 20000;
  uint32_t configRevision = 0;
  bool everSeen = false;
};
std::vector<NodeRec> nodes;

struct RadioConfig {
  bool forwardTelemetry = true;
  bool forwardAlerts = true;
  uint32_t rebootHours = 168;
  uint16_t maxNodeQueue = 64;
  String logLevel = "info";
  uint32_t configRevision = 0;
};
RadioConfig cfg;

uint32_t bootMs = 0;
uint32_t lastStatusMs = 0;
uint32_t lastHeartbeatMs = 0;
uint16_t txSeq = 1;
bool g2Seen = false;
uint32_t lastG2SeenMs = 0;

// ESP-NOW OTA wait state.
volatile int nodeAckSeq = -1;
volatile uint8_t nodeAckFlags = 0;
volatile uint32_t nodeAckMs = 0;
char nodeAckMac[6] = {0};

// G1 OTA session (either self or node relay).
enum OtaMode { OTA_NONE = 0, OTA_SELF = 1, OTA_NODE = 2 };
OtaMode otaMode = OTA_NONE;
bool nodeConfigWait = false;
String pendingNodeCfgJson;  // delivered at the target node's next wake window
String otaJobId;
String otaTargetKind;
pmp::OtaInfo otaInfo;
NodeRec* otaNode = nullptr;
mbedtls_sha256_context selfSha;
size_t selfDone = 0;
uint32_t selfLastPctMs = 0;
String g1PendingResult;
uint32_t g1ResultSendsLeft = 0;
uint32_t lastResultSendMs = 0;

static String macToString(const uint8_t* mac) {
  char b[18];
  snprintf(b, sizeof(b), "%02X:%02X:%02X:%02X:%02X:%02X", mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]);
  return String(b);
}
static bool parseMac(const String& s, uint8_t out[6]) {
  int v[6];
  if (sscanf(s.c_str(), "%x:%x:%x:%x:%x:%x", &v[0], &v[1], &v[2], &v[3], &v[4], &v[5]) != 6) return false;
  for (int i = 0; i < 6; ++i) out[i] = (uint8_t)v[i];
  return true;
}
static uint16_t legacyCrc16(const uint8_t* data, size_t len) {
  uint16_t crc = 0xFFFF;
  for (size_t i = 0; i < len; ++i) {
    crc ^= data[i];
    for (uint8_t j = 0; j < 8; ++j) crc = (crc & 1) ? ((crc >> 1) ^ 0xA001) : (crc >> 1);
  }
  return crc;
}

// ============================================================================
// Config / NVS
// ============================================================================
static bool loadConfig() {
  String s = prefs.getString("radio_cfg", "");
  if (s.isEmpty()) return false;
  JsonDocument d;
  if (deserializeJson(d, s)) return false;
  cfg.forwardTelemetry = d["forward_telemetry"] | cfg.forwardTelemetry;
  cfg.forwardAlerts = d["forward_alerts"] | cfg.forwardAlerts;
  cfg.rebootHours = d["reboot_interval_hours"] | cfg.rebootHours;
  cfg.maxNodeQueue = d["max_node_queue"] | cfg.maxNodeQueue;
  cfg.logLevel = d["log_level"] | cfg.logLevel;
  cfg.configRevision = d["config_revision"] | cfg.configRevision;
  return true;
}
static bool saveConfig() {
  JsonDocument d;
  d["forward_telemetry"] = cfg.forwardTelemetry;
  d["forward_alerts"] = cfg.forwardAlerts;
  d["reboot_interval_hours"] = cfg.rebootHours;
  d["max_node_queue"] = cfg.maxNodeQueue;
  d["log_level"] = cfg.logLevel;
  d["config_revision"] = cfg.configRevision;
  String s; serializeJson(d, s);
  return prefs.putString("radio_cfg", s.c_str()) > 0;
}

// ============================================================================
// ESP-NOW
// ============================================================================
static void addPeer(const uint8_t mac[6]) {
  if (esp_now_is_peer_exist(mac)) return;
  esp_now_peer_info_t peer;
  memset(&peer, 0, sizeof(peer));
  memcpy(peer.peer_addr, mac, 6);
  peer.channel = 0;
  peer.ifidx = WIFI_IF_STA;
  peer.encrypt = false;
  esp_now_add_peer(&peer);
}

static NodeRec* addNode(const uint8_t mac[6]) {
  NodeRec n;
  memcpy(n.mac, mac, 6);
  n.macStr = macToString(mac);
  n.nodeId = n.macStr;
  n.kind = "node-panel";
  n.name = n.macStr;
  nodes.push_back(n);
  addPeer(mac);
  return &nodes.back();
}

static NodeRec* findNode(uint8_t mac[6]) {
  for (auto& n : nodes) if (memcmp(n.mac, mac, 6) == 0) return &n;
  return nullptr;
}

static NodeRec* findNodeByTarget(const String& targetMac, const String& targetName, const String& targetNodeId, const String& kind) {
  uint8_t mac[6];
  if (!targetMac.isEmpty() && parseMac(targetMac, mac)) {
    NodeRec* n = findNode(mac);
    if (!n) { n = addNode(mac); n->kind = kind; if (!targetNodeId.isEmpty()) n->nodeId = targetNodeId; if (!targetName.isEmpty()) n->name = targetName; }
    return n;
  }
  String tn = targetName;
  tn.toLowerCase();
  for (auto& n : nodes) {
    if (!targetNodeId.isEmpty() && n.nodeId == targetNodeId) return &n;
    String nn = n.name; nn.toLowerCase();
    if (!tn.isEmpty() && (tn.indexOf(nn) >= 0 || nn.indexOf(tn) >= 0)) return &n;
    if (tn.indexOf("gedung a") >= 0 && n.nodeId == "GEDUNG_A") return &n;
    if (tn.indexOf("gedung b") >= 0 && n.nodeId == "GEDUNG_B") return &n;
    if (tn.indexOf("panel") >= 0 && n.kind == "node-panel") return &n;
  }
  return nullptr;
}

static bool sendEspNowRaw(const uint8_t mac[6], const uint8_t* data, size_t len) {
  return esp_now_send(mac, data, len) == ESP_OK;
}

static void onEspNowRecv(const uint8_t* mac, const uint8_t* data, int len) {
  if (len <= 0 || len > 250) return;
  RawPacket p;
  memcpy(p.mac, mac, 6);
  p.len = (uint16_t)len;
  memcpy(p.data, data, len);
  if (espNowQueue) xQueueSend(espNowQueue, &p, 0);
}

static std::vector<uint8_t> buildFrameBytes(uint8_t kind, uint16_t seq, const std::vector<uint8_t>& payload, uint8_t flags = 0, uint16_t ack = 0) {
  pmp::Frame f;
  f.kind = kind; f.seq = seq; f.ack = ack; f.flags = flags; f.payload = payload;
  std::vector<uint8_t> wire;
  pmp::encodeFrame(f, wire);
  return wire;
}
static void sendToG2Frame(uint8_t kind, uint16_t seq, const std::vector<uint8_t>& payload, uint8_t flags = 0, uint16_t ack = 0) {
  auto wire = buildFrameBytes(kind, seq, payload, flags, ack);
  G2Uart.write(wire.data(), wire.size());
}
static void sendJsonToG2(uint8_t kind, const String& json, uint16_t seq = 0, uint8_t flags = 0) {
  std::vector<uint8_t> p(json.begin(), json.end());
  sendToG2Frame(kind, seq, p, flags, 0);
}

static void sendNodeAck(const uint8_t mac[6], uint16_t seq, bool ok, const String& reason = "") {
  uint8_t buf[sizeof(pmp::EspNowOtaHeader) + pmp::EN_OTA_MAX_DATA];
  std::vector<uint8_t> payload(reason.begin(), reason.end());
  if (payload.size() > pmp::EN_OTA_MAX_DATA) payload.resize(pmp::EN_OTA_MAX_DATA);
  size_t n = pmp::buildEspNowOta(buf, sizeof(buf), pmp::EN_OTA_ACK, ok ? pmp::EN_FLAG_OK : pmp::EN_FLAG_NACK, seq, 0,
                                 payload.empty() ? nullptr : payload.data(), payload.size());
  if (n) sendEspNowRaw(mac, buf, n);
}

static void sendOtaResultToG2(const String& jobId, const char* state, const String& error = "", const String& reason = "") {
  JsonDocument d;
  d["job_id"] = jobId;
  d["state"] = state;
  d["progress"] = 0;
  if (error.length()) d["error"] = error;
  if (reason.length()) d["reason"] = reason;
  String s; serializeJson(d, s);
  sendJsonToG2(pmp::FRAME_OTA_RESULT, s);
  sendJsonToG2(pmp::FRAME_OTA_RESULT, s);  // duplicate survives a lost frame during reboot
  sendJsonToG2(pmp::FRAME_OTA_RESULT, s);
}

// ============================================================================
// ESP-NOW packet processing
// ============================================================================
static String buildPanelJson(const ModbusData& d, const String& macStr, const String& panelNodeId) {
  JsonDocument doc;
  doc["device"] = "DIRIS_A20";
  doc["panel_id"] = d.panel_id;
  doc["message_id"] = d.message_id;
  doc["timestamp"] = d.timestamp;
  doc["node_mac"] = macStr;
  doc["node_id"] = panelNodeId;
  JsonObject v = doc["voltage"].to<JsonObject>();
  v["v12"] = d.v12 / 10.0; v["v23"] = d.v23 / 10.0; v["v31"] = d.v31 / 10.0;
  v["v1"] = d.v1 / 10.0; v["v2"] = d.v2 / 10.0; v["v3"] = d.v3 / 10.0;
  doc["frequency"] = d.freq / 100.0;
  JsonObject c = doc["current"].to<JsonObject>();
  c["i1"] = d.i1 / 1000.0; c["i2"] = d.i2 / 1000.0; c["i3"] = d.i3 / 1000.0; c["in"] = d.i_n / 1000.0;
  JsonObject p = doc["power"].to<JsonObject>();
  p["total"] = d.kw_total / 10.0; p["kvar"] = d.kvar_total / 10.0; p["kva"] = d.kva_total / 10.0;
  p["l1"] = d.kw_l1 / 10.0; p["l2"] = d.kw_l2 / 10.0; p["l3"] = d.kw_l3 / 10.0;
  doc["pf"] = d.pf_total / 1000.0;
  JsonObject tv = doc["thd_voltage"].to<JsonObject>();
  tv["v12"] = d.thd_v12 / 10.0; tv["v23"] = d.thd_v23 / 10.0; tv["v31"] = d.thd_v31 / 10.0;
  tv["v1"] = d.thd_v1 / 10.0; tv["v2"] = d.thd_v2 / 10.0; tv["v3"] = d.thd_v3 / 10.0;
  JsonObject ti = doc["thd_current"].to<JsonObject>();
  ti["i1"] = d.thd_i1 / 10.0; ti["i2"] = d.thd_i2 / 10.0; ti["i3"] = d.thd_i3 / 10.0;
  doc["energy"] = d.kwh_total / 10.0;
  String s; serializeJson(doc, s);
  return s;
}

static void handleOtaAckFromNode(const uint8_t mac[6], const pmp::EspNowOtaHeader& h, const uint8_t* payload) {
  nodeAckSeq = (int)h.seq;
  nodeAckFlags = h.flags;
  memcpy(nodeAckMac, mac, 6);
  nodeAckMs = millis();
  (void)payload;
}

static void handleEspNowPacket(const RawPacket& p) {
  NodeRec* n = findNode((uint8_t*)p.mac);
  if (!n) {
    // Unknown source is learned by its real ESP-NOW MAC. The backend should be
    // updated with that MAC for OTA targeting; panel alerts use legacy IDs.
    n = addNode(p.mac);
    if (p.len == DIRIS_DATA_SIZE) {
      ModbusData probe;
      memcpy(&probe, p.data, sizeof(probe));
      uint16_t pid = probe.panel_id;
      n->kind = "node-panel";
      n->panelId = pid;
      char nb[24];
      if (pid >= 1 && pid <= 999) {
        snprintf(nb, sizeof(nb), "PANEL-%02u", (unsigned)pid);
        n->nodeId = nb;
        n->name = (pid == 1) ? "Panel DIRIS A-20" : String("Panel DIRIS A-20 #") + String(pid);
      } else {
        n->nodeId = "PANEL-" + n->macStr;
        n->name = "Panel " + n->macStr;
      }
    } else {
      n->kind = "node-alert"; n->name = "Alert " + n->macStr;
    }
  }
  n->lastSeenMs = millis();
  n->everSeen = true;

  if (p.len == DIRIS_DATA_SIZE) {
    ModbusData d;
    memcpy(&d, p.data, sizeof(d));
    uint16_t crc = legacyCrc16(p.data, sizeof(d) - 2);
    if (crc != d.checksum) { Serial.println("[ESPNOW] panel CRC mismatch"); return; }
    n->kind = "node-panel";
    n->panelId = d.panel_id;
    // Derive a unique node ID from the 16-bit panel_id in the legacy binary
    // payload unless the node was explicitly enrolled/provisioned by MAC.
    if (n->nodeId == n->macStr || n->nodeId.startsWith("PANEL-") == false) {
      if (d.panel_id >= 1 && d.panel_id <= 999) {
        char nb[24];
        snprintf(nb, sizeof(nb), "PANEL-%02u", (unsigned)d.panel_id);
        n->nodeId = nb;
        n->name = (d.panel_id == 1) ? "Panel DIRIS A-20" : String("Panel DIRIS A-20 #") + String(d.panel_id);
      }
    }
    if (cfg.forwardTelemetry) {
      String json = buildPanelJson(d, n->macStr, n->nodeId);
      sendJsonToG2(pmp::FRAME_TELEMETRY_JSON, json);
    }
    return;
  }
  if (p.len == ALERT_DATA_SIZE) {
    AlertData d;
    memcpy(&d, p.data, sizeof(d));
    d.nodeID[sizeof(d.nodeID) - 1] = '\0';
    if (d.powerStatus > 1) return;
    n->kind = "node-alert";
    n->battery = d.batteryPercent;
    if (strlen(d.nodeID) > 0) { n->nodeId = String(d.nodeID); if (n->name.startsWith("Alert ") == false) n->name = String("Alert ") + n->nodeId; }
    if (cfg.forwardAlerts) {
      JsonDocument doc;
      doc["device"] = "POWER_ALERT";
      doc["node"] = n->nodeId;
      doc["node_id"] = n->nodeId;
      doc["node_mac"] = n->macStr;
      doc["status"] = d.powerStatus == 1 ? "ON" : "OFF";
      doc["power_status"] = d.powerStatus;
      doc["battery_percent"] = d.batteryPercent;
      doc["timestamp"] = d.timestamp;
      String s; serializeJson(doc, s);
      sendJsonToG2(pmp::FRAME_ALERT, s);
    }
    return;
  }

  pmp::EspNowOtaHeader h;
  const uint8_t* payload = nullptr;
  if (pmp::parseEspNowOta(p.data, p.len, h, payload)) {
    if (h.type == pmp::EN_OTA_ACK) {
      handleOtaAckFromNode(p.mac, h, payload);
    } else if (h.type == pmp::EN_OTA_RESULT) {
      String json;
      json.reserve(h.len);
      for (uint16_t i = 0; i < h.len; ++i) json += (char)payload[i];
      JsonDocument d;
      if (!deserializeJson(d, json)) {
        String msgType = d["type"] | "";
        if (msgType == "config_ack") {
          // Node config acknowledgement is relayed as a normal config ACK frame.
          sendJsonToG2(pmp::FRAME_CONFIG_ACK, json);
          Serial.printf("[CFG-NODE] result from %s: %s\n", n->nodeId.c_str(), String(d["status"] | "").c_str());
          return;
        }
        String state = d["state"] | "";
        if (state == "healthy") {
          if (n->kind == "node-alert") { n->battery = d["battery_percent"] | n->battery; }
          String ver = d["version"] | "";
          if (!ver.isEmpty()) { n->firmwareVersion = ver; n->firmwareCode = d["version_code"] | n->firmwareCode; }
        }
        if (state == "queued" && otaMode == OTA_NODE) {
          // Alert node preempted by a power event or out of battery: stop the
          // relay and let the backend re-queue the job for a later window.
          otaMode = OTA_NONE;
          otaNode = nullptr;
        }
        // Forward the node result to Gateway 2/backend.
        sendJsonToG2(pmp::FRAME_OTA_RESULT, json);
        Serial.printf("[OTA-NODE] result from %s: %s\n", n->nodeId.c_str(), state.c_str());
      }
    }
  }
}

static void processEspNowQueue() {
  if (!espNowQueue) return;
  RawPacket p;
  while (xQueueReceive(espNowQueue, &p, 0) == pdTRUE) handleEspNowPacket(p);
}

// ============================================================================
// OTA: transmit metadata/image to node, wait for ACK
// ============================================================================
static void pumpG2HeartbeatOnly() {
  while (G2Uart.available()) {
    std::vector<uint8_t> incoming;
    while (G2Uart.available()) incoming.push_back((uint8_t)G2Uart.read());
    auto frames = g2Decoder.feed(incoming.data(), incoming.size());
    for (const auto& f : frames) {
      if (f.kind == pmp::FRAME_HEARTBEAT) {
        lastG2SeenMs = millis(); g2Seen = true;
        sendToG2Frame(pmp::FRAME_HEARTBEAT, 0, {}, 0, f.seq);
      } else if (f.kind == pmp::FRAME_HELLO) {
        lastG2SeenMs = millis(); g2Seen = true;
      }
      // Other frames arriving during a stop-and-wait window are dropped; G2
      // does not send new commands until its ACK timeout.
    }
  }
}

static bool waitNodeAck(const uint8_t mac[6], uint16_t seq, uint32_t timeoutMs, bool& nack, String& reason) {
  uint32_t start = millis();
  while (millis() - start < timeoutMs) {
    if (otaMode != OTA_NODE && !nodeConfigWait) { reason = "session_ended"; return false; }
    processEspNowQueue();
    pumpG2HeartbeatOnly();
    if (nodeAckSeq == (int)seq && memcmp(nodeAckMac, mac, 6) == 0) {
      nack = (nodeAckFlags & pmp::EN_FLAG_NACK) != 0;
      if (nack) {
        RawPacket dummy;
        (void)dummy;
      }
      reason = nack ? "node_nack" : "";
      nodeAckSeq = -1;
      return true;
    }
    delay(2);
  }
  reason = "node_ack_timeout";
  return false;
}

static bool sendMetaFragments(NodeRec* node, const String& metaJson) {
  const size_t total = metaJson.length();
  uint16_t seq = 0;
  for (size_t off = 0; off < total; off += pmp::EN_OTA_MAX_DATA, ++seq) {
    size_t n = total - off;
    if (n > pmp::EN_OTA_MAX_DATA) n = pmp::EN_OTA_MAX_DATA;
    uint8_t flags = (off + n >= total) ? pmp::EN_FLAG_LAST : 0;
    uint8_t buf[sizeof(pmp::EspNowOtaHeader) + pmp::EN_OTA_MAX_DATA];
    size_t plen = pmp::buildEspNowOta(buf, sizeof(buf), pmp::EN_OTA_META, flags, seq, (uint32_t)total,
                                      (const uint8_t*)metaJson.c_str() + off, n);
    bool acked = false, nack = false; String reason;
    for (int attempt = 0; attempt < 5 && !acked; ++attempt) {
      sendEspNowRaw(node->mac, buf, plen);
      acked = waitNodeAck(node->mac, seq, 2500, nack, reason);
      if (acked && nack) { acked = false; reason = "node rejected metadata"; }
    }
    if (!acked) {
      sendOtaResultToG2(otaJobId, "failed", "node_meta_failed", reason);
      return false;
    }
  }
  return true;
}

static void abortNodeOta(const char* code, const String& reason) {
  if (otaNode) {
    uint8_t buf[sizeof(pmp::EspNowOtaHeader)];
    size_t n = pmp::buildEspNowOta(buf, sizeof(buf), pmp::EN_OTA_END, pmp::EN_FLAG_NACK, 0, 0, nullptr, 0);
    if (n) sendEspNowRaw(otaNode->mac, buf, n);
  }
  sendOtaResultToG2(otaJobId, "failed", code, reason);
  otaMode = OTA_NONE;
  otaNode = nullptr;
}

// ============================================================================
// Handle G2 frames
// ============================================================================
static void buildStatusJson(String& out) {
  JsonDocument d;
  d["online"] = true;
  d["firmware_version"] = FW_VERSION;
  d["version_code"] = FW_VERSION_CODE;
  d["config_revision"] = cfg.configRevision;
  d["mac"] = WiFi.macAddress();
  JsonObject uart = d["uart"].to<JsonObject>();
  uart["corrupt_frames"] = g2Decoder.corrupt();
  uart["oversized_frames"] = g2Decoder.oversized();
  uart["pending_bytes"] = g2Decoder.pendingBytes();
  JsonObject en = d["espnow"].to<JsonObject>();
  en["channel"] = PM_ESPNOW_CHANNEL;
  en["peers"] = nodes.size();
  JsonArray arr = d["nodes"].to<JsonArray>();
  uint32_t now = millis();
  for (auto& n : nodes) {
    bool online = n.everSeen && (now - n.lastSeenMs < (n.kind == "node-panel" ? 20000UL : 360000UL));
    JsonObject o = arr.add<JsonObject>();
    o["node_id"] = n.nodeId;
    o["name"] = n.name;
    o["kind"] = n.kind;
    o["mac"] = n.macStr;
    o["online"] = online;
    o["firmware_version"] = n.firmwareVersion;
    o["version_code"] = n.firmwareCode;
    o["config_revision"] = n.configRevision;
    if (n.kind == "node-alert" && n.battery >= 0) o["battery_percent"] = n.battery;
    if (n.kind == "node-alert") {
      // power_status is updated on each alert; default unknown until first alert.
      if (n.battery >= 0) o["power_status"] = 1;
    }
  }
  serializeJson(d, out);
}

static void sendStatus() {
  String s; buildStatusJson(s);
  sendJsonToG2(pmp::FRAME_STATUS, s);
  lastStatusMs = millis();
}

static void sendConfigAckJson(const JsonDocument& d, int revision, const String& nonce, const char* status, const String& reason = "") {
  JsonDocument a;
  a["assignment_id"] = d["assignment_id"] | "";
  a["target_kind"] = d["target_kind"] | "";
  a["target_id"] = d["target_id"] | "";
  a["revision"] = revision;
  a["nonce"] = nonce;
  a["status"] = status;
  if (reason.length()) a["reason"] = reason;
  String s; serializeJson(a, s);
  sendJsonToG2(pmp::FRAME_CONFIG_ACK, s);
}

static void handleConfigFrame(const String& json) {
  JsonDocument d;
  if (deserializeJson(d, json)) return;
  String assignmentId = d["assignment_id"] | "";
  String targetKind = d["target_kind"] | "";
  int revision = d["revision"] | 0;
  String nonce = d["nonce"] | "";
  JsonObjectConst c = d["config"].as<JsonObjectConst>();
  if (targetKind != FW_KIND || assignmentId.isEmpty()) {
    sendConfigAckJson(d, revision, nonce, "rejected", "target is not gateway-radio");
    return;
  }
  if (c.isNull() || c.size() == 0) { sendConfigAckJson(d, revision, nonce, "rejected", "empty config"); return; }
  for (JsonPairConst kv : c) {
    String k = kv.key().c_str();
    if (k == "espnow_channel" || k == "wifi_channel" || k == "uart_baud" || k == "node_id" || k == "mac") {
      sendConfigAckJson(d, revision, nonce, "rejected", k + " is local-provisioning-only"); return;
    }
    if (!(k == "peer_allowlist" || k == "forward_telemetry" || k == "forward_alerts" || k == "log_level" ||
          k == "reboot_interval_hours" || k == "max_node_queue")) {
      sendConfigAckJson(d, revision, nonce, "rejected", "unknown setting " + k); return;
    }
  }
  // Apply safe fields.
  if (!c["forward_telemetry"].isNull()) cfg.forwardTelemetry = c["forward_telemetry"].as<bool>();
  if (!c["forward_alerts"].isNull()) cfg.forwardAlerts = c["forward_alerts"].as<bool>();
  if (!c["reboot_interval_hours"].isNull()) {
    long v = c["reboot_interval_hours"].as<long>(); if (v < 0 || v > 720) { sendConfigAckJson(d, revision, nonce, "rejected", "reboot_interval_hours out of range"); return; }
    cfg.rebootHours = (uint32_t)v;
  }
  if (!c["max_node_queue"].isNull()) {
    long v = c["max_node_queue"].as<long>(); if (v < 4 || v > 256) { sendConfigAckJson(d, revision, nonce, "rejected", "max_node_queue out of range"); return; }
    cfg.maxNodeQueue = (uint16_t)v;
  }
  if (!c["log_level"].isNull()) cfg.logLevel = c["log_level"].as<String>();
  if (!c["peer_allowlist"].isNull()) {
    // Peer allowlist is validated and stored by G1 for status; ESP-NOW peers
    // are only added (never removed) so an accidental empty list cannot strand
    // already-enrolled nodes.
    for (JsonVariantConst mv : c["peer_allowlist"].as<JsonArrayConst>()) {
      uint8_t mac[6];
      if (mv.is<const char*>() && parseMac(mv.as<String>(), mac)) addPeer(mac);
    }
  }
  cfg.configRevision = revision;
  saveConfig();
  sendConfigAckJson(d, revision, nonce, "applied");
  sendStatus();
}

/// Forward a config assignment to an awake node through fragmented EN_CONFIG
/// packets. The node validates, persists and emits a config_ack result.
static void handleNodeConfig(const String& json) {
  JsonDocument d;
  if (deserializeJson(d, json)) return;
  String assignmentId = d["assignment_id"] | "";
  String targetKind = d["target_kind"] | "";
  int revision = d["revision"] | 0;
  String nonce = d["nonce"] | "";
  String targetMac = d["target_mac"] | "";
  String targetNodeId = d["node_id"] | "";
  String targetName = d["target_name"] | "";
  auto reject = [&](const String& reason) {
    JsonDocument a;
    a["assignment_id"] = assignmentId; a["target_kind"] = targetKind; a["target_id"] = d["target_id"] | "";
    a["revision"] = revision; a["nonce"] = nonce; a["status"] = "rejected"; a["reason"] = reason;
    String s; serializeJson(a, s);
    sendJsonToG2(pmp::FRAME_CONFIG_ACK, s);
  };
  NodeRec* node = findNodeByTarget(targetMac, targetName, targetNodeId, targetKind);
  if (!node) { reject("target node is not enrolled on Gateway 1"); return; }
  if (node->kind != targetKind) { reject("target node kind mismatch"); return; }
  uint32_t now = millis();
  bool awake = node->everSeen && (now - node->lastSeenMs < (node->kind == "node-panel" ? 15000UL : 3500UL));
  if (!awake) {
    // Battery node is asleep: keep the assignment "delivered" on the backend
    // and apply it when the node announces itself at its next wake.
    pendingNodeCfgJson = json;
    Serial.printf("[CFG-NODE] %s asleep; config queued for next wake\n", node->nodeId.c_str());
    return;
  }
  pendingNodeCfgJson = "";
  const size_t total = json.length();
  uint16_t seq = 0;
  nodeConfigWait = true;
  for (size_t off = 0; off < total; off += pmp::EN_OTA_MAX_DATA, ++seq) {
    size_t n = total - off;
    if (n > pmp::EN_OTA_MAX_DATA) n = pmp::EN_OTA_MAX_DATA;
    uint8_t flags = (off + n >= total) ? pmp::EN_FLAG_LAST : 0;
    uint8_t buf[sizeof(pmp::EspNowOtaHeader) + pmp::EN_OTA_MAX_DATA];
    size_t plen = pmp::buildEspNowOta(buf, sizeof(buf), pmp::EN_CONFIG, flags, seq, (uint32_t)total,
                                      (const uint8_t*)json.c_str() + off, n);
    bool acked = false, nack = false; String reason;
    for (int attempt = 0; attempt < 4 && !acked; ++attempt) {
      sendEspNowRaw(node->mac, buf, plen);
      // Node config ACKs use EN_OTA_ACK with the fragment seq. We reuse the
      // node ack wait by briefly treating otaMode as OTA_NODE only for waiting.
      acked = waitNodeAck(node->mac, seq, 2000, nack, reason);
      if (acked && nack) {
        // Invalid config: the node has already sent a config_ack result which
        // is forwarded asynchronously; stop sending further fragments.
        nodeConfigWait = false;
        return;
      }
    }
    if (!acked) {
      nodeConfigWait = false;
      reject("node_config_ack_timeout");
      return;
    }
  }
  nodeConfigWait = false;
}

static void handleOtaBegin(const String& json) {
  JsonDocument d;
  if (deserializeJson(d, json)) return;
  otaJobId = d["job_id"] | "";
  otaTargetKind = d["target_kind"] | "";
  String manifestJson = d["manifest_json"] | "";
  String signature = d["signature"] | "";
  String publicKey = d["public_key"] | "";
  String targetMac = d["target_mac"] | "";
  String targetNodeId = d["node_id"] | "";
  String targetName = d["target_name"] | "";
  // As a relay, validate signature + manifest compatibility for the target;
  // the target device enforces its own version floor and anti-rollback.
  const char* expectKind = otaTargetKind == "gateway-radio" ? FW_KIND : otaTargetKind.c_str();
  uint32_t currentCode = otaTargetKind == "gateway-radio" ? (uint32_t)FW_VERSION_CODE : 0;
  String err = pmp::verifyManifest(manifestJson, signature, publicKey, otaInfo, expectKind, "esp32", currentCode);
  if (!err.isEmpty()) {
    sendOtaResultToG2(otaJobId, "failed", err, "Gateway 1 manifest gate rejected image");
    return;
  }
  if (otaInfo.kind != otaTargetKind) {
    sendOtaResultToG2(otaJobId, "failed", "wrong_kind", "manifest kind mismatch");
    return;
  }

  if (otaTargetKind == "gateway-radio") {
    if (Update.begin(otaInfo.size, U_FLASH)) {
      mbedtls_sha256_init(&selfSha);
      mbedtls_sha256_starts(&selfSha, 0);
      selfDone = 0;
      otaMode = OTA_SELF;
      uint8_t ok = 0;
      sendToG2Frame(pmp::FRAME_OTA_ACK, 0, {ok}, 0, 0);
      Serial.printf("[OTA-SELF] begin %u bytes job %s\n", otaInfo.size, otaJobId.c_str());
    } else {
      sendOtaResultToG2(otaJobId, "failed", "ota_begin_failed", Update.errorString());
    }
    return;
  }

  // Node target through ESP-NOW relay.
  otaNode = findNodeByTarget(targetMac, targetName, targetNodeId, otaTargetKind);
  if (!otaNode) {
    sendOtaResultToG2(otaJobId, "failed", "node_not_found", "target node is not enrolled on this Gateway 1");
    return;
  }
  uint32_t now = millis();
  bool awake = otaNode->everSeen && (now - otaNode->lastSeenMs < (otaNode->kind == "node-panel" ? 15000UL : 3500UL));
  if (otaNode->kind == "node-alert" && !awake) {
    sendOtaResultToG2(otaJobId, "queued", "", "device_asleep");
    return;
  }
  if (otaNode->kind == "node-alert" && otaNode->battery >= 0 && otaNode->battery < 35.0f) {
    sendOtaResultToG2(otaJobId, "queued", "", "battery_low");
    return;
  }
  if (!awake) {
    sendOtaResultToG2(otaJobId, "queued", "", "device_asleep");
    return;
  }

  // Metadata JSON for the node includes the signed manifest and job context.
  JsonDocument meta;
  meta["job_id"] = otaJobId;
  meta["kind"] = otaTargetKind;
  meta["manifest_json"] = manifestJson;
  meta["signature"] = signature;
  meta["public_key"] = publicKey;
  String metaStr; serializeJson(meta, metaStr);
  if (!sendMetaFragments(otaNode, metaStr)) return;
  otaMode = OTA_NODE;
  uint8_t ok = 0;
  sendToG2Frame(pmp::FRAME_OTA_ACK, 0, {ok}, 0, 0);
  Serial.printf("[OTA-NODE] begin %s (%s) %u bytes job %s\n", otaNode->nodeId.c_str(), otaNode->macStr.c_str(), otaInfo.size, otaJobId.c_str());
}

static void handleOtaChunk(const pmp::Frame& f) {
  if (otaMode == OTA_SELF) {
    if (Update.write((uint8_t*)f.payload.data(), f.payload.size()) != f.payload.size()) {
      Update.abort(); otaMode = OTA_NONE;
      uint8_t nack = 1;
      sendToG2Frame(pmp::FRAME_OTA_ACK, 0, {nack}, 0, f.seq);
      sendOtaResultToG2(otaJobId, "failed", "flash_write_failed", Update.errorString());
      return;
    }
    mbedtls_sha256_update(&selfSha, f.payload.data(), f.payload.size());
    selfDone += f.payload.size();
    uint8_t ok = 0;
    sendToG2Frame(pmp::FRAME_OTA_ACK, 0, {ok}, 0, f.seq);
    return;
  }
  if (otaMode != OTA_NODE || !otaNode) {
    uint8_t nack = 1;
    sendToG2Frame(pmp::FRAME_OTA_ACK, 0, {nack}, 0, f.seq);
    return;
  }
  uint16_t chunkIdx = (uint16_t)(f.seq - 1);
  uint8_t buf[sizeof(pmp::EspNowOtaHeader) + pmp::EN_OTA_MAX_DATA];
  size_t plen = pmp::buildEspNowOta(buf, sizeof(buf), pmp::EN_OTA_DATA, 0, chunkIdx, otaInfo.size,
                                    f.payload.data(), f.payload.size());
  bool acked = false, nack = false; String reason;
  for (int attempt = 0; attempt < 5 && !acked; ++attempt) {
    if (otaMode != OTA_NODE) break;  // node sent queued (preempted/alert) result
    sendEspNowRaw(otaNode->mac, buf, plen);
    acked = waitNodeAck(otaNode->mac, chunkIdx, 2500, nack, reason);
    if (acked && nack) { acked = false; reason = "node flash write failed"; }
  }
  if (otaMode != OTA_NODE) {
    // Node already reported queued/failed; do not overwrite it with a failure.
    return;
  }
  if (!acked) {
    uint8_t bad = 1;
    sendToG2Frame(pmp::FRAME_OTA_ACK, 0, {bad}, 0, f.seq);
    abortNodeOta("node_chunk_failed", reason);
    return;
  }
  uint8_t ok = 0;
  sendToG2Frame(pmp::FRAME_OTA_ACK, 0, {ok}, 0, f.seq);
}

static void saveSelfTrial() {
  JsonDocument d;
  d["job_id"] = otaJobId; d["version"] = otaInfo.version; d["version_code"] = otaInfo.version_code;
  String s; serializeJson(d, s);
  prefs.putString("ota_trial", s.c_str());
  prefs.putString("ota_trial_kind", "gateway-radio");
}

static void queueBootOtaResult() {
  String s = prefs.getString("ota_trial", "");
  if (s.isEmpty()) return;
  JsonDocument d;
  if (deserializeJson(d, s)) { prefs.remove("ota_trial"); return; }
  String jobId = d["job_id"] | "";
  String ver = d["version"] | "";
  uint32_t code = d["version_code"] | 0;
  JsonDocument r;
  r["job_id"] = jobId;
  if (String(FW_VERSION) == ver && (uint32_t)FW_VERSION_CODE == code) {
    esp_ota_mark_app_valid_cancel_rollback();
    r["state"] = "healthy";
    r["progress"] = 100;
    r["version"] = ver;
    r["version_code"] = code;
    r["reason"] = "trial boot health checks passed";
  } else {
    r["state"] = "rolled_back";
    r["error"] = "trial_failed";
    r["reason"] = "bootloader rolled back to previous firmware";
  }
  serializeJson(r, g1PendingResult);
  g1ResultSendsLeft = 5;
  lastResultSendMs = 0;
  prefs.remove("ota_trial");
}

static void handleOtaEnd() {
  if (otaMode == OTA_SELF) {
    uint8_t digest[32];
    mbedtls_sha256_finish(&selfSha, digest);
    mbedtls_sha256_free(&selfSha);
    String actual = pmp::bytesToHex(digest, 32);
    otaMode = OTA_NONE;
    if (!actual.equalsIgnoreCase(otaInfo.sha256)) {
      Update.abort();
      uint8_t nack = 1;
      sendToG2Frame(pmp::FRAME_OTA_ACK, 0, {nack}, 0, 0);
      sendOtaResultToG2(otaJobId, "failed", "sha256_mismatch", "self image hash mismatch");
      return;
    }
    if (!Update.end(true)) {
      sendOtaResultToG2(otaJobId, "failed", "ota_end_failed", Update.errorString());
      return;
    }
    saveSelfTrial();
    uint8_t ok = 0;
    sendToG2Frame(pmp::FRAME_OTA_ACK, 0, {ok}, 0, 0);
    Serial.println("[OTA-SELF] image verified; rebooting into trial slot");
    delay(250);
    ESP.restart();
    return;
  }
  if (otaMode == OTA_NODE && otaNode) {
    uint8_t buf[sizeof(pmp::EspNowOtaHeader)];
    size_t plen = pmp::buildEspNowOta(buf, sizeof(buf), pmp::EN_OTA_END, 0, 0, otaInfo.size, nullptr, 0);
    bool acked = false, nack = false; String reason;
    for (int attempt = 0; attempt < 5 && !acked; ++attempt) {
      sendEspNowRaw(otaNode->mac, buf, plen);
      acked = waitNodeAck(otaNode->mac, 0xFFFF, 3000, nack, reason);
    }
    uint8_t ok = 0;
    if (!acked) {
      sendToG2Frame(pmp::FRAME_OTA_ACK, 0, {ok}, 0, 0);
      abortNodeOta("node_end_failed", reason);
      return;
    }
    if (nack) {
      sendToG2Frame(pmp::FRAME_OTA_ACK, 0, {ok}, 0, 0);
      sendOtaResultToG2(otaJobId, "failed", "node_verify_failed", "node rejected image during verification");
      otaMode = OTA_NONE; otaNode = nullptr;
      return;
    }
    sendToG2Frame(pmp::FRAME_OTA_ACK, 0, {ok}, 0, 0);
    otaMode = OTA_NONE;
    otaNode = nullptr;
    // The node sends EN_OTA_RESULT after its trial boot; forwarded asynchronously.
    return;
  }
  uint8_t ok = 0;
  sendToG2Frame(pmp::FRAME_OTA_ACK, 0, {ok}, 0, 0);
}

/// Deliver a queued node config once its target is awake and no OTA is active.
static void deliverPendingNodeConfig() {
  if (pendingNodeCfgJson.isEmpty() || otaMode != OTA_NONE) return;
  JsonDocument d;
  if (deserializeJson(d, pendingNodeCfgJson)) { pendingNodeCfgJson = ""; return; }
  String targetMac = d["target_mac"] | "";
  String targetName = d["target_name"] | "";
  String targetNodeId = d["node_id"] | "";
  String targetKind = d["target_kind"] | "";
  NodeRec* node = findNodeByTarget(targetMac, targetName, targetNodeId, targetKind);
  if (!node) return;
  uint32_t now = millis();
  bool awake = node->everSeen && (now - node->lastSeenMs < (node->kind == "node-panel" ? 15000UL : 3500UL));
  if (!awake) return;
  String copy = pendingNodeCfgJson;
  pendingNodeCfgJson = "";
  handleNodeConfig(copy);
}

// ============================================================================
// G2 frame processing
// ============================================================================
static void processG2Frame(const pmp::Frame& f) {
  g2Seen = true;
  lastG2SeenMs = millis();
  String text;
  text.reserve(f.payload.size());
  for (uint8_t b : f.payload) text += (char)b;
  switch (f.kind) {
    case pmp::FRAME_HELLO:
      sendToG2Frame(pmp::FRAME_HELLO, txSeq++, {}, 0, 0);
      sendStatus();
      if (!g1PendingResult.isEmpty()) g1ResultSendsLeft = 5;
      break;
    case pmp::FRAME_HEARTBEAT:
      sendToG2Frame(pmp::FRAME_HEARTBEAT, 0, {}, 0, f.seq);
      break;
    case pmp::FRAME_CONFIG:
      if (otaMode == OTA_NONE) {
        JsonDocument cd;
        if (!deserializeJson(cd, text) && String(cd["target_kind"] | "") == FW_KIND) handleConfigFrame(text);
        else if (!deserializeJson(cd, text)) handleNodeConfig(text);
      }
      break;
    case pmp::FRAME_OTA_BEGIN:
      if (otaMode == OTA_NONE) handleOtaBegin(text);
      else {
        uint8_t nack = 1;
        sendToG2Frame(pmp::FRAME_OTA_ACK, 0, {nack}, 0, 0);
      }
      break;
    case pmp::FRAME_OTA_CHUNK:
      handleOtaChunk(f);
      break;
    case pmp::FRAME_OTA_END:
      handleOtaEnd();
      break;
    default:
      break;
  }
}

static void drainG2() {
  std::vector<uint8_t> incoming;
  while (G2Uart.available()) incoming.push_back((uint8_t)G2Uart.read());
  if (incoming.empty()) return;
  auto frames = g2Decoder.feed(incoming.data(), incoming.size());
  for (const auto& f : frames) processG2Frame(f);
}

void setup() {
  Serial.begin(115200);
  delay(200);
  prefs.begin("pm-radio", false);
  G2Uart.begin(115200, SERIAL_8N1, PIN_UART_RX, PIN_UART_TX);
  loadConfig();
  bootMs = millis();
  lastG2SeenMs = millis();

  // Default registry from legacy installation (Gedung A/B + panel). Additional
  // nodes are learned on first ESP-NOW frame and stored via MAC identity only.
  const char* macs[] = {"AA:BB:CC:00:00:01", "AA:BB:CC:00:00:02", "AA:BB:CC:00:00:03"};
  const char* ids[] = {"PANEL-01", "GEDUNG_A", "GEDUNG_B"};
  const char* kinds[] = {"node-panel", "node-alert", "node-alert"};
  const char* names[] = {"Panel DIRIS A-20", "Alert Gedung A", "Alert Gedung B"};
  for (int i = 0; i < 3; ++i) {
    uint8_t mac[6];
    if (parseMac(String(macs[i]), mac)) {
      NodeRec n;
      memcpy(n.mac, mac, 6); n.macStr = macs[i]; n.nodeId = ids[i]; n.kind = kinds[i]; n.name = names[i];
      if (i == 0) n.panelId = 1;
      nodes.push_back(n);
    }
  }

  WiFi.mode(WIFI_STA);
  WiFi.disconnect();
  esp_wifi_set_channel(PM_ESPNOW_CHANNEL, WIFI_SECOND_CHAN_NONE);
  if (esp_now_init() == ESP_OK) {
    esp_now_register_recv_cb(onEspNowRecv);
    for (auto& n : nodes) addPeer(n.mac);
    Serial.printf("[ESPNOW] initialised on channel %d\n", (int)PM_ESPNOW_CHANNEL);
  } else {
    Serial.println("[ESPNOW] init FAILED");
  }
  espNowQueue = xQueueCreate(24, sizeof(RawPacket));
  Serial.println("=== Power Monitoring Gateway 1 v" FW_VERSION " ===");
  queueBootOtaResult();
  sendToG2Frame(pmp::FRAME_HELLO, txSeq++, {}, 0, 0);
}

void loop() {
  drainG2();
  processEspNowQueue();
  deliverPendingNodeConfig();

  uint32_t now = millis();
  if (!g1PendingResult.isEmpty() && g1ResultSendsLeft > 0 && now - lastResultSendMs > 800) {
    lastResultSendMs = now;
    g1ResultSendsLeft--;
    sendJsonToG2(pmp::FRAME_OTA_RESULT, g1PendingResult);
    Serial.println("[OTA] reported trial boot result: " + g1PendingResult);
  }
  if (now - lastStatusMs >= 5000UL) sendStatus();
  if (now - lastHeartbeatMs >= 5000UL) {
    lastHeartbeatMs = now;
    sendToG2Frame(pmp::FRAME_HEARTBEAT, txSeq++, {}, 0, 0);
  }
  if (cfg.rebootHours > 0 && otaMode == OTA_NONE && now - bootMs >= cfg.rebootHours * 3600000UL) {
    Serial.println("[SYS] maintenance reboot");
    delay(150);
    ESP.restart();
  }
  delay(2);
}

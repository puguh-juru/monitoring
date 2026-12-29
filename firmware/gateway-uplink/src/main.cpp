// Gateway 2 (uplink): Ethernet/WiFi + MQTT + HTTPS OTA initiator + UART relay manager.
// Target: ESP32-ETH01 (ESP32 + LAN8720), PlatformIO env:gateway-uplink.
//
// Flow:
//   broker cmd/config|cmd/ota|cmd/reboot -> MQTT callback flags -> loop handler
//   Gateway 1 -> UART2 framed TELEMETRY/ALERT/STATUS/OTA_RESULT -> canonical MQTT topics
//   cmd/ota (gateway-radio/node-*) -> HTTP download -> verified chunks -> UART -> G1 -> target
//   cmd/ota (gateway-uplink)       -> direct HTTPS download -> inactive OTA slot -> trial boot
#include <Arduino.h>
#include <WiFi.h>
#include <ETH.h>
#include <PubSubClient.h>
#include <ArduinoJson.h>
#include <Preferences.h>
#include <HTTPClient.h>
#include <WiFiClientSecure.h>
#include <Update.h>
#include <esp_ota_ops.h>
#include <mbedtls/sha256.h>
#include <time.h>
#include "app_desc.hpp"
#include "protocol.hpp"
#include "ota_verify.hpp"

#ifndef PM_SITE_SLUG
#define PM_SITE_SLUG "site-1"
#endif
#ifndef PM_GATEWAY_SLUG
#define PM_GATEWAY_SLUG "gw-1"
#endif
#ifndef PM_DEFAULT_MQTT_PORT
#define PM_DEFAULT_MQTT_PORT 1883
#endif

static const int PIN_UART_RX = 5;
static const int PIN_UART_TX = 17;
static const int PIN_ETH_POWER = 16;
static const int PIN_ETH_MDC = 23;
static const int PIN_ETH_MDIO = 18;

HardwareSerial G1Uart(2);
Preferences prefs;
WiFiClient plainClient;
WiFiClientSecure secureClient;
PubSubClient mqtt;

struct UplinkConfig {
  String site = PM_SITE_SLUG;
  String gateway = PM_GATEWAY_SLUG;
  String mqttHost = "";
  uint16_t mqttPort = PM_DEFAULT_MQTT_PORT;
  bool mqttTls = false;
  String mqttUser = "";
  String mqttPass = "";
  String mqttClientId = "";
  String telemetryTopic = "power meter/data";
  String alertTopic = "alert pemadaman/gedung";
  bool legacyMirror = false;
  String wifiSsid = "";
  String wifiPass = "";
  String ntp1 = "id.pool.ntp.org";
  String ntp2 = "time.google.com";
  String ntp3 = "";
  uint32_t statusIntervalSecs = 30;
  uint16_t bufferMax = 64;
  uint32_t rebootIntervalHours = 168;
  String logLevel = "info";
  String rootCa = "";
  bool ethernetDhcp = true;
  String staticIp, staticNetmask, staticGateway, staticDns;
  uint32_t configRevision = 0;
};

UplinkConfig cfg;
bool ethConnected = false;
bool wifiStarted = false;
bool timeConfigured = false;
bool g1Seen = false;
uint32_t lastG1SeenMs = 0;
uint32_t lastStatusMs = 0;
uint32_t lastHeartbeatMs = 0;
uint32_t bootMs = 0;
uint16_t txSeq = 1;
String lastG1Status = "";
String lastG1Error = "";

// Inbound MQTT commands (copied from callback, processed in loop).
String pendingConfig = "";
String pendingOta = "";
bool hasPendingConfig = false;
bool hasPendingOta = false;
bool hasPendingReboot = false;

// OTA relay wait state.
volatile bool relayActive = false;
volatile int relayAckSeq = -1;
volatile uint8_t relayAckStatus = 1;
String relayAckReason;
volatile bool relayResultSeen = false;
String relayResultJobId;
String activeRelayJobId;
volatile bool directOtaRunning = false;

// Bounded telemetry/alert queue when MQTT is down. Alerts are kept in a
// separate lane so they are never dropped behind telemetry.
struct PendingMsg { String topic; String payload; bool alert; };
std::vector<PendingMsg> telemetryQueue;
std::vector<PendingMsg> alertQueue;
uint32_t droppedMessages = 0;

// Trial boot tracking.
bool trialRecordLoaded = false;
String trialJobId;
String trialVersion;
uint32_t trialVersionCode = 0;
uint32_t trialDeadlineMs = 0;
bool trialHandled = false;

// ============================================================================
// NVS / config
// ============================================================================
static bool sendJsonFrame(uint8_t kind, const String& json, uint16_t seq = 0, uint8_t flags = 0);
static String cfgKey() { return "uplink"; }

static void configToJson(JsonObject o) {
  o["site"] = cfg.site; o["gateway"] = cfg.gateway;
  o["mqtt_host"] = cfg.mqttHost; o["mqtt_port"] = cfg.mqttPort; o["mqtt_tls"] = cfg.mqttTls;
  o["mqtt_username"] = cfg.mqttUser; o["mqtt_password"] = cfg.mqttPass; o["mqtt_client_id"] = cfg.mqttClientId;
  o["telemetry_topic"] = cfg.telemetryTopic; o["alert_topic"] = cfg.alertTopic; o["legacy_mirror"] = cfg.legacyMirror;
  o["wifi_ssid"] = cfg.wifiSsid; o["wifi_password"] = cfg.wifiPass;
  o["ntp1"] = cfg.ntp1; o["ntp2"] = cfg.ntp2; o["ntp3"] = cfg.ntp3;
  o["status_interval_secs"] = cfg.statusIntervalSecs; o["buffer_max_messages"] = cfg.bufferMax;
  o["reboot_interval_hours"] = cfg.rebootIntervalHours; o["log_level"] = cfg.logLevel;
  o["root_ca"] = cfg.rootCa; o["config_revision"] = cfg.configRevision;
  o["ethernet_mode"] = cfg.ethernetDhcp ? "dhcp" : "static";
  o["static_ip"] = cfg.staticIp; o["static_netmask"] = cfg.staticNetmask;
  o["static_gateway"] = cfg.staticGateway; o["static_dns"] = cfg.staticDns;
}

static String configToString() {
  JsonDocument d;
  configToJson(d.to<JsonObject>());
  String s;
  serializeJson(d, s);
  return s;
}

static bool loadConfig() {
  String saved = prefs.getString(cfgKey().c_str(), "");
  if (saved.isEmpty()) return false;
  JsonDocument d;
  if (deserializeJson(d, saved)) return false;
  JsonObject o = d.as<JsonObject>();
  cfg.site = o["site"] | cfg.site; cfg.gateway = o["gateway"] | cfg.gateway;
  cfg.mqttHost = o["mqtt_host"] | cfg.mqttHost; cfg.mqttPort = o["mqtt_port"] | cfg.mqttPort;
  cfg.mqttTls = o["mqtt_tls"] | cfg.mqttTls; cfg.mqttUser = o["mqtt_username"] | cfg.mqttUser;
  cfg.mqttPass = o["mqtt_password"] | cfg.mqttPass; cfg.mqttClientId = o["mqtt_client_id"] | cfg.mqttClientId;
  cfg.telemetryTopic = o["telemetry_topic"] | cfg.telemetryTopic; cfg.alertTopic = o["alert_topic"] | cfg.alertTopic;
  cfg.legacyMirror = o["legacy_mirror"] | cfg.legacyMirror;
  cfg.wifiSsid = o["wifi_ssid"] | cfg.wifiSsid; cfg.wifiPass = o["wifi_password"] | cfg.wifiPass;
  cfg.ntp1 = o["ntp1"] | cfg.ntp1; cfg.ntp2 = o["ntp2"] | cfg.ntp2; cfg.ntp3 = o["ntp3"] | cfg.ntp3;
  cfg.statusIntervalSecs = o["status_interval_secs"] | cfg.statusIntervalSecs;
  cfg.bufferMax = o["buffer_max_messages"] | cfg.bufferMax;
  cfg.rebootIntervalHours = o["reboot_interval_hours"] | cfg.rebootIntervalHours;
  cfg.logLevel = o["log_level"] | cfg.logLevel; cfg.rootCa = o["root_ca"] | cfg.rootCa;
  cfg.configRevision = o["config_revision"] | cfg.configRevision;
  String ethMode = o["ethernet_mode"] | "dhcp";
  cfg.ethernetDhcp = (ethMode != "static");
  cfg.staticIp = o["static_ip"] | cfg.staticIp; cfg.staticNetmask = o["static_netmask"] | cfg.staticNetmask;
  cfg.staticGateway = o["static_gateway"] | cfg.staticGateway; cfg.staticDns = o["static_dns"] | cfg.staticDns;
  return true;
}

static bool saveConfig() {
  return prefs.putString(cfgKey().c_str(), configToString()) > 0;
}

static String topicFor(const char* suffix) {
  String t = "pm/" + cfg.site + "/" + cfg.gateway + "/" + suffix;
  return t;
}

static String clientId() {
  if (!cfg.mqttClientId.isEmpty()) return cfg.mqttClientId;
  uint64_t mac = ESP.getEfuseMac();
  char b[48];
  snprintf(b, sizeof(b), "gw2-%04X%08X", (uint16_t)(mac >> 32), (uint32_t)mac);
  return String(b);
}

// ============================================================================
// Network
// ============================================================================
static void startWifiBackup();

static void onNetworkEvent(WiFiEvent_t event) {
  switch (event) {
    case ARDUINO_EVENT_ETH_GOT_IP:
      ethConnected = true;
      Serial.printf("[NET] Ethernet IP %s\n", ETH.localIP().toString().c_str());
      break;
    case ARDUINO_EVENT_ETH_DISCONNECTED:
      ethConnected = false;
      break;
    default:
      break;
  }
}

static void startNetwork() {
  WiFi.onEvent(onNetworkEvent);
  WiFi.mode(WIFI_STA);
  WiFi.setSleep(false);
  bool ok = ETH.begin(1, PIN_ETH_POWER, PIN_ETH_MDC, PIN_ETH_MDIO, ETH_PHY_LAN8720, ETH_CLOCK_GPIO0_IN);
  Serial.printf("[NET] ETH.begin %s\n", ok ? "ok" : "FAILED");
  if (!cfg.wifiSsid.isEmpty()) startWifiBackup();
}

static void startWifiBackup() {
  if (wifiStarted || cfg.wifiSsid.isEmpty()) return;
  wifiStarted = true;
  WiFi.begin(cfg.wifiSsid.c_str(), cfg.wifiPass.c_str());
  Serial.printf("[NET] WiFi backup connecting to %s\n", cfg.wifiSsid.c_str());
}

static bool networkUp() {
  if (ethConnected && ETH.localIP() != IPAddress(0, 0, 0, 0)) return true;
  if (WiFi.status() == WL_CONNECTED) return true;
  return false;
}

static void configureTime() {
  if (timeConfigured) return;
  configTime(0, 0, cfg.ntp1.c_str(), cfg.ntp2.isEmpty() ? nullptr : cfg.ntp2.c_str(),
             cfg.ntp3.isEmpty() ? nullptr : cfg.ntp3.c_str());
  timeConfigured = true;
}

static int64_t epochNow() {
  time_t now = time(nullptr);
  // 2023-11-14; values below are clearly not synchronized wall-clock time.
  return (now > 1700000000) ? (int64_t)now : 0;
}

// ============================================================================
// Serial provisioning console (USB UART0, JSON lines)
// Example: {"cmd":"provision","mqtt_host":"192.168.1.10","mqtt_port":1883,
//           "mqtt_username":"gw-01","mqtt_password":"secret","wifi_ssid":"","wifi_password":""}
//          {"cmd":"show"}
// ============================================================================
static void provisionConsole() {
  static String line;
  while (Serial.available()) {
    char c = (char)Serial.read();
    if (c == '\n' || c == '\r') {
      if (line.isEmpty()) continue;
      String cmd = line; line = "";
      cmd.trim();
      if (cmd == "show") {
        Serial.println(configToString());
        continue;
      }
      JsonDocument d;
      if (deserializeJson(d, cmd)) { Serial.println("[PROV] invalid JSON"); continue; }
      String action = d["cmd"] | "";
      if (action == "provision") {
        if (!d["site"].isNull()) cfg.site = d["site"].as<String>();
        if (!d["gateway"].isNull()) cfg.gateway = d["gateway"].as<String>();
        if (!d["mqtt_host"].isNull()) cfg.mqttHost = d["mqtt_host"].as<String>();
        if (!d["mqtt_port"].isNull()) cfg.mqttPort = d["mqtt_port"].as<uint16_t>();
        if (!d["mqtt_tls"].isNull()) cfg.mqttTls = d["mqtt_tls"].as<bool>();
        if (!d["mqtt_username"].isNull()) cfg.mqttUser = d["mqtt_username"].as<String>();
        if (!d["mqtt_password"].isNull()) cfg.mqttPass = d["mqtt_password"].as<String>();
        if (!d["mqtt_client_id"].isNull()) cfg.mqttClientId = d["mqtt_client_id"].as<String>();
        if (!d["telemetry_topic"].isNull()) cfg.telemetryTopic = d["telemetry_topic"].as<String>();
        if (!d["alert_topic"].isNull()) cfg.alertTopic = d["alert_topic"].as<String>();
        if (!d["legacy_mirror"].isNull()) cfg.legacyMirror = d["legacy_mirror"].as<bool>();
        if (!d["wifi_ssid"].isNull()) cfg.wifiSsid = d["wifi_ssid"].as<String>();
        if (!d["wifi_password"].isNull()) cfg.wifiPass = d["wifi_password"].as<String>();
        if (!d["root_ca"].isNull()) cfg.rootCa = d["root_ca"].as<String>();
        saveConfig();
        Serial.println("[PROV] saved; rebooting");
        delay(150);
        ESP.restart();
      } else if (action == "reboot") {
        ESP.restart();
      } else if (action == "factory_reset") {
        prefs.clear();
        Serial.println("[PROV] cleared; rebooting");
        delay(150);
        ESP.restart();
      } else {
        Serial.println("[PROV] unknown cmd");
      }
    } else if (line.length() < 2048) {
      line += c;
    }
  }
}

// ============================================================================
// MQTT
// ============================================================================
static bool mqttConnected() { return mqtt.connected() && networkUp(); }

static bool setupMqttTransport() {
  if (cfg.mqttTls) {
#if defined(PM_INSECURE_TLS)
    secureClient.setInsecure();
#else
    if (cfg.rootCa.isEmpty()) {
      // Never silently downgrade TLS verification. Provision root_ca via USB
      // serial JSON, or build a lab-only image with -DPM_INSECURE_TLS.
      Serial.println("[MQTT] TLS rejected: root_ca is not provisioned");
      return false;
    }
    secureClient.setCACert(cfg.rootCa.c_str());
#endif
    mqtt.setClient(secureClient);
  } else {
    mqtt.setClient(plainClient);
  }
  return true;
}

static void publishMqtt(const String& topic, const String& payload, bool retained = false) {
  if (!mqttConnected()) return;
  mqtt.publish(topic.c_str(), payload.c_str(), retained);
}

static void publishProgress(const String& jobId, const char* state, int progress, long bytesDone, long bytesTotal,
                            const char* error = nullptr, const char* reason = nullptr) {
  JsonDocument d;
  d["job_id"] = jobId;
  d["state"] = state;
  d["progress"] = progress;
  d["bytes_done"] = bytesDone;
  d["bytes_total"] = bytesTotal;
  if (error && *error) d["error"] = error;
  if (reason && *reason) d["reason"] = reason;
  String s; serializeJson(d, s);
  publishMqtt(topicFor("ota/progress"), s);
  mqtt.loop();
}

static void publishAck(const String& assignmentId, const String& targetKind, const String& targetId, int revision,
                       const String& nonce, const char* status, const String& reason = "") {
  JsonDocument d;
  d["assignment_id"] = assignmentId;
  if (targetKind.length()) d["target_kind"] = targetKind;
  if (targetId.length()) d["target_id"] = targetId;
  d["revision"] = revision;
  d["status"] = status;
  d["nonce"] = nonce;
  if (reason.length()) d["reason"] = reason;
  String s; serializeJson(d, s);
  publishMqtt(topicFor("config/ack"), s);
  mqtt.loop();
}

static void enqueueOrPublish(const String& topic, const String& payload, bool alert) {
  mqtt.loop();
  if (mqttConnected()) {
    publishMqtt(topic, payload, false);
    mqtt.loop();
    return;
  }
  auto& q = alert ? alertQueue : telemetryQueue;
  size_t limit = alert ? 32 : (size_t)cfg.bufferMax;
  if (q.size() >= limit) {
    if (alert) {
      q.erase(q.begin());
    } else {
      droppedMessages++;
      return;  // drop newest telemetry under overflow; metric is reported
    }
  }
  q.push_back({topic, payload, alert});
}

static void flushQueues() {
  if (!mqttConnected()) return;
  // Alerts always first.
  while (!alertQueue.empty()) {
    auto& m = alertQueue.front();
    if (!mqtt.publish(m.topic.c_str(), m.payload.c_str(), false)) break;
    alertQueue.erase(alertQueue.begin());
    mqtt.loop();
  }
  while (!telemetryQueue.empty()) {
    auto& m = telemetryQueue.front();
    if (!mqtt.publish(m.topic.c_str(), m.payload.c_str(), false)) break;
    telemetryQueue.erase(telemetryQueue.begin());
    mqtt.loop();
  }
}

static void buildStatus(String& out) {
  JsonDocument d;
  d["online"] = true;
  d["firmware_version"] = FW_VERSION;
  d["version_code"] = FW_VERSION_CODE;
  d["config_revision"] = cfg.configRevision;
  d["hardware_model"] = FW_HARDWARE_MODEL;
  d["firmware_kind"] = FW_KIND;
  d["uptime_secs"] = (millis() - bootMs) / 1000;
  d["interface"] = networkUp() ? (ethConnected ? "ethernet" : "wifi") : "offline";
  d["ip"] = ethConnected ? ETH.localIP().toString() : WiFi.localIP().toString();
  d["free_heap"] = ESP.getFreeHeap();
  d["dropped_telemetry"] = droppedMessages;
  d["queued_telemetry"] = telemetryQueue.size();
  d["queued_alerts"] = alertQueue.size();
  d["root_ca_configured"] = !cfg.rootCa.isEmpty();
  if (lastG1Status.length()) {
    JsonDocument g1;
    if (!deserializeJson(g1, lastG1Status)) {
      // G1 status carries radio identity plus its node inventory; lift nodes to
      // the top level so the backend can update node rows directly.
      if (!g1["nodes"].isNull()) {
        d["nodes"] = g1["nodes"];
        g1.as<JsonObject>().remove("nodes");
      }
      d["radio"] = g1.as<JsonVariant>();
    }
  } else {
    JsonObject r = d["radio"].to<JsonObject>();
    r["online"] = g1Seen;
    r["last_error"] = lastG1Error;
  }
  if (trialRecordLoaded && !trialHandled) {
    d["ota"]["trial_job"] = trialJobId;
    d["ota"]["trial_version"] = trialVersion;
  }
  serializeJson(d, out);
}

static void publishStatus() {
  String s;
  buildStatus(s);
  publishMqtt(topicFor("status"), s, true);
  lastStatusMs = millis();
}

static void onMqttMessage(char* topic, byte* payload, unsigned int length) {
  String t(topic);
  if (length > 12000) return;
  String p;
  p.reserve(length);
  for (unsigned int i = 0; i < length; ++i) p += (char)payload[i];
  if (t.endsWith("/cmd/config")) {
    pendingConfig = p; hasPendingConfig = true;
  } else if (t.endsWith("/cmd/ota")) {
    pendingOta = p; hasPendingOta = true;
  } else if (t.endsWith("/cmd/reboot")) {
    hasPendingReboot = true;
  }
}

static void mqttDisconnect(bool wipeSession = false) {
  if (mqtt.connected()) mqtt.disconnect();
  (void)wipeSession;
}

static bool mqttTryConnect(bool force) {
  static uint32_t lastAttempt = 0;
  uint32_t now = millis();
  if (!force && now - lastAttempt < 3000) return false;
  lastAttempt = now;
  if (!networkUp() || cfg.mqttHost.isEmpty()) return false;
  if (!setupMqttTransport()) {
    lastG1Error = "TLS root_ca not provisioned";
    return false;
  }
  mqtt.setServer(cfg.mqttHost.c_str(), cfg.mqttPort);
  mqtt.setBufferSize(8192);
  mqtt.setKeepAlive(30);
  mqtt.setCallback(onMqttMessage);

  String will = "{\"online\":false,\"reason\":\"lwt\"}";
  String willTopic = topicFor("status");
  String cid = clientId();
  bool ok;
  if (!cfg.mqttUser.isEmpty()) {
    ok = mqtt.connect(cid.c_str(), cfg.mqttUser.c_str(), cfg.mqttPass.c_str(), willTopic.c_str(), 1, true, will.c_str());
  } else {
    ok = mqtt.connect(cid.c_str(), willTopic.c_str(), 1, true, will.c_str());
  }
  if (!ok) {
    lastG1Error = String("MQTT connect failed rc=") + String(mqtt.state());
    return false;
  }
  Serial.printf("[MQTT] connected to %s:%u as %s\n", cfg.mqttHost.c_str(), cfg.mqttPort, cid.c_str());
  String cmdFilter = topicFor("cmd/#");
  mqtt.subscribe(cmdFilter.c_str(), 1);
  publishStatus();
  flushQueues();
  return true;
}

static void pumpMqtt() {
  if (mqttConnected()) mqtt.loop();
  else mqttTryConnect(false);
}

// ============================================================================
// Config apply / rollback (Gateway 2)
// ============================================================================
struct KeyRule { const char* key; int type; double minV; double maxV; };  // 1=string 2=int 3=float 4=bool
static const KeyRule kUplinkRules[] = {
  {"mqtt_host", 1, 0, 255}, {"mqtt_port", 2, 1, 65535}, {"mqtt_tls", 4, 0, 0},
  {"mqtt_username", 1, 0, 128}, {"mqtt_password", 1, 0, 256}, {"mqtt_client_id", 1, 0, 128},
  {"telemetry_topic", 1, 0, 200}, {"alert_topic", 1, 0, 200},
  {"status_interval_secs", 2, 10, 300},
  {"buffer_max_messages", 2, 1, 2000}, {"log_level", 1, 0, 8}, {"reboot_interval_hours", 2, 0, 720},
  {"root_ca", 1, 0, 4096}, {"legacy_mirror", 4, 0, 0}, {"ntp1", 1, 0, 128}, {"ntp2", 1, 0, 128}, {"ntp3", 1, 0, 128},
};

static bool validateConfigObject(JsonObjectConst c, String& reason) {
  if (c.isNull() || c.size() == 0) { reason = "empty config"; return false; }
  for (JsonPairConst kv : c) {
    String key = kv.key().c_str();
    if (key == "espnow_channel" || key == "wifi_channel" || key == "uart_baud" || key == "node_id" || key == "mac" || key == "gateway_mac" ||
        key == "ethernet_mode" || key == "static_ip" || key == "static_netmask" || key == "static_gateway" || key == "static_dns" ||
        key == "wifi_ssid" || key == "wifi_password") {
      reason = key + " is local-provisioning-only"; return false;
    }
    if (key == "ntp_servers") {
      JsonVariantConst nv = kv.value();
      if (!nv.is<JsonArrayConst>()) { reason = "ntp_servers must be array"; return false; }
      JsonArrayConst arr = nv.as<JsonArrayConst>();
      if (arr.size() > 4) { reason = "ntp_servers max 4"; return false; }
      for (JsonVariantConst item : arr) if (!item.is<const char*>() || String(item.as<const char*>()).length() > 128) { reason = "invalid ntp server"; return false; }
      continue;
    }
    const KeyRule* rule = nullptr;
    for (const auto& r : kUplinkRules) if (key == r.key) { rule = &r; break; }
    if (!rule) { reason = "unknown setting " + key; return false; }
    JsonVariantConst v = kv.value();
    switch (rule->type) {
      case 1: {
        if (!v.is<const char*>()) { reason = key + " must be string"; return false; }
        String s = v.as<const char*>();
        if ((int)s.length() > (int)rule->maxV) { reason = key + " too long"; return false; }
        if (key == "mqtt_host" && (s.isEmpty() || s.indexOf(' ') >= 0 || s.indexOf('/') >= 0)) { reason = "invalid mqtt_host"; return false; }
        if (key == "log_level" && !(s == "error" || s == "warn" || s == "info" || s == "debug")) { reason = "invalid log_level"; return false; }
        if (key == "ethernet_mode" && !(s == "dhcp" || s == "static")) { reason = "invalid ethernet_mode"; return false; }
        break;
      }
      case 2: {
        if (!v.is<long>() && !v.is<int>()) { reason = key + " must be integer"; return false; }
        long n = v.as<long>();
        if (n < (long)rule->minV || n > (long)rule->maxV) { reason = key + " out of range"; return false; }
        break;
      }
      case 4:
        if (!v.is<bool>()) { reason = key + " must be boolean"; return false; }
        break;
      default: break;
    }
  }
  return true;
}

static bool isConnectivityKey(const String& k) {
  return k == "mqtt_host" || k == "mqtt_port" || k == "mqtt_tls" || k == "mqtt_username" ||
         k == "mqtt_password" || k == "mqtt_client_id" || k == "root_ca";
}

static void applyConfigObject(JsonObjectConst c, bool& needsReconnect, bool& needsTime) {
  needsReconnect = false; needsTime = false;
  for (JsonPairConst kv : c) {
    String k = kv.key().c_str();
    JsonVariantConst v = kv.value();
    if (isConnectivityKey(k)) needsReconnect = true;
    if (k == "mqtt_host") cfg.mqttHost = v.as<String>();
    else if (k == "mqtt_port") cfg.mqttPort = (uint16_t)v.as<int>();
    else if (k == "mqtt_tls") cfg.mqttTls = v.as<bool>();
    else if (k == "mqtt_username") cfg.mqttUser = v.as<String>();
    else if (k == "mqtt_password") cfg.mqttPass = v.as<String>();
    else if (k == "mqtt_client_id") cfg.mqttClientId = v.as<String>();
    else if (k == "telemetry_topic") cfg.telemetryTopic = v.as<String>();
    else if (k == "alert_topic") cfg.alertTopic = v.as<String>();
    else if (k == "legacy_mirror") cfg.legacyMirror = v.as<bool>();
    else if (k == "ethernet_mode") cfg.ethernetDhcp = String(v.as<const char*>()) != "static";
    else if (k == "static_ip") cfg.staticIp = v.as<String>();
    else if (k == "static_netmask") cfg.staticNetmask = v.as<String>();
    else if (k == "static_gateway") cfg.staticGateway = v.as<String>();
    else if (k == "static_dns") cfg.staticDns = v.as<String>();
    else if (k == "wifi_ssid") cfg.wifiSsid = v.as<String>();
    else if (k == "wifi_password") cfg.wifiPass = v.as<String>();
    else if (k == "status_interval_secs") cfg.statusIntervalSecs = (uint32_t)v.as<int>();
    else if (k == "buffer_max_messages") cfg.bufferMax = (uint16_t)v.as<int>();
    else if (k == "reboot_interval_hours") cfg.rebootIntervalHours = (uint32_t)v.as<int>();
    else if (k == "log_level") cfg.logLevel = v.as<String>();
    else if (k == "root_ca") cfg.rootCa = v.as<String>();
    else if (k == "ntp_servers") {
      JsonArrayConst arr = v.as<JsonArrayConst>();
      cfg.ntp1 = arr.size() > 0 ? arr[0].as<String>() : "";
      cfg.ntp2 = arr.size() > 1 ? arr[1].as<String>() : "";
      cfg.ntp3 = arr.size() > 2 ? arr[2].as<String>() : "";
      needsTime = true;
    }
    else if (k == "ntp1") { cfg.ntp1 = v.as<String>(); needsTime = true; }
    else if (k == "ntp2") { cfg.ntp2 = v.as<String>(); needsTime = true; }
    else if (k == "ntp3") { cfg.ntp3 = v.as<String>(); needsTime = true; }
  }
}

static void handleConfigCommand(const String& payload) {
  JsonDocument d;
  if (deserializeJson(d, payload)) { Serial.println("[CFG] invalid JSON command"); return; }
  String assignmentId = d["assignment_id"] | "";
  String targetKind = d["target_kind"] | "";
  String targetId = d["target_id"] | "";
  if (targetId.isEmpty()) targetId = d["target_kind"].is<const char*>() ? "" : String(d["target_id"].as<const char*>());
  int revision = d["revision"] | 0;
  String nonce = d["nonce"] | "";
  JsonObjectConst next = d["config"].as<JsonObjectConst>();
  if (assignmentId.isEmpty() || targetKind.isEmpty() || next.isNull()) {
    Serial.println("[CFG] command missing fields");
    return;
  }
  // Configs for Gateway 1 or nodes behind it are forwarded over the framed
  // UART link. Gateway 1 applies/relays them and returns a config ACK.
  if (targetKind != FW_KIND) {
    if (!g1Seen) {
      publishAck(assignmentId, targetKind, targetId, revision, nonce, "rejected", "Gateway 1 UART link is not ready");
      return;
    }
    if (targetKind != "gateway-radio" && targetKind != "node-panel" && targetKind != "node-alert") {
      publishAck(assignmentId, targetKind, targetId, revision, nonce, "rejected", "unsupported target_kind");
      return;
    }
    if (!sendJsonFrame(pmp::FRAME_CONFIG, payload)) {
      publishAck(assignmentId, targetKind, targetId, revision, nonce, "rejected", "failed to forward config to Gateway 1");
    }
    return;
  }
  String reason;
  if (!validateConfigObject(next, reason)) {
    publishAck(assignmentId, targetKind, targetId, revision, nonce, "rejected", reason);
    return;
  }
  publishAck(assignmentId, targetKind, targetId, revision, nonce, "delivered");

  String previous = configToString();
  bool needsReconnect = false, needsTime = false;
  applyConfigObject(next, needsReconnect, needsTime);
  if (!needsReconnect) {
    cfg.configRevision = revision;
    saveConfig();
    if (needsTime) { timeConfigured = false; configureTime(); }
    publishAck(assignmentId, targetKind, targetId, revision, nonce, "applied");
    publishStatus();
    return;
  }

  // Two-phase apply for connectivity settings: persist LKG, save trial marker,
  // then reconnect. Failure within 90s restores the last-known-good profile.
  if (!prefs.putString("lkg", previous.c_str())) {
    publishAck(assignmentId, targetKind, targetId, revision, nonce, "rejected", "failed to persist LKG");
    return;
  }
  JsonDocument trial;
  trial["assignment_id"] = assignmentId;
  trial["target_kind"] = targetKind;
  trial["target_id"] = targetId;
  trial["revision"] = revision;
  trial["nonce"] = nonce;
  String trialStr; serializeJson(trial, trialStr);
  prefs.putString("cfg_trial", trialStr.c_str());
  prefs.putULong("cfg_trial_ms", millis());
  cfg.configRevision = revision;
  saveConfig();
  mqttDisconnect();
  timeConfigured = false;
  mqttTryConnect(true);
}

static void checkConfigTrial() {
  String trialStr = prefs.getString("cfg_trial", "");
  if (trialStr.isEmpty()) return;
  if (mqttConnected()) {
    JsonDocument t;
    if (!deserializeJson(t, trialStr)) {
      // Report success via the new broker, including when the trial record was
      // loaded from NVS after a reboot.
      publishAck(t["assignment_id"] | "", t["target_kind"] | "", t["target_id"] | "", t["revision"] | 0,
                 t["nonce"] | "", "applied", "new MQTT connection established");
    }
    prefs.remove("cfg_trial");
    prefs.remove("cfg_trial_ms");
    publishStatus();
    return;
  }
  uint32_t started = prefs.getULong("cfg_trial_ms", millis());
  if (millis() - started > 90000UL && !cfg.mqttHost.isEmpty()) {
    String lkg = prefs.getString("lkg", "");
    if (!lkg.isEmpty()) {
      JsonDocument old;
      if (!deserializeJson(old, lkg)) {
        String oldJson; serializeJson(old, oldJson);
        prefs.putString(cfgKey().c_str(), oldJson.c_str());
        loadConfig();
        Serial.println("[CFG] trial failed after 90s; restored last-known-good");
        mqttDisconnect();
        mqttTryConnect(true);
        JsonDocument t; deserializeJson(t, trialStr);
        // Report rollback on the restored (old) broker.
        publishAck(t["assignment_id"] | "", t["target_kind"] | "", t["target_id"] | "", t["revision"] | 0,
                   t["nonce"] | "", "rolled_back", "new MQTT connection failed within 90s; restored last-known-good");
      }
    }
    prefs.remove("cfg_trial");
    prefs.remove("cfg_trial_ms");
  }
}

// ============================================================================
// Gateway 1 serial link + frame handling
// ============================================================================
pmp::StreamDecoder g1Decoder;
static bool sendFrame(uint8_t kind, uint16_t seq, const std::vector<uint8_t>& payload, uint8_t flags = 0, uint16_t ack = 0) {
  pmp::Frame f;
  f.kind = kind; f.seq = seq; f.ack = ack; f.flags = flags; f.payload = payload;
  std::vector<uint8_t> wire;
  if (!pmp::encodeFrame(f, wire)) return false;
  G1Uart.write(wire.data(), wire.size());
  return true;
}
static bool sendJsonFrame(uint8_t kind, const String& json, uint16_t seq, uint8_t flags) {
  std::vector<uint8_t> p(json.begin(), json.end());
  return sendFrame(kind, seq, p, flags, 0);
}

static void markG1Seen() {
  g1Seen = true;
  lastG1SeenMs = millis();
}

static void publishTelemetryJson(const String& raw) {
  JsonDocument d;
  if (deserializeJson(d, raw)) {
    Serial.println("[G1] telemetry JSON parse failed");
    return;
  }
  JsonObject o = d.as<JsonObject>();
  int64_t now = epochNow();
  if (now > 0) o["gateway_ts"] = now;
  o["gateway_id"] = cfg.gateway;
  String out; serializeJson(d, out);
  enqueueOrPublish(topicFor("telemetry"), out, false);
  if (cfg.legacyMirror) enqueueOrPublish(cfg.telemetryTopic, out, false);
}

static void publishAlertJson(const String& raw) {
  JsonDocument d;
  if (deserializeJson(d, raw)) return;
  JsonObject o = d.as<JsonObject>();
  int64_t now = epochNow();
  if (now > 0) o["gateway_ts"] = now;
  o["gateway_id"] = cfg.gateway;
  if (o["device"].isNull()) o["device"] = "POWER_ALERT";
  if (o["node_id"].isNull() && o["node"].is<const char*>()) o["node_id"] = o["node"].as<const char*>();
  String out; serializeJson(d, out);
  enqueueOrPublish(topicFor("alert"), out, true);
  if (cfg.legacyMirror) enqueueOrPublish(cfg.alertTopic, out, true);
}

static void processSerialFrames(const std::vector<pmp::Frame>& frames) {
  for (const auto& f : frames) {
    if (f.kind == pmp::FRAME_OTA_ACK) {
      if (relayActive) {
        relayAckStatus = f.payload.empty() ? 1 : f.payload[0];
        relayAckSeq = (int)f.ack;
        if (f.payload.size() > 1) {
          relayAckReason = "";
          for (size_t i = 1; i < f.payload.size(); ++i) relayAckReason += (char)f.payload[i];
        }
      }
      continue;
    }
    String text;
    text.reserve(f.payload.size());
    for (uint8_t b : f.payload) text += (char)b;
    switch (f.kind) {
      case pmp::FRAME_TELEMETRY_JSON:
        markG1Seen();
        publishTelemetryJson(text);
        break;
      case pmp::FRAME_ALERT:
        markG1Seen();
        publishAlertJson(text);
        break;
      case pmp::FRAME_STATUS:
        markG1Seen();
        lastG1Status = text;
        break;
      case pmp::FRAME_HELLO:
        markG1Seen();
        lastG1Error = "";
        lastG1Status = "";
        Serial.println("[G1] hello/capabilities received");
        break;
      case pmp::FRAME_HEARTBEAT:
        markG1Seen();
        break;
      case pmp::FRAME_OTA_RESULT: {
        relayResultSeen = true;
        JsonDocument d;
        if (!deserializeJson(d, text)) relayResultJobId = d["job_id"] | "";
        if (!relayResultJobId.isEmpty()) publishMqtt(topicFor("ota/progress"), text);
        mqtt.loop();
        break;
      }
      case pmp::FRAME_CONFIG_ACK:
        publishMqtt(topicFor("config/ack"), text);
        mqtt.loop();
        break;
      case pmp::FRAME_EVENT:
        publishMqtt(topicFor("event"), text);
        mqtt.loop();
        break;
      default:
        break;
    }
  }
}

static void drainG1() {
  std::vector<uint8_t> buf;
  while (G1Uart.available()) {
    uint8_t tmp[128];
    size_t n = 0;
    while (G1Uart.available() && n < sizeof(tmp)) tmp[n++] = (uint8_t)G1Uart.read();
    auto frames = g1Decoder.feed(tmp, n);
    if (!frames.empty()) processSerialFrames(frames);
  }
}

static void sendHelloG2() {
  String hello = "{\"role\":\"gateway-uplink\",\"firmware\":\"" FW_VERSION "\",\"protocol\":2}";
  sendJsonFrame(pmp::FRAME_HELLO, hello);
}

// ============================================================================
// OTA helpers
// ============================================================================
static bool openHttp(const String& url, WiFiClientSecure& tlsClient, HTTPClient& http, int& httpCode) {
  http.setTimeout(15000);
  http.setFollowRedirects(HTTPC_STRICT_FOLLOW_REDIRECTS);
  bool ok;
  if (url.startsWith("https://")) {
#if defined(PM_INSECURE_TLS)
    tlsClient.setInsecure();
#else
    if (!cfg.rootCa.isEmpty()) tlsClient.setCACert(cfg.rootCa.c_str());
    else { Serial.println("[OTA] HTTPS without root_ca rejected"); return false; }
#endif
    ok = http.begin(tlsClient, url);
  } else if (url.startsWith("http://")) {
    ok = http.begin(plainClient, url);
  } else {
    return false;
  }
  if (!ok) return false;
  httpCode = http.GET();
  return httpCode == HTTP_CODE_OK;
}

static void saveTrialRecord(const String& jobId, const String& version, uint32_t versionCode, const String& artifactId) {
  JsonDocument d;
  d["job_id"] = jobId; d["version"] = version; d["version_code"] = versionCode; d["artifact_id"] = artifactId;
  String s; serializeJson(d, s);
  prefs.putString("ota_trial", s.c_str());
  trialRecordLoaded = true; trialHandled = false;
  trialJobId = jobId; trialVersion = version; trialVersionCode = versionCode;
  trialDeadlineMs = millis() + 35000UL;
}

static void loadTrialRecord() {
  String s = prefs.getString("ota_trial", "");
  if (s.isEmpty()) { trialRecordLoaded = false; return; }
  JsonDocument d;
  if (deserializeJson(d, s)) { prefs.remove("ota_trial"); trialRecordLoaded = false; return; }
  trialRecordLoaded = true; trialHandled = false;
  trialJobId = d["job_id"] | "";
  trialVersion = d["version"] | "";
  trialVersionCode = d["version_code"] | 0;
  trialDeadlineMs = millis() + 35000UL;
}

static void checkTrialBoot() {
  if (!trialRecordLoaded || trialHandled) return;
  if (String(FW_VERSION) == trialVersion && (uint32_t)FW_VERSION_CODE == trialVersionCode) {
    // New firmware is running. Confirm only after network + MQTT; G1 link is
    // required too, with a 35s grace window before automatic rollback.
    bool healthy = mqttConnected() && g1Seen;
    if (healthy) {
      esp_err_t err = esp_ota_mark_app_valid_cancel_rollback();
      if (err != ESP_OK) Serial.printf("[OTA] mark valid failed: %d\n", err);
      publishProgress(trialJobId, "healthy", 100, trialVersionCode, trialVersionCode, nullptr, "trial boot health checks passed");
      Serial.println("[OTA] trial firmware confirmed");
      trialHandled = true;
      prefs.remove("ota_trial");
    } else if ((int32_t)(millis() - trialDeadlineMs) >= 0) {
      Serial.println("[OTA] trial health timeout; rolling back");
      // Best effort report before reset; broker may not be reachable yet.
      publishProgress(trialJobId, "rolling_back", 0, 0, 0, "trial_timeout", "health checks failed within 35s; rolling back");
      delay(150);
      esp_ota_mark_app_invalid_rollback_and_reboot();
    }
  } else {
    // Old firmware is running after a failed trial: report rollback once online.
    if (mqttConnected()) {
      publishProgress(trialJobId, "rolled_back", 0, 0, 0, "trial_failed", "bootloader rolled back to previous firmware");
      Serial.println("[OTA] reported rollback to previous firmware");
      trialHandled = true;
      prefs.remove("ota_trial");
    }
  }
}

/// Direct OTA for Gateway 2 itself. Blocks the main loop during download/write
/// but pumps MQTT keepalive/progress and never interrupts the inactive-slot
/// write; alert telemetry relay is paused during this window (UI shows gap).
static void handleDirectOta(JsonDocument& cmd) {
  String jobId = cmd["job_id"] | "";
  String targetKind = cmd["target_kind"] | "";
  String url = cmd["url"] | "";
  String version = cmd["version"] | "";
  long bytesTotal = cmd["manifest"]["size"] | 0;
  publishProgress(jobId, "offered", 0, 0, bytesTotal);
  if (targetKind != FW_KIND) {
    publishProgress(jobId, "failed", 0, 0, bytesTotal, "wrong_kind", "gateway-uplink received mismatched target");
    return;
  }
  String manifestJson;
  serializeJson(cmd["manifest"], manifestJson);
  String signature = cmd["signature"] | "";
  String publicKey = cmd["public_key"] | "";
  pmp::OtaInfo info;
  String err = pmp::verifyManifest(manifestJson, signature, publicKey, info, FW_KIND, FW_HARDWARE_MODEL, FW_VERSION_CODE);
  if (!err.isEmpty()) {
    publishProgress(jobId, "failed", 0, 0, bytesTotal, err.c_str(), "manifest rejected before download");
    return;
  }
  String artifactId = info.artifact_id;

  publishProgress(jobId, "downloading", 5, 0, bytesTotal);
  HTTPClient http;
  WiFiClientSecure tlsClient;
  int httpCode = 0;
  if (!openHttp(url, tlsClient, http, httpCode)) {
    publishProgress(jobId, "failed", 5, 0, bytesTotal, "download_failed", "artifact URL request failed");
    http.end();
    return;
  }
  int contentLen = http.getSize();
  if (contentLen > 0 && (uint32_t)contentLen != info.size) {
    publishProgress(jobId, "failed", 5, 0, bytesTotal, "size_mismatch", "content-length does not match signed manifest");
    http.end();
    return;
  }
  const esp_partition_t* updatePart = esp_ota_get_next_update_partition(nullptr);
  if (!updatePart) {
    publishProgress(jobId, "failed", 5, 0, bytesTotal, "no_ota_partition", "no inactive OTA partition found");
    http.end();
    return;
  }
  if (!Update.begin(info.size, U_FLASH)) {
    publishProgress(jobId, "failed", 5, 0, bytesTotal, "ota_begin_failed", Update.errorString());
    http.end();
    return;
  }
  mbedtls_sha256_context sha;
  mbedtls_sha256_init(&sha);
  mbedtls_sha256_starts(&sha, 0);
  WiFiClient* stream = http.getStreamPtr();
  uint8_t buf[1024];
  size_t done = 0;
  int lastPct = -1;
  uint32_t lastLoop = millis();
  bool writeOk = true;
  const char* writeErr = nullptr;
  while (done < info.size) {
    size_t want = info.size - done;
    if (want > sizeof(buf)) want = sizeof(buf);
    int avail = stream->available();
    if (avail <= 0) {
      if (millis() - lastLoop > 15000) { writeOk = false; writeErr = "download_timeout"; break; }
      mqtt.loop();
      delay(2);
      continue;
    }
    int n = stream->readBytes(buf, want > (size_t)avail ? (size_t)avail : want);
    if (n <= 0) { writeOk = false; writeErr = "download_failed"; break; }
    lastLoop = millis();
    mbedtls_sha256_update(&sha, buf, n);
    if (Update.write(buf, n) != (size_t)n) { writeOk = false; writeErr = "flash_write_failed"; break; }
    done += n;
    int pct = 10 + (int)((done * 75ULL) / info.size);
    if (pct >= lastPct + 5) {
      lastPct = pct;
      publishProgress(jobId, "transferring", pct, done, info.size);
    }
    mqtt.loop();
  }
  http.end();
  uint8_t digest[32];
  mbedtls_sha256_finish(&sha, digest);
  mbedtls_sha256_free(&sha);
  if (!writeOk) {
    Update.abort();
    publishProgress(jobId, "failed", lastPct < 0 ? 10 : lastPct, done, info.size, writeErr, "firmware transfer failed");
    return;
  }
  String actualHash = pmp::bytesToHex(digest, 32);
  publishProgress(jobId, "verifying", 90, done, info.size);
  if (!actualHash.equalsIgnoreCase(info.sha256)) {
    Update.abort();
    publishProgress(jobId, "failed", 90, done, info.size, "sha256_mismatch", "downloaded image hash does not match manifest");
    return;
  }
  if (!Update.end(true)) {
    publishProgress(jobId, "failed", 92, done, info.size, "ota_end_failed", Update.errorString());
    return;
  }
  saveTrialRecord(jobId, info.version, info.version_code, artifactId);
  publishProgress(jobId, "rebooting", 96, done, info.size);
  Serial.println("[OTA] direct image written; rebooting into trial slot");
  delay(250);
  ESP.restart();
}

static bool waitRelayAck(uint16_t seq, uint32_t timeoutMs, String& reason) {
  uint32_t start = millis();
  relayAckSeq = -1;
  while (millis() - start < timeoutMs) {
    mqtt.loop();
    std::vector<uint8_t> incoming;
    while (G1Uart.available()) incoming.push_back((uint8_t)G1Uart.read());
    if (!incoming.empty()) {
      auto frames = g1Decoder.feed(incoming.data(), incoming.size());
      processSerialFrames(frames);
    }
    if (relayAckSeq == (int)seq) {
      reason = relayAckReason;
      return relayAckStatus == 0;
    }
    // A queued/failed OTA_RESULT from G1 (e.g. alert node asleep) ends the wait
    // immediately; the relay handler sees relayResultSeen and stops streaming.
    if (relayResultSeen && !activeRelayJobId.isEmpty() && relayResultJobId == activeRelayJobId) {
      reason = "g1_result";
      return false;
    }
    delay(2);
  }
  reason = "ack_timeout";
  return false;
}

static void waitRelayResult(const String& jobId, uint32_t timeoutMs) {
  uint32_t start = millis();
  relayResultSeen = false;
  relayResultJobId = "";
  while (millis() - start < timeoutMs) {
    pumpMqtt();
    drainG1();
    if (relayResultSeen && relayResultJobId == jobId) return;
    if (!mqttConnected() && mqtt.state() == MQTT_CONNECT_BAD_CREDENTIALS) break;
    delay(5);
  }
  publishProgress(jobId, "failed", 95, 0, 0, "relay_timeout", "no OTA result from Gateway 1 within timeout");
}

/// Relay OTA for Gateway 1 or a node behind Gateway 1:
/// verify -> stream HTTP chunks to G1 with stop-and-wait ACK -> wait result.
static void handleRelayOta(JsonDocument& cmd) {
  String jobId = cmd["job_id"] | "";
  String targetKind = cmd["target_kind"] | "";
  String targetId = cmd["target_id"] | "";
  String targetName = cmd["target_name"] | "";
  String url = cmd["url"] | "";
  long bytesTotal = cmd["manifest"]["size"] | 0;
  publishProgress(jobId, "offered", 0, 0, bytesTotal);
  if (!g1Seen && millis() - lastG1SeenMs > 15000) {
    publishProgress(jobId, "failed", 0, 0, bytesTotal, "g1_offline", "Gateway 1 UART link is not ready");
    return;
  }
  String manifestJson;
  serializeJson(cmd["manifest"], manifestJson);
  String signature = cmd["signature"] | "";
  String publicKey = cmd["public_key"] | "";
  pmp::OtaInfo info;
  // As a bridge, verify the signature and target compatibility, not G2's own
  // version floor; the target device enforces its own anti-rollback version.
  String err = pmp::verifyManifest(manifestJson, signature, publicKey, info, targetKind.c_str(), "esp32", 0);
  if (!err.isEmpty()) {
    publishProgress(jobId, "failed", 0, 0, bytesTotal, err.c_str(), "bridge rejected manifest before relay");
    return;
  }

  publishProgress(jobId, "downloading", 5, 0, bytesTotal);
  HTTPClient http;
  WiFiClientSecure tlsClient;
  int httpCode = 0;
  if (!openHttp(url, tlsClient, http, httpCode)) {
    publishProgress(jobId, "failed", 5, 0, bytesTotal, "download_failed", "artifact URL request failed");
    http.end();
    return;
  }
  int contentLen = http.getSize();
  if (contentLen > 0 && (uint32_t)contentLen != info.size) {
    publishProgress(jobId, "failed", 5, 0, bytesTotal, "size_mismatch", "content-length mismatch");
    http.end();
    return;
  }

  // Begin frame: JSON metadata. G1 verifies again and checks node awake/battery.
  relayActive = true;
  relayResultSeen = false;
  relayResultJobId = "";
  activeRelayJobId = jobId;
  relayAckSeq = -1;
  JsonDocument beginDoc;
  beginDoc["job_id"] = jobId;
  beginDoc["target_kind"] = targetKind;
  beginDoc["target_id"] = targetId;
  beginDoc["target_name"] = targetName;
  beginDoc["target_mac"] = cmd["target_mac"] | "";
  beginDoc["node_id"] = cmd["node_id"] | "";
  beginDoc["version"] = info.version;
  beginDoc["size"] = info.size;
  beginDoc["sha256"] = info.sha256;
  beginDoc["manifest_json"] = manifestJson;
  beginDoc["signature"] = signature;
  beginDoc["public_key"] = publicKey;
  String beginJson; serializeJson(beginDoc, beginJson);
  if (!sendJsonFrame(pmp::FRAME_OTA_BEGIN, beginJson, 0, pmp::FLAG_ACK_REQUIRED)) {
    relayActive = false; http.end();
    publishProgress(jobId, "failed", 5, 0, bytesTotal, "uart_send_failed", "could not send OTA_BEGIN to G1");
    return;
  }
  String ackReason;
  if (!waitRelayAck(0, 8000, ackReason)) {
    relayActive = false; http.end();
    // G1 may report a deferral in OTA_RESULT; if it did, it was already relayed.
    if (relayResultSeen && relayResultJobId == jobId) return;
    publishProgress(jobId, "failed", 5, 0, bytesTotal, "g1_rejected", ackReason.length() ? ackReason.c_str() : "OTA_BEGIN not acknowledged by G1");
    return;
  }

  WiFiClient* stream = http.getStreamPtr();
  std::vector<uint8_t> chunk(pmp::SERIAL_OTA_CHUNK);
  const uint16_t totalChunks = (uint16_t)((info.size + pmp::SERIAL_OTA_CHUNK - 1) / pmp::SERIAL_OTA_CHUNK);
  size_t done = 0;
  uint16_t seq = 1;
  int lastPct = -1;
  bool ok = true;
  const char* failCode = nullptr;
  uint32_t lastData = millis();
  while (done < info.size && ok) {
    size_t want = info.size - done;
    if (want > pmp::SERIAL_OTA_CHUNK) want = pmp::SERIAL_OTA_CHUNK;
    size_t got = 0;
    uint32_t readStart = millis();
    while (got < want && millis() - readStart < 20000) {
      int avail = stream->available();
      if (avail <= 0) { mqtt.loop(); delay(2); continue; }
      size_t toRead = want - got;
      if (toRead > (size_t)avail) toRead = (size_t)avail;
      int n = stream->readBytes(chunk.data() + got, toRead);
      if (n > 0) { got += n; lastData = millis(); }
    }
    if (got != want) { ok = false; failCode = "download_failed"; break; }
    chunk.resize(got);
    bool sent = false;
    String lastReason;
    for (int attempt = 0; attempt < 5 && !sent; ++attempt) {
      sendFrame(pmp::FRAME_OTA_CHUNK, seq, chunk, pmp::FLAG_ACK_REQUIRED);
      if (waitRelayAck(seq, 2500, lastReason)) sent = true;
      else if (relayResultSeen && relayResultJobId == jobId) { ok = false; failCode = "deferred_or_failed"; break; }
    }
    chunk.resize(pmp::SERIAL_OTA_CHUNK);
    if (!sent) { ok = false; if (!failCode) failCode = "chunk_not_acked"; break; }
    done += got;
    seq++;
    int pct = 10 + (int)((done * 80ULL) / info.size);
    if (pct >= lastPct + 5) {
      lastPct = pct;
      publishProgress(jobId, "transferring", pct, done, info.size);
    }
  }
  http.end();
  (void)totalChunks; (void)lastData;
  if (!ok) {
    relayActive = false;
    if (relayResultSeen && relayResultJobId == jobId) return;
    publishProgress(jobId, "failed", lastPct < 0 ? 10 : lastPct, done, info.size, failCode ? failCode : "relay_failed", "chunk relay to G1 failed");
    return;
  }
  // End frame; G1 verifies (gateway-radio) or waits for node OTA result.
  sendFrame(pmp::FRAME_OTA_END, 0, {}, pmp::FLAG_ACK_REQUIRED);
  waitRelayAck(0, 5000, ackReason);
  publishProgress(jobId, "verifying", 92, done, info.size);
  waitRelayResult(jobId, targetKind == "gateway-radio" ? 90000UL : 600000UL);
  relayActive = false;
}

static void handleOtaCommand(const String& payload) {
  JsonDocument cmd;
  if (deserializeJson(cmd, payload)) {
    Serial.println("[OTA] invalid command JSON");
    return;
  }
  String jobId = cmd["job_id"] | "";
  String targetKind = cmd["target_kind"] | "";
  if (jobId.isEmpty()) return;
  if (targetKind == FW_KIND) {
    directOtaRunning = true;
    handleDirectOta(cmd);
    directOtaRunning = false;
  } else if (targetKind == "gateway-radio" || targetKind == "node-panel" || targetKind == "node-alert") {
    handleRelayOta(cmd);
  } else {
    publishProgress(jobId, "failed", 0, 0, cmd["manifest"]["size"] | 0, "wrong_kind", "unsupported target_kind");
  }
}

// ============================================================================
// Setup / loop
// ============================================================================
void setup() {
  Serial.begin(115200);
  delay(200);
  G1Uart.begin(115200, SERIAL_8N1, PIN_UART_RX, PIN_UART_TX);
  prefs.begin("pm-uplink", false);
  loadConfig();
  loadTrialRecord();
  bootMs = millis();
  lastG1SeenMs = millis();  // grace for G1 to boot
  Serial.println();
  Serial.println("=== Power Monitoring Gateway 2 v" FW_VERSION " ===");
  Serial.println(configToString().indexOf("\"mqtt_password\":\"\"") >= 0 ? "[CFG] provision via USB serial JSON (mqtt_host is empty)" : "[CFG] loaded");
  startNetwork();
  sendHelloG2();
}

void loop() {
  provisionConsole();
  if (networkUp()) {
    configureTime();
    if (!mqtt.connected()) mqttTryConnect(false);
  }
  if (mqtt.connected()) {
    mqtt.loop();
    checkConfigTrial();
    checkTrialBoot();
  }

  drainG1();
  if (g1Seen && millis() - lastG1SeenMs > 15000) {
    g1Seen = false;
    lastG1Error = "heartbeat timeout";
    lastG1Status = "";
  }

  if (hasPendingConfig) {
    hasPendingConfig = false;
    String p = pendingConfig; pendingConfig = "";
    handleConfigCommand(p);
  }
  if (hasPendingOta) {
    hasPendingOta = false;
    String p = pendingOta; pendingOta = "";
    handleOtaCommand(p);
  }
  if (hasPendingReboot) {
    hasPendingReboot = false;
    if (!relayActive && !directOtaRunning) {
      Serial.println("[CMD] reboot requested; restarting");
      delay(150);
      ESP.restart();
    }
  }

  uint32_t now = millis();
  if (mqttConnected() && now - lastStatusMs >= cfg.statusIntervalSecs * 1000UL) publishStatus();
  if (now - lastHeartbeatMs >= 5000UL) {
    lastHeartbeatMs = now;
    sendFrame(pmp::FRAME_HEARTBEAT, txSeq++, {}, pmp::FLAG_ACK_REQUIRED);
    if (now - lastG1SeenMs > 12000) { sendHelloG2(); lastG1SeenMs = now; }
    flushQueues();
  }
  if (cfg.rebootIntervalHours > 0 && !relayActive && !directOtaRunning && !hasPendingConfig && !hasPendingOta &&
      now - bootMs >= cfg.rebootIntervalHours * 3600000UL) {
    Serial.println("[SYS] maintenance reboot");
    delay(150);
    ESP.restart();
  }
  delay(5);
}

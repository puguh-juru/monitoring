// Shared ESP-NOW OTA + configuration receiver for panel and alert nodes.
// Handles: fragmented metadata/config, signed manifest verification, inactive
// slot streaming with per-chunk ACK, trial boot result reporting.
#pragma once
#include <Arduino.h>
#include <ArduinoJson.h>
#include <Preferences.h>
#include <Update.h>
#include <esp_ota_ops.h>
#include <esp_now.h>
#include <mbedtls/sha256.h>
#include <functional>
#include "ota_verify.hpp"
#include "espnow_ota.hpp"

namespace pmp {

struct NodeSettings {
  // Panel
  uint32_t cadenceSecs = 5;
  uint8_t modbusSlaveId = 5;
  // Alert
  uint32_t debounceMs = 1000;
  uint32_t backupWakeSecs = 300;
  uint32_t retryWakeSecs = 30;
  float batteryMinPercent = 35.0f;
  uint32_t otaWindowSecs = 600;
  // Common
  bool otaEnabled = true;
  String logLevel = "info";
  uint32_t configRevision = 0;
};

class NodeOtaReceiver {
 public:
  NodeSettings settings;
  bool settingsChanged = false;

  void begin(const String& nodeId, const String& kind, const uint8_t g1mac[6]) {
    nodeId_ = nodeId; kind_ = kind; memcpy(g1mac_, g1mac, 6);
    prefs_.begin("pmnode", false);
    loadSettings();
    // Register G1 as ESP-NOW peer.
    if (!esp_now_is_peer_exist(g1mac)) {
      esp_now_peer_info_t peer;
      memset(&peer, 0, sizeof(peer));
      memcpy(peer.peer_addr, g1mac, 6);
      peer.channel = 0; peer.ifidx = WIFI_IF_STA; peer.encrypt = false;
      esp_now_add_peer(&peer);
    }
    reportTrialResultAtBoot();
  }

  bool otaActive() const { return state_ == META || state_ == RECEIVING; }

  /// Abort an in-flight OTA because a higher-priority event happened (outage).
  void abortForPreemption(const String& reason) {
    if (state_ == META || state_ == RECEIVING) {
      Update.abort();
      mbedtls_sha256_free(&sha_);
      mbedtls_sha256_init(&sha_);
    }
    if (state_ != IDLE && !jobId_.isEmpty()) {
      sendResult("queued", "", reason);
    }
    state_ = IDLE;
    metaBuf_ = "";
    cfgBuf_ = "";
  }

  /// Send a previously queued trial-boot result a few times. Safe to call often.
  void service(uint32_t nowMs) {
    if (!trialResult_.isEmpty() && trialSendsLeft_ > 0 && nowMs - lastTrialSendMs_ > 700) {
      lastTrialSendMs_ = nowMs;
      trialSendsLeft_--;
      sendRaw(g1mac_, EN_OTA_RESULT, 0, 0, 0, (const uint8_t*)trialResult_.c_str(), trialResult_.length());
      if (trialSendsLeft_ == 0) {
        trialResult_ = "";
        prefs_.remove("ota_trial");
      }
    }
  }

  /// Flush trial result immediately (used by alert node before deep sleep).
  void flushTrialResultNow() {
    if (trialResult_.isEmpty()) return;
    for (int i = 0; i < 3; ++i) {
      sendRaw(g1mac_, EN_OTA_RESULT, 0, 0, 0, (const uint8_t*)trialResult_.c_str(), trialResult_.length());
      delay(20);
    }
    trialResult_ = "";
    prefs_.remove("ota_trial");
  }

  /// Process one datagram received over ESP-NOW (called from the main loop).
  void handlePacket(const uint8_t* mac, const uint8_t* data, size_t len) {
    EspNowOtaHeader h;
    const uint8_t* payload = nullptr;
    if (!parseEspNowOta(data, len, h, payload)) return;
    switch (h.type) {
      case EN_OTA_META: handleMetaFragment(h, payload); break;
      case EN_OTA_DATA: handleDataChunk(h, payload); break;
      case EN_OTA_END: handleEnd(); break;
      case EN_CONFIG: handleConfigFragment(h, payload); break;
      default: break;
    }
  }

 private:
  enum State { IDLE = 0, META = 1, RECEIVING = 2 };
  Preferences prefs_;
  String nodeId_, kind_;
  uint8_t g1mac_[6] = {0};
  State state_ = IDLE;
  String jobId_;
  OtaInfo info_;
  String metaBuf_, cfgBuf_;
  uint16_t expectedMetaSeq_ = 0, expectedCfgSeq_ = 0;
  uint16_t expectedChunk_ = 0;
  uint32_t bytesDone_ = 0;
  mbedtls_sha256_context sha_;
  String trialResult_;
  int trialSendsLeft_ = 0;
  uint32_t lastTrialSendMs_ = 0;

  void loadSettings() {
    String s = prefs_.getString("cfg", "");
    if (s.isEmpty()) return;
    JsonDocument d;
    if (deserializeJson(d, s)) return;
    settings.cadenceSecs = d["cadence_secs"] | settings.cadenceSecs;
    settings.modbusSlaveId = d["modbus_slave_id"] | settings.modbusSlaveId;
    settings.debounceMs = d["debounce_ms"] | settings.debounceMs;
    settings.backupWakeSecs = d["backup_wake_secs"] | settings.backupWakeSecs;
    settings.retryWakeSecs = d["retry_wake_secs"] | settings.retryWakeSecs;
    settings.batteryMinPercent = d["battery_min_percent"] | settings.batteryMinPercent;
    settings.otaWindowSecs = d["ota_window_secs"] | settings.otaWindowSecs;
    settings.otaEnabled = d["ota_enabled"] | settings.otaEnabled;
    settings.logLevel = d["log_level"] | settings.logLevel;
    settings.configRevision = d["config_revision"] | settings.configRevision;
  }

  void saveSettings() {
    JsonDocument d;
    d["cadence_secs"] = settings.cadenceSecs;
    d["modbus_slave_id"] = settings.modbusSlaveId;
    d["debounce_ms"] = settings.debounceMs;
    d["backup_wake_secs"] = settings.backupWakeSecs;
    d["retry_wake_secs"] = settings.retryWakeSecs;
    d["battery_min_percent"] = settings.batteryMinPercent;
    d["ota_window_secs"] = settings.otaWindowSecs;
    d["ota_enabled"] = settings.otaEnabled;
    d["log_level"] = settings.logLevel;
    d["config_revision"] = settings.configRevision;
    String s; serializeJson(d, s);
    prefs_.putString("cfg", s.c_str());
  }

  size_t sendRaw(const uint8_t mac[6], uint8_t type, uint8_t flags, uint16_t seq, uint32_t total,
                 const uint8_t* data, size_t len) {
    uint8_t buf[sizeof(EspNowOtaHeader) + EN_OTA_MAX_DATA];
    size_t n = buildEspNowOta(buf, sizeof(buf), type, flags, seq, total, data, len);
    if (!n) return 0;
    return esp_now_send(mac, buf, n) == ESP_OK ? n : 0;
  }

  void sendAck(uint16_t seq, bool ok, const String& reason = "") {
    std::vector<uint8_t> p(reason.begin(), reason.end());
    if (p.size() > EN_OTA_MAX_DATA) p.resize(EN_OTA_MAX_DATA);
    sendRaw(g1mac_, EN_OTA_ACK, ok ? EN_FLAG_OK : EN_FLAG_NACK, seq, 0, p.empty() ? nullptr : p.data(), p.size());
  }

  void sendResult(const char* state, const char* error = "", const String& reason = "") {
    JsonDocument d;
    d["job_id"] = jobId_;
    d["state"] = state;
    d["progress"] = (strcmp(state, "healthy") == 0) ? 100 : 0;
    d["version"] = info_.version;
    d["version_code"] = info_.version_code;
    if (error && *error) d["error"] = error;
    if (reason.length()) d["reason"] = reason;
    String s; serializeJson(d, s);
    for (int i = 0; i < 2; ++i) sendRaw(g1mac_, EN_OTA_RESULT, 0, 0, 0, (const uint8_t*)s.c_str(), s.length());
  }

  void reportTrialResultAtBoot() {
    String s = prefs_.getString("ota_trial", "");
    if (s.isEmpty()) return;
    JsonDocument d;
    if (deserializeJson(d, s)) { prefs_.remove("ota_trial"); return; }
    jobId_ = d["job_id"] | "";
    info_.version = d["version"] | "";
    info_.version_code = d["version_code"] | 0;
    JsonDocument r;
    r["job_id"] = jobId_;
    if (String(FW_VERSION) == info_.version && (uint32_t)FW_VERSION_CODE == info_.version_code) {
      esp_ota_mark_app_valid_cancel_rollback();
      r["state"] = "healthy";
      r["progress"] = 100;
      r["version"] = info_.version;
      r["version_code"] = info_.version_code;
      r["reason"] = "trial boot health checks passed";
    } else {
      r["state"] = "rolled_back";
      r["error"] = "trial_failed";
      r["reason"] = "bootloader rolled back to previous firmware";
    }
    serializeJson(r, trialResult_);
    trialSendsLeft_ = 5;
    lastTrialSendMs_ = 0;
  }

  bool verifyMeta(const String& metaJson) {
    JsonDocument m;
    if (deserializeJson(m, metaJson)) return false;
    jobId_ = m["job_id"] | "";
    String manifestJson = m["manifest_json"] | "";
    if (manifestJson.isEmpty()) return false;
    String signature = m["signature"] | "";
    String publicKey = m["public_key"] | "";
    String err = verifyManifest(manifestJson, signature, publicKey, info_, kind_.c_str(), FW_HARDWARE_MODEL, FW_VERSION_CODE);
    if (!err.isEmpty()) {
      sendResult("failed", err.c_str(), "node manifest verification failed");
      return false;
    }
    if (!settings.otaEnabled) {
      sendResult("queued", "", "ota_disabled");
      return false;
    }
    return true;
  }

  void handleMetaFragment(const EspNowOtaHeader& h, const uint8_t* payload) {
    if (h.seq == 0) { expectedMetaSeq_ = 0; metaBuf_ = ""; metaBuf_.reserve(h.total); }
    if (h.seq != expectedMetaSeq_) { sendAck(h.seq, false, "meta_seq"); return; }
    for (uint16_t i = 0; i < h.len; ++i) metaBuf_ += (char)payload[i];
    expectedMetaSeq_++;
    bool last = (h.flags & EN_FLAG_LAST) != 0;
    if (!last) { sendAck(h.seq, true); return; }
    // Last fragment: verify before acknowledging so G1 stops immediately on failure.
    if (!verifyMeta(metaBuf_)) {
      sendAck(h.seq, false, "meta_rejected");
      metaBuf_ = "";
      return;
    }
    if (!Update.begin(info_.size, U_FLASH)) {
      sendAck(h.seq, false, "ota_begin_failed");
      sendResult("failed", "ota_begin_failed", Update.errorString());
      return;
    }
    mbedtls_sha256_init(&sha_);
    mbedtls_sha256_starts(&sha_, 0);
    bytesDone_ = 0;
    expectedChunk_ = 0;
    state_ = RECEIVING;
    sendAck(h.seq, true);
    metaBuf_ = "";
  }

  void handleDataChunk(const EspNowOtaHeader& h, const uint8_t* payload) {
    if (state_ != RECEIVING) { sendAck(h.seq, false, "not_receiving"); return; }
    if (h.seq < expectedChunk_) { sendAck(h.seq, true); return; }  // duplicate after lost ACK
    if (h.seq != expectedChunk_) { sendAck(h.seq, false, "chunk_order"); return; }
    if (bytesDone_ + h.len > info_.size) {
      sendAck(h.seq, false, "size_overflow");
      sendResult("failed", "size_mismatch", "received more bytes than manifest size");
      Update.abort(); state_ = IDLE; return;
    }
    if (Update.write((uint8_t*)payload, h.len) != h.len) {
      sendAck(h.seq, false, "flash_write");
      sendResult("failed", "flash_write_failed", Update.errorString());
      Update.abort(); state_ = IDLE; return;
    }
    mbedtls_sha256_update(&sha_, payload, h.len);
    bytesDone_ += h.len;
    expectedChunk_++;
    sendAck(h.seq, true);
  }

  void handleEnd() {
    if (state_ != RECEIVING) { sendAck(0xFFFF, false, "not_receiving"); return; }
    uint8_t digest[32];
    mbedtls_sha256_finish(&sha_, digest);
    mbedtls_sha256_free(&sha_);
    String actual = bytesToHex(digest, 32);
    if (bytesDone_ != info_.size || !actual.equalsIgnoreCase(info_.sha256)) {
      Update.abort();
      state_ = IDLE;
      sendAck(0xFFFF, false, "sha256_mismatch");
      sendResult("failed", "sha256_mismatch", "image hash does not match signed manifest");
      return;
    }
    if (!Update.end(true)) {
      state_ = IDLE;
      sendAck(0xFFFF, false, "ota_end_failed");
      sendResult("failed", "ota_end_failed", Update.errorString());
      return;
    }
    JsonDocument t;
    t["job_id"] = jobId_; t["version"] = info_.version; t["version_code"] = info_.version_code;
    String ts; serializeJson(t, ts);
    prefs_.putString("ota_trial", ts.c_str());
    sendAck(0xFFFF, true);
    state_ = IDLE;
    delay(120);
    ESP.restart();
  }

  bool applyConfig(JsonObjectConst c, String& reason) {
    NodeSettings next = settings;
    for (JsonPairConst kv : c) {
      String k = kv.key().c_str();
      if (k == "node_id" || k == "mac" || k == "node_mac" || k == "espnow_channel" || k == "uart_baud") {
        reason = k + " is local-provisioning-only"; return false;
      }
      JsonVariantConst v = kv.value();
      if (kind_ == "node-panel") {
        if (k == "cadence_secs" && v.is<long>() && v.as<long>() >= 1 && v.as<long>() <= 300) next.cadenceSecs = v.as<long>();
        else if (k == "modbus_slave_id" && v.is<long>() && v.as<long>() >= 1 && v.as<long>() <= 247) next.modbusSlaveId = v.as<long>();
        else if (k == "ota_enabled" && v.is<bool>()) next.otaEnabled = v.as<bool>();
        else if (k == "log_level" && v.is<const char*>()) next.logLevel = v.as<String>();
        else { reason = "invalid or unknown panel setting " + k; return false; }
      } else {
        if (k == "debounce_ms" && v.is<long>() && v.as<long>() >= 100 && v.as<long>() <= 10000) next.debounceMs = v.as<long>();
        else if (k == "backup_wake_secs" && v.is<long>() && v.as<long>() >= 60 && v.as<long>() <= 3600) next.backupWakeSecs = v.as<long>();
        else if (k == "retry_wake_secs" && v.is<long>() && v.as<long>() >= 10 && v.as<long>() <= 600) next.retryWakeSecs = v.as<long>();
        else if (k == "battery_min_percent" && v.as<double>() >= 10.0 && v.as<double>() <= 100.0) next.batteryMinPercent = v.as<double>();
        else if (k == "ota_window_secs" && v.is<long>() && v.as<long>() >= 60 && v.as<long>() <= 1800) next.otaWindowSecs = v.as<long>();
        else if (k == "ota_enabled" && v.is<bool>()) next.otaEnabled = v.as<bool>();
        else if (k == "log_level" && v.is<const char*>()) next.logLevel = v.as<String>();
        else { reason = "invalid or unknown alert setting " + k; return false; }
      }
    }
    settings = next;
    return true;
  }

  void sendConfigAck(JsonDocument& cmd, const char* status, const String& reason = "") {
    JsonDocument a;
    a["type"] = "config_ack";
    a["assignment_id"] = cmd["assignment_id"] | "";
    a["target_kind"] = cmd["target_kind"] | "";
    a["target_id"] = cmd["target_id"] | "";
    a["revision"] = cmd["revision"] | 0;
    a["nonce"] = cmd["nonce"] | "";
    a["status"] = status;
    if (reason.length()) a["reason"] = reason;
    String s; serializeJson(a, s);
    for (int i = 0; i < 2; ++i) sendRaw(g1mac_, EN_OTA_RESULT, 0, 0, 0, (const uint8_t*)s.c_str(), s.length());
  }

  void handleConfigFragment(const EspNowOtaHeader& h, const uint8_t* payload) {
    if (h.seq == 0) { expectedCfgSeq_ = 0; cfgBuf_ = ""; cfgBuf_.reserve(h.total); }
    if (h.seq != expectedCfgSeq_) { sendAck(h.seq, false, "cfg_seq"); return; }
    for (uint16_t i = 0; i < h.len; ++i) cfgBuf_ += (char)payload[i];
    expectedCfgSeq_++;
    bool last = (h.flags & EN_FLAG_LAST) != 0;
    if (!last) { sendAck(h.seq, true); return; }
    JsonDocument cmd;
    if (deserializeJson(cmd, cfgBuf_) || cfgBuf_.isEmpty()) {
      sendAck(h.seq, false, "cfg_json");
      return;
    }
    cfgBuf_ = "";
    String targetKind = cmd["target_kind"] | "";
    String targetId = cmd["target_id"] | "";
    if (targetKind != kind_) {
      sendConfigAck(cmd, "rejected", "target_kind mismatch");
      sendAck(h.seq, false, "wrong_target");
      return;
    }
    JsonObjectConst c = cmd["config"].as<JsonObjectConst>();
    String reason;
    if (c.isNull() || c.size() == 0) {
      sendConfigAck(cmd, "rejected", "empty config");
      sendAck(h.seq, false, "empty_config");
      return;
    }
    // Only apply after the full object is validated (applyConfig uses a copy).
    if (!applyConfig(c, reason)) {
      sendConfigAck(cmd, "rejected", reason);
      sendAck(h.seq, false, "invalid_config");
      return;
    }
    settings.configRevision = cmd["revision"] | settings.configRevision;
    saveSettings();
    settingsChanged = true;
    sendConfigAck(cmd, "applied");
    sendAck(h.seq, true);
  }
};

}  // namespace pmp

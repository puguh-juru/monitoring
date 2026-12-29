// Alert node v2 (battery): PLN outage detector + ESP-NOW alert sender
// + wake-window OTA/config receiver. Target: ESP32 DevKit, env:node-alert.
//
// OTA is NEVER allowed to delay an outage alert:
//   - the node only receives OTA while awake;
//   - before starting, OTA requires battery >= battery_min_percent and ota_enabled;
//   - GPIO4 is polled continuously during transfer; a status change aborts the
//     inactive-slot write at the next chunk boundary, sends the alert first,
//     and returns the OTA job to the backend queue (preempted_by_alert).
#include <Arduino.h>
#include <WiFi.h>
#include <esp_now.h>
#include <esp_wifi.h>
#include <esp_sleep.h>
#include <driver/rtc_io.h>
#include <Preferences.h>
#include <freertos/FreeRTOS.h>
#include <freertos/queue.h>
#include "app_desc.hpp"
#include "espnow_ota.hpp"
#include "node_ota.hpp"

#ifndef PM_DEFAULT_NODE_ID
#define PM_DEFAULT_NODE_ID "GEDUNG_A"
#endif
static const int RELAY_DETECT_PIN = 4;  // LOW = PLN ON, HIGH = PLN OFF
static const int BATTERY_PIN = 32;
static const uint8_t ESPNOW_CHANNEL = 1;
static const uint32_t POST_WAKE_LISTEN_MS = 6000;
static const uint32_t WEEKLY_RESET_SECONDS = 604800UL;

RTC_DATA_ATTR uint32_t accumulatedSleepSecs = 0;

#pragma pack(push, 1)
struct AlertData { char nodeID[12]; uint8_t powerStatus; float batteryPercent; uint32_t timestamp; };
#pragma pack(pop)
static_assert(sizeof(AlertData) == 21, "legacy alert payload must stay 21 bytes");

struct RawPacket { uint8_t mac[6]; uint16_t len; uint8_t data[250]; };
Preferences prefs;
pmp::NodeOtaReceiver ota;
QueueHandle_t rxQueue = nullptr;
uint8_t g1Mac[6] = {0x80, 0xF3, 0xDA, 0xAC, 0xF3, 0xF0};
String nodeId = PM_DEFAULT_NODE_ID;

static bool parseMac(const String& s, uint8_t out[6]) {
  int v[6];
  if (sscanf(s.c_str(), "%x:%x:%x:%x:%x:%x", &v[0], &v[1], &v[2], &v[3], &v[4], &v[5]) != 6) return false;
  for (int i = 0; i < 6; ++i) out[i] = (uint8_t)v[i];
  return true;
}
static uint8_t readPowerStatus() { return digitalRead(RELAY_DETECT_PIN) == LOW ? 1 : 0; }

static float readBatteryPercent() {
  long total = 0;
  for (int i = 0; i < 20; ++i) { total += analogRead(BATTERY_PIN); delayMicroseconds(100); }
  float v = (total / 20.0f) * (3.3f / 4095.0f) * 2.0f;
  float pct;
  if (v >= 4.20f) pct = 100.0f;
  else if (v >= 4.10f) pct = 90.0f + (v - 4.10f) * 100.0f;
  else if (v >= 4.00f) pct = 80.0f + (v - 4.00f) * 100.0f;
  else if (v >= 3.90f) pct = 60.0f + (v - 3.90f) * 200.0f;
  else if (v >= 3.80f) pct = 40.0f + (v - 3.80f) * 200.0f;
  else if (v >= 3.70f) pct = 20.0f + (v - 3.70f) * 200.0f;
  else if (v >= 3.50f) pct = 5.0f + (v - 3.50f) * 75.0f;
  else pct = 0.0f;
  return constrain(pct, 0.0f, 100.0f);
}

static void onEspNowRecv(const uint8_t* mac, const uint8_t* data, int len) {
  if (len <= 0 || len > 250 || !rxQueue) return;
  RawPacket p; memcpy(p.mac, mac, 6); p.len = (uint16_t)len; memcpy(p.data, data, len);
  xQueueSend(rxQueue, &p, 0);
}

static bool initEspNow() {
  WiFi.mode(WIFI_STA);
  WiFi.disconnect();
  esp_wifi_set_channel(ESPNOW_CHANNEL, WIFI_SECOND_CHAN_NONE);
  if (esp_now_init() != ESP_OK) { Serial.println("[ESPNOW] init failed"); return false; }
  esp_now_register_recv_cb(onEspNowRecv);
  rxQueue = xQueueCreate(24, sizeof(RawPacket));
  return rxQueue != nullptr;
}

static bool sendAlert(uint8_t powerStatus, float batteryPercent) {
  AlertData pkt;
  memset(&pkt, 0, sizeof(pkt));
  strncpy(pkt.nodeID, nodeId.c_str(), sizeof(pkt.nodeID) - 1);
  pkt.powerStatus = powerStatus;
  pkt.batteryPercent = batteryPercent;
  pkt.timestamp = millis();
  bool ok = false;
  // Two sends with a short gap improve delivery odds without delaying alerts
  // behind OTA traffic (ESP-NOW alert handling is the highest priority).
  for (int i = 0; i < 2; ++i) {
    if (esp_now_send(g1Mac, (uint8_t*)&pkt, sizeof(pkt)) == ESP_OK) ok = true;
    delay(35);
  }
  Serial.printf("[ALERT] node=%s status=%s battery=%.1f%% timestamp=%lu -> %s\n",
                nodeId.c_str(), powerStatus ? "ON" : "OFF", batteryPercent, (unsigned long)pkt.timestamp, ok ? "sent" : "send failed");
  return ok;
}

static void drainEspNow() {
  RawPacket p;
  while (rxQueue && xQueueReceive(rxQueue, &p, 0) == pdTRUE) ota.handlePacket(p.mac, p.data, p.len);
}

static bool statusChanged(uint8_t sentStatus) {
  // Require two consecutive readings to avoid a false preemption from noise.
  if (readPowerStatus() == sentStatus) return false;
  delay(25);
  return readPowerStatus() != sentStatus;
}

static void handleSerialProvision() {
  // Optional local provisioning: JSON lines on USB serial within 1.2s of boot.
  // {"cmd":"provision","node_id":"GEDUNG_B","g1_mac":"80:F3:DA:AC:F3:F0"}
  uint32_t start = millis();
  String line;
  while (millis() - start < 1200) {
    while (Serial.available()) {
      char c = (char)Serial.read();
      if (c == '\n' || c == '\r') {
        if (!line.isEmpty()) {
          JsonDocument d;
          if (!deserializeJson(d, line) && String(d["cmd"] | "") == "provision") {
            if (d["node_id"].is<const char*>()) prefs.putString("nodeid", d["node_id"].as<String>());
            if (d["g1_mac"].is<const char*>()) prefs.putString("g1mac", d["g1_mac"].as<String>());
            Serial.println("[PROV] saved; rebooting");
            delay(100);
            ESP.restart();
          }
          line = "";
        }
      } else if (line.length() < 512) {
        line += c;
      }
    }
    delay(2);
  }
}

static void enterDeepSleep(uint8_t currentStatus, uint32_t sleepSeconds, bool flushTrial) {
  if (flushTrial) ota.flushTrialResultNow();
  accumulatedSleepSecs += sleepSeconds;
  if (accumulatedSleepSecs >= WEEKLY_RESET_SECONDS) {
    accumulatedSleepSecs = 0;
    Serial.println("[SLEEP] weekly maintenance reset");
    delay(20);
    ESP.restart();
  }
  int wakeLevel = (currentStatus == 1) ? HIGH : LOW;  // opposite level means state changed
  rtc_gpio_init((gpio_num_t)RELAY_DETECT_PIN);
  rtc_gpio_set_direction((gpio_num_t)RELAY_DETECT_PIN, RTC_GPIO_MODE_INPUT_ONLY);
  rtc_gpio_pullup_en((gpio_num_t)RELAY_DETECT_PIN);
  rtc_gpio_pulldown_dis((gpio_num_t)RELAY_DETECT_PIN);
  esp_sleep_enable_ext0_wakeup((gpio_num_t)RELAY_DETECT_PIN, wakeLevel);
  esp_sleep_enable_timer_wakeup((uint64_t)sleepSeconds * 1000000ULL);
  Serial.printf("[SLEEP] status=%s timer=%lus wakeGPIO4=%d\n", currentStatus ? "ON" : "OFF", (unsigned long)sleepSeconds, wakeLevel);
  Serial.flush();
  delay(5);
  esp_deep_sleep_start();
}

void setup() {
  Serial.begin(115200);
  delay(10);
  prefs.begin("pmnode", false);
  rtc_gpio_deinit((gpio_num_t)RELAY_DETECT_PIN);
  pinMode(RELAY_DETECT_PIN, INPUT_PULLUP);
  analogReadResolution(12);
  analogSetPinAttenuation(BATTERY_PIN, ADC_11db);
  pinMode(BATTERY_PIN, INPUT);

  handleSerialProvision();
  String savedId = prefs.getString("nodeid", "");
  if (savedId.length()) nodeId = savedId;
  String savedPeer = prefs.getString("g1mac", "");
  uint8_t tmp[6];
  if (savedPeer.length() && parseMac(savedPeer, tmp)) memcpy(g1Mac, tmp, 6);

  bool radioOk = initEspNow();
  ota.begin(nodeId, "node-alert", g1Mac);
  // Immediately report any pending trial-boot result before we may sleep again.
  ota.flushTrialResultNow();

  // Debounced PLN status read (legacy 1000ms default; configurable).
  uint8_t first = readPowerStatus();
  delay(ota.settings.debounceMs);
  uint8_t stableStatus = readPowerStatus();
  if (first != stableStatus) {
    Serial.println("[RELAY] status bounced; retry soon");
    enterDeepSleep(stableStatus, ota.settings.retryWakeSecs, true);
    return;
  }
  float battery = readBatteryPercent();
  Serial.printf("=== Alert node %s v%s | PLN %s | battery %.1f%% ===\n", nodeId.c_str(), FW_VERSION, stableStatus ? "ON" : "OFF", battery);
  bool sentOk = false;
  if (radioOk) sentOk = sendAlert(stableStatus, battery);
  if (!sentOk) {
    enterDeepSleep(stableStatus, ota.settings.retryWakeSecs, true);
    return;
  }

  // Wake window: stay awake briefly for a pending config/OTA. During an OTA,
  // extend up to ota_window_secs. Poll for a power-status change continuously.
  uint32_t wakeStart = millis();
  uint32_t deadline = wakeStart + POST_WAKE_LISTEN_MS;
  bool otaStarted = false;
  bool preempted = false;
  while (true) {
    drainEspNow();
    ota.service(millis());
    if (statusChanged(stableStatus)) {
      // Highest priority: report outage/restore immediately, abort OTA at the
      // next chunk boundary, and leave the inactive slot incomplete.
      if (ota.otaActive()) {
        ota.abortForPreemption("preempted_by_alert");
        Serial.println("[ALERT] power status changed during OTA; OTA preempted");
      }
      uint8_t newStatus = readPowerStatus();
      float newBattery = readBatteryPercent();
      sendAlert(newStatus, newBattery);
      preempted = true;
      stableStatus = newStatus;
      break;
    }
    if (ota.otaActive()) {
      if (!otaStarted) {
        otaStarted = true;
        // Only start/extend OTA if enabled and battery is above threshold.
        if (!ota.settings.otaEnabled || battery < ota.settings.batteryMinPercent) {
          ota.abortForPreemption(battery < ota.settings.batteryMinPercent ? "battery_low" : "ota_disabled");
          continue;
        }
        deadline = millis() + (uint32_t)ota.settings.otaWindowSecs * 1000UL;
        Serial.printf("[OTA] receiving update; window %lus\n", (unsigned long)ota.settings.otaWindowSecs);
      }
    }
    uint32_t now = millis();
    if (otaStarted && !ota.otaActive()) {
      // Success reboots inside handleEnd; reaching here means failed/rejected.
      Serial.println("[OTA] session ended without reboot");
      break;
    }
    if (!otaStarted && now >= deadline) {
      Serial.println("[WAKE] no OTA pending; returning to deep sleep");
      break;
    }
    if (otaStarted && (int32_t)(now - deadline) >= 0) {
      Serial.println("[OTA] window expired; aborting inactive-slot write");
      ota.abortForPreemption("outside_window");
      break;
    }
    delay(2);
  }

  uint32_t sleepSecs = preempted ? ota.settings.retryWakeSecs : ota.settings.backupWakeSecs;
  enterDeepSleep(stableStatus, sleepSecs, true);
}

void loop() {
  // Deep-sleep node: setup() ends in esp_deep_sleep_start().
  delay(100);
  ESP.restart();
}

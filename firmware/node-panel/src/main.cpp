// Panel node v2: DIRIS A-20 Modbus RTU reader + ESP-NOW telemetry sender
// + ESP-NOW config/OTA receiver. Target: ESP32 DevKit, env:node-panel.
//
// Compatible with the legacy 126-byte ModbusData ESP-NOW payload so Gateway 1
// can keep parsing telemetry during rolling upgrades. Firmware v1 had no
// receiver/OTA slot logic; flash v2 once via USB before OTA works.
#include <Arduino.h>
#include <WiFi.h>
#include <esp_now.h>
#include <esp_wifi.h>
#include <Preferences.h>
#include <ModbusMaster.h>
#include <freertos/FreeRTOS.h>
#include <freertos/queue.h>
#include "app_desc.hpp"
#include "espnow_ota.hpp"
#include "node_ota.hpp"

// ----- Modbus / pins (unchanged from legacy panel) -----
static const int MODBUS_TX_PIN = 19;
static const int MODBUS_RX_PIN = 18;
static const int MODBUS_DE_PIN = 4;
static const int MODBUS_BAUDRATE = 9600;
static const uint16_t REG_V12 = 50514, REG_V23 = 50516, REG_V31 = 50518;
static const uint16_t REG_V1 = 50520, REG_V2 = 50522, REG_V3 = 50524;
static const uint16_t REG_FREQ = 50526;
static const uint16_t REG_I1 = 50528, REG_I2 = 50530, REG_I3 = 50532, REG_I_N = 50534;
static const uint16_t REG_KW_TOTAL = 50536, REG_KVAR_TOTAL = 50538, REG_KVA_TOTAL = 50540;
static const uint16_t REG_KW_L1 = 50544, REG_KW_L2 = 50546, REG_KW_L3 = 50548;
static const uint16_t REG_PF_TOTAL = 50574;
static const uint16_t REG_THD_V12 = 51536, REG_THD_V23 = 51537, REG_THD_V31 = 51538;
static const uint16_t REG_THD_V1 = 51539, REG_THD_V2 = 51540, REG_THD_V3 = 51541;
static const uint16_t REG_THD_I1 = 51542, REG_THD_I2 = 51543, REG_THD_I3 = 51544;
static const uint16_t REG_KWH_TOTAL = 2836;
static const uint8_t ESPNOW_CHANNEL = 1;

#pragma pack(push, 1)
struct ModbusData {
  uint16_t header; uint16_t panel_id; uint32_t message_id; uint32_t timestamp;
  int32_t v12, v23, v31; int32_t v1, v2, v3; int32_t freq;
  int32_t i1, i2, i3, i_n; int32_t kw_total, kvar_total, kva_total;
  int32_t kw_l1, kw_l2, kw_l3; int32_t pf_total;
  int32_t thd_v12, thd_v23, thd_v31; int32_t thd_v1, thd_v2, thd_v3;
  int32_t thd_i1, thd_i2, thd_i3; int32_t kwh_total; uint16_t checksum;
};
#pragma pack(pop)
static_assert(sizeof(ModbusData) == 126, "legacy panel payload must stay 126 bytes");

ModbusMaster mb;
HardwareSerial modbusSerial(2);
Preferences prefs;
pmp::NodeOtaReceiver ota;

struct RawPacket { uint8_t mac[6]; uint16_t len; uint8_t data[250]; };
QueueHandle_t rxQueue = nullptr;
uint8_t g1Mac[6] = {0x80, 0xF3, 0xDA, 0xAC, 0xF3, 0xF0};
uint16_t panelId = 1;
String nodeId = "PANEL-01";
ModbusData dataBuf;
uint32_t msgCounter = 0;
uint32_t lastReadMs = 0;
uint32_t bootMs = 0;
uint32_t lastStatusMs = 0;

static bool parseMac(const String& s, uint8_t out[6]) {
  int v[6];
  if (sscanf(s.c_str(), "%x:%x:%x:%x:%x:%x", &v[0], &v[1], &v[2], &v[3], &v[4], &v[5]) != 6) return false;
  for (int i = 0; i < 6; ++i) out[i] = (uint8_t)v[i];
  return true;
}
static uint16_t crc16(const uint8_t* data, size_t len) {
  uint16_t crc = 0xFFFF;
  for (size_t i = 0; i < len; ++i) {
    crc ^= data[i];
    for (uint8_t j = 0; j < 8; ++j) crc = (crc & 1) ? ((crc >> 1) ^ 0xA001) : (crc >> 1);
  }
  return crc;
}
static void preTransmission() { digitalWrite(MODBUS_DE_PIN, HIGH); delayMicroseconds(10); }
static void postTransmission() { delayMicroseconds(50); digitalWrite(MODBUS_DE_PIN, LOW); }

static void onEspNowRecv(const uint8_t* mac, const uint8_t* data, int len) {
  if (len <= 0 || len > 250 || !rxQueue) return;
  RawPacket p; memcpy(p.mac, mac, 6); p.len = (uint16_t)len; memcpy(p.data, data, len);
  xQueueSend(rxQueue, &p, 0);
}

static uint32_t readU32(uint16_t addr) {
  for (int retry = 0; retry < 3; ++retry) {
    if (mb.readHoldingRegisters(addr, 2) == mb.ku8MBSuccess) {
      uint16_t hi = mb.getResponseBuffer(0), lo = mb.getResponseBuffer(1);
      return ((uint32_t)hi << 16) | lo;
    }
    delay(50);
  }
  Serial.printf("[MODBUS] read32 0x%04X failed\n", addr);
  return 0;
}
static uint16_t readU16(uint16_t addr) {
  for (int retry = 0; retry < 3; ++retry) {
    if (mb.readHoldingRegisters(addr, 1) == mb.ku8MBSuccess) return mb.getResponseBuffer(0);
    delay(50);
  }
  Serial.printf("[MODBUS] read16 0x%04X failed\n", addr);
  return 0;
}

static void readAllData() {
  dataBuf.header = 0xAAAA;
  dataBuf.panel_id = panelId;
  dataBuf.message_id = ++msgCounter;
  dataBuf.timestamp = millis();
  dataBuf.v12 = (int32_t)readU32(REG_V12); delay(15);
  dataBuf.v23 = (int32_t)readU32(REG_V23); delay(15);
  dataBuf.v31 = (int32_t)readU32(REG_V31); delay(15);
  dataBuf.v1 = (int32_t)readU32(REG_V1); delay(15);
  dataBuf.v2 = (int32_t)readU32(REG_V2); delay(15);
  dataBuf.v3 = (int32_t)readU32(REG_V3); delay(15);
  dataBuf.freq = (int32_t)readU32(REG_FREQ); delay(15);
  dataBuf.i1 = (int32_t)readU32(REG_I1); delay(15);
  dataBuf.i2 = (int32_t)readU32(REG_I2); delay(15);
  dataBuf.i3 = (int32_t)readU32(REG_I3); delay(15);
  dataBuf.i_n = (int32_t)readU32(REG_I_N); delay(15);
  dataBuf.kw_total = (int32_t)readU32(REG_KW_TOTAL); delay(15);
  dataBuf.kvar_total = (int32_t)readU32(REG_KVAR_TOTAL); delay(15);
  dataBuf.kva_total = (int32_t)readU32(REG_KVA_TOTAL); delay(15);
  dataBuf.kw_l1 = (int32_t)readU32(REG_KW_L1); delay(15);
  dataBuf.kw_l2 = (int32_t)readU32(REG_KW_L2); delay(15);
  dataBuf.kw_l3 = (int32_t)readU32(REG_KW_L3); delay(15);
  dataBuf.pf_total = (int32_t)readU32(REG_PF_TOTAL); delay(15);
  dataBuf.thd_v12 = (int32_t)readU16(REG_THD_V12); delay(15);
  dataBuf.thd_v23 = (int32_t)readU16(REG_THD_V23); delay(15);
  dataBuf.thd_v31 = (int32_t)readU16(REG_THD_V31); delay(15);
  dataBuf.thd_v1 = (int32_t)readU16(REG_THD_V1); delay(15);
  dataBuf.thd_v2 = (int32_t)readU16(REG_THD_V2); delay(15);
  dataBuf.thd_v3 = (int32_t)readU16(REG_THD_V3); delay(15);
  dataBuf.thd_i1 = (int32_t)readU16(REG_THD_I1); delay(15);
  dataBuf.thd_i2 = (int32_t)readU16(REG_THD_I2); delay(15);
  dataBuf.thd_i3 = (int32_t)readU16(REG_THD_I3); delay(15);
  dataBuf.kwh_total = (int32_t)readU32(REG_KWH_TOTAL);
}

static void sendTelemetry() {
  dataBuf.checksum = crc16((uint8_t*)&dataBuf, sizeof(ModbusData) - 2);
  esp_err_t e = esp_now_send(g1Mac, (uint8_t*)&dataBuf, sizeof(ModbusData));
  if (e != ESP_OK) Serial.printf("[ESPNOW] send failed %d\n", (int)e);
}

static void handleSerialProvision() {
  // USB serial JSON within 1.2s of boot:
  // {"cmd":"provision","panel_id":2,"node_id":"PANEL-02","g1_mac":"80:F3:DA:AC:F3:F0"}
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
            if (d["panel_id"].is<int>() || d["panel_id"].is<long>()) {
              long pid = d["panel_id"].as<long>();
              if (pid >= 1 && pid <= 65535) prefs.putUInt("panelid", (uint32_t)pid);
            }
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

static void initEspNow() {
  WiFi.mode(WIFI_STA);
  WiFi.disconnect();
  esp_wifi_set_channel(ESPNOW_CHANNEL, WIFI_SECOND_CHAN_NONE);
  if (esp_now_init() != ESP_OK) { Serial.println("[ESPNOW] init failed"); return; }
  esp_now_register_recv_cb(onEspNowRecv);
  rxQueue = xQueueCreate(16, sizeof(RawPacket));
}

void setup() {
  Serial.begin(115200);
  delay(150);
  prefs.begin("pmnode", false);
  handleSerialProvision();
  String savedPeer = prefs.getString("g1mac", "");
  uint8_t tmp[6];
  if (savedPeer.length() && parseMac(savedPeer, tmp)) memcpy(g1Mac, tmp, 6);
  String savedId = prefs.getString("nodeid", "");
  panelId = (uint16_t)constrain((long)prefs.getUInt("panelid", 1), 1, 65535);
  if (savedId.length()) {
    nodeId = savedId;
  } else {
    char nb[24];
    snprintf(nb, sizeof(nb), "PANEL-%02u", (unsigned)panelId);
    nodeId = nb;
  }
  bootMs = millis();
  initEspNow();
  ota.begin(nodeId, "node-panel", g1Mac);

  pinMode(MODBUS_DE_PIN, OUTPUT);
  digitalWrite(MODBUS_DE_PIN, LOW);
  modbusSerial.begin(MODBUS_BAUDRATE, SERIAL_8N1, MODBUS_RX_PIN, MODBUS_TX_PIN);
  mb.begin(ota.settings.modbusSlaveId, modbusSerial);
  mb.preTransmission(preTransmission);
  mb.postTransmission(postTransmission);
  Serial.printf("=== Panel node v" FW_VERSION " | MAC %s | G1 %02X:%02X:%02X:%02X:%02X:%02X ===\n",
                WiFi.macAddress().c_str(), g1Mac[0], g1Mac[1], g1Mac[2], g1Mac[3], g1Mac[4], g1Mac[5]);
  lastReadMs = millis() - ota.settings.cadenceSecs * 1000UL + 1500UL;
}

void loop() {
  RawPacket p;
  while (rxQueue && xQueueReceive(rxQueue, &p, 0) == pdTRUE) {
    ota.handlePacket(p.mac, p.data, p.len);
  }
  uint32_t now = millis();
  ota.service(now);

  if (ota.settingsChanged) {
    ota.settingsChanged = false;
    mb.begin(ota.settings.modbusSlaveId, modbusSerial);
    mb.preTransmission(preTransmission);
    mb.postTransmission(postTransmission);
    Serial.printf("[CFG] applied cadence=%us slave=%u rev=%u\n", ota.settings.cadenceSecs, ota.settings.modbusSlaveId, ota.settings.configRevision);
  }

  if (!ota.otaActive() && now - lastReadMs >= ota.settings.cadenceSecs * 1000UL) {
    lastReadMs = now;
    readAllData();
    sendTelemetry();
    // Keep loop responsive during the ~1s Modbus sweep.
  }
  delay(2);
}

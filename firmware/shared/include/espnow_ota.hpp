// ESP-NOW OTA/config wire format shared by Gateway 1 and sensor nodes.
// ESP-NOW payloads are capped at 250 bytes; header + data stays below that.
#pragma once
#include <stdint.h>
#include <string.h>
#include <stddef.h>

namespace pmp {

static const uint32_t ESPNOW_OTA_MAGIC = 0x4F544132u;  // "OTA2"
static const size_t EN_OTA_CHUNK = 192;
static const size_t EN_OTA_MAX_DATA = 200;

enum EspNowOtaType : uint8_t {
  EN_OTA_META = 1,    // fragment of UTF-8 metadata JSON (manifest, signature, job)
  EN_OTA_DATA = 2,    // image bytes; seq = 0-based chunk index
  EN_OTA_END = 3,     // transfer complete; device verifies hash and switches slot
  EN_OTA_ACK = 4,     // flags bit0 = ok; seq = acknowledged chunk (or meta fragment)
  EN_OTA_RESULT = 5,  // JSON result from device after trial boot / failure
  EN_CONFIG = 6       // UTF-8 JSON config command fragments (optional)
};

static const uint8_t EN_FLAG_OK = 0x01;
static const uint8_t EN_FLAG_NACK = 0x02;
static const uint8_t EN_FLAG_LAST = 0x04;

#pragma pack(push, 1)
struct EspNowOtaHeader {
  uint32_t magic;
  uint8_t type;
  uint8_t flags;
  uint16_t seq;
  uint32_t total;
  uint16_t len;
};
#pragma pack(pop)

static_assert(sizeof(EspNowOtaHeader) == 14, "EspNowOtaHeader must be 14 bytes");
static_assert(sizeof(EspNowOtaHeader) + EN_OTA_MAX_DATA <= 250, "ESP-NOW payload limit");

inline bool parseEspNowOta(const uint8_t* data, size_t len, EspNowOtaHeader& h, const uint8_t*& payload) {
  if (len < sizeof(EspNowOtaHeader)) return false;
  memcpy(&h, data, sizeof(h));
  if (h.magic != ESPNOW_OTA_MAGIC) return false;
  if (h.len > EN_OTA_MAX_DATA) return false;
  if (sizeof(EspNowOtaHeader) + (size_t)h.len > len) return false;
  payload = data + sizeof(EspNowOtaHeader);
  return true;
}

inline size_t buildEspNowOta(uint8_t* out, size_t outCap, uint8_t type, uint8_t flags, uint16_t seq,
                             uint32_t total, const uint8_t* data, size_t len) {
  if (len > EN_OTA_MAX_DATA || outCap < sizeof(EspNowOtaHeader) + len) return 0;
  EspNowOtaHeader h;
  h.magic = ESPNOW_OTA_MAGIC;
  h.type = type;
  h.flags = flags;
  h.seq = seq;
  h.total = total;
  h.len = (uint16_t)len;
  memcpy(out, &h, sizeof(h));
  if (len) memcpy(out + sizeof(h), data, len);
  return sizeof(h) + len;
}

}  // namespace pmp

// Framed serial protocol v2 for Gateway 2 <-> Gateway 1.
// Wire-compatible with `power-core/src/protocol.rs`.
//
// Before COBS: version(1) kind(1) flags(1) seq(2 LE) ack(2 LE) len(2 LE)
//               payload(len) crc32(4 LE)
// CRC32 covers all bytes before the CRC. The frame is COBS encoded and ended
// by one 0x00 delimiter.
#pragma once
#include <stdint.h>
#include <stddef.h>
#include <string.h>
#include <vector>

namespace pmp {

static const uint8_t FRAME_VERSION = 2;
static const size_t MAX_PAYLOAD = 4096;
static const size_t MAX_ENCODED_FRAME = MAX_PAYLOAD + 32;
static const uint8_t FLAG_ACK_REQUIRED = 0x01;
static const uint8_t FLAG_RETRANSMIT = 0x02;
static const uint8_t FLAG_PRIORITY = 0x04;

enum FrameKind : uint8_t {
  FRAME_HELLO = 1,
  FRAME_TELEMETRY_JSON = 2,
  FRAME_ALERT = 3,
  FRAME_STATUS = 4,
  FRAME_CONFIG = 5,
  FRAME_CONFIG_ACK = 6,
  FRAME_OTA_BEGIN = 7,
  FRAME_OTA_CHUNK = 8,
  FRAME_OTA_ACK = 9,
  FRAME_OTA_END = 10,
  FRAME_OTA_RESULT = 11,
  FRAME_HEARTBEAT = 12,
  FRAME_EVENT = 13
};

inline uint8_t kindPriority(uint8_t kind) {
  switch (kind) {
    case FRAME_ALERT: return 0;
    case FRAME_TELEMETRY_JSON:
    case FRAME_OTA_RESULT:
    case FRAME_CONFIG_ACK: return 1;
    case FRAME_OTA_ACK:
    case FRAME_HEARTBEAT:
    case FRAME_HELLO:
    case FRAME_EVENT: return 2;
    case FRAME_STATUS:
    case FRAME_CONFIG: return 3;
    case FRAME_OTA_BEGIN:
    case FRAME_OTA_CHUNK:
    case FRAME_OTA_END: return 4;
    default: return 5;
  }
}

inline bool isKnownKind(uint8_t k) { return k >= FRAME_HELLO && k <= FRAME_EVENT; }

struct Frame {
  uint8_t version = FRAME_VERSION;
  uint8_t kind = 0;
  uint8_t flags = 0;
  uint16_t seq = 0;
  uint16_t ack = 0;
  std::vector<uint8_t> payload;
};

inline uint32_t crc32(const uint8_t* data, size_t len) {
  uint32_t crc = 0xFFFFFFFFu;
  for (size_t i = 0; i < len; ++i) {
    crc ^= (uint32_t)data[i];
    for (uint8_t b = 0; b < 8; ++b) {
      crc = (crc & 1u) ? ((crc >> 1) ^ 0xEDB88320u) : (crc >> 1);
    }
  }
  return ~crc;
}

inline size_t cobsEncode(const uint8_t* input, size_t len, std::vector<uint8_t>& out) {
  out.clear();
  out.reserve(len + len / 254 + 2);
  out.push_back(0);  // placeholder for first code byte
  size_t codeIdx = 0;
  uint8_t code = 1;
  for (size_t i = 0; i < len; ++i) {
    uint8_t b = input[i];
    if (b == 0) {
      out[codeIdx] = code;
      code = 1;
      codeIdx = out.size();
      out.push_back(0);
    } else {
      out.push_back(b);
      code++;
      if (code == 0xFF) {
        out[codeIdx] = 0xFF;
        code = 1;
        codeIdx = out.size();
        out.push_back(0);
      }
    }
  }
  out[codeIdx] = code;
  return out.size();
}

inline bool cobsDecode(const uint8_t* input, size_t len, std::vector<uint8_t>& out) {
  out.clear();
  if (len == 0 || len > MAX_ENCODED_FRAME) return false;
  out.reserve(len);
  size_t i = 0;
  while (i < len) {
    uint8_t code = input[i];
    if (code == 0) return false;
    i++;
    size_t n = (size_t)code - 1;
    if (i + n > len) return false;
    out.insert(out.end(), input + i, input + i + n);
    i += n;
    if (code < 0xFF && i < len) out.push_back(0);
  }
  return true;
}

inline bool encodeFrame(const Frame& f, std::vector<uint8_t>& wire) {
  if (f.version != FRAME_VERSION) return false;
  if (f.payload.size() > MAX_PAYLOAD) return false;
  std::vector<uint8_t> raw;
  raw.reserve(9 + f.payload.size() + 4);
  raw.push_back(f.version);
  raw.push_back(f.kind);
  raw.push_back(f.flags);
  raw.push_back((uint8_t)(f.seq & 0xFF));
  raw.push_back((uint8_t)(f.seq >> 8));
  raw.push_back((uint8_t)(f.ack & 0xFF));
  raw.push_back((uint8_t)(f.ack >> 8));
  uint16_t plen = (uint16_t)f.payload.size();
  raw.push_back((uint8_t)(plen & 0xFF));
  raw.push_back((uint8_t)(plen >> 8));
  raw.insert(raw.end(), f.payload.begin(), f.payload.end());
  uint32_t crc = crc32(raw.data(), raw.size());
  raw.push_back((uint8_t)(crc & 0xFF));
  raw.push_back((uint8_t)((crc >> 8) & 0xFF));
  raw.push_back((uint8_t)((crc >> 16) & 0xFF));
  raw.push_back((uint8_t)((crc >> 24) & 0xFF));
  cobsEncode(raw.data(), raw.size(), wire);
  wire.push_back(0);
  return true;
}

inline bool decodeFrame(const uint8_t* wire, size_t len, Frame& out) {
  if (len > 0 && wire[len - 1] == 0) len--;
  if (len == 0) return false;
  std::vector<uint8_t> raw;
  if (!cobsDecode(wire, len, raw)) return false;
  if (raw.size() < 13) return false;
  if (raw[0] != FRAME_VERSION) return false;
  if (!isKnownKind(raw[1])) return false;
  out.version = raw[0];
  out.kind = raw[1];
  out.flags = raw[2];
  out.seq = (uint16_t)raw[3] | ((uint16_t)raw[4] << 8);
  out.ack = (uint16_t)raw[5] | ((uint16_t)raw[6] << 8);
  size_t plen = (size_t)raw[7] | ((size_t)raw[8] << 8);
  if (plen > MAX_PAYLOAD) return false;
  if (raw.size() != 9 + plen + 4) return false;
  uint32_t expected = (uint32_t)raw[9 + plen] | ((uint32_t)raw[10 + plen] << 8) |
                      ((uint32_t)raw[11 + plen] << 16) | ((uint32_t)raw[12 + plen] << 24);
  uint32_t actual = crc32(raw.data(), 9 + plen);
  if (expected != actual) return false;
  out.payload.assign(raw.begin() + 9, raw.begin() + 9 + plen);
  return true;
}

/// Incremental UART decoder; garbage/corrupt frames are skipped and counted.
class StreamDecoder {
 public:
  std::vector<Frame> feed(const uint8_t* data, size_t len) {
    std::vector<Frame> frames;
    for (size_t i = 0; i < len; ++i) {
      uint8_t b = data[i];
      if (b == 0) {
        if (buf_.empty()) continue;
        Frame f;
        if (decodeFrame(buf_.data(), buf_.size(), f)) {
          frames.push_back(f);
        } else {
          corrupt_++;
        }
        buf_.clear();
      } else if (buf_.size() >= MAX_ENCODED_FRAME) {
        oversized_++;
        buf_.clear();
      } else {
        buf_.push_back(b);
      }
    }
    return frames;
  }
  uint32_t corrupt() const { return corrupt_; }
  uint32_t oversized() const { return oversized_; }
  size_t pendingBytes() const { return buf_.size(); }
  void reset() { buf_.clear(); }

 private:
  std::vector<uint8_t> buf_;
  uint32_t corrupt_ = 0;
  uint32_t oversized_ = 0;
};

// Chunk sizes used by the G1 relay. ESP-NOW payload is limited to 250 bytes,
// so node chunks are 192 bytes and serial chunks 320 bytes.
static const size_t NODE_OTA_CHUNK = 192;
static const size_t SERIAL_OTA_CHUNK = 320;

}  // namespace pmp

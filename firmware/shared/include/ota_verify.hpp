// OTA manifest parsing, canonical serialization and Ed25519 verification.
// Canonical bytes must match `power-core/src/ota.rs::OtaManifest::canonical_bytes`:
// Rust serde_json emits struct fields in declaration order with no whitespace,
// `hardware_revision: null` when absent, and non-ASCII escaped as UTF-8.
#pragma once
#include <Arduino.h>
#include <ArduinoJson.h>
#include <stdint.h>
#include <string.h>
extern "C" {
#include "ed25519.h"
}

#ifndef OTA_PUBLIC_KEY_HEX
// Development key only. Production builds MUST override with -DOTA_PUBLIC_KEY_HEX=\"...\".
#define OTA_PUBLIC_KEY_HEX "ea4a6c63e29c520abef5507b132ec5f9954776aebebe7b92421eea691446d22c"
#endif

namespace pmp {

struct OtaInfo {
  String artifact_id;
  String kind;
  String version;
  uint32_t version_code = 0;
  String hardware_model;
  bool has_hardware_revision = false;
  String hardware_revision;
  uint32_t anti_rollback = 0;
  uint32_t size = 0;
  String sha256;
  String key_id;
};

inline void appendJsonEscaped(String& out, const String& s) {
  for (size_t i = 0; i < s.length(); ++i) {
    char c = s[i];
    switch (c) {
      case '"': out += "\\\""; break;
      case '\\': out += "\\\\"; break;
      case '\n': out += "\\n"; break;
      case '\r': out += "\\r"; break;
      case '\t': out += "\\t"; break;
      default: out += c; break;
    }
  }
}

inline bool hexToBytes(const String& hex, uint8_t* out, size_t expectedLen) {
  if (hex.length() != expectedLen * 2) return false;
  for (size_t i = 0; i < expectedLen; ++i) {
    auto nib = [](char c) -> int {
      if (c >= '0' && c <= '9') return c - '0';
      if (c >= 'a' && c <= 'f') return c - 'a' + 10;
      if (c >= 'A' && c <= 'F') return c - 'A' + 10;
      return -1;
    };
    int hi = nib(hex[i * 2]);
    int lo = nib(hex[i * 2 + 1]);
    if (hi < 0 || lo < 0) return false;
    out[i] = (uint8_t)((hi << 4) | lo);
  }
  return true;
}

inline String bytesToHex(const uint8_t* data, size_t len) {
  static const char* lut = "0123456789abcdef";
  String out;
  out.reserve(len * 2);
  for (size_t i = 0; i < len; ++i) {
    out += lut[(data[i] >> 4) & 0x0F];
    out += lut[data[i] & 0x0F];
  }
  return out;
}

/// Rebuild the exact canonical JSON bytes that the backend signed.
inline bool canonicalManifest(JsonObjectConst m, String& out) {
  if (!m["manifest_version"].is<uint32_t>() || !m["artifact_id"].is<const char*>() ||
      !m["kind"].is<const char*>() || !m["version"].is<const char*>() ||
      !m["version_code"].is<uint64_t>() || !m["hardware_model"].is<const char*>() ||
      !m["anti_rollback"].is<uint64_t>() || !m["size"].is<uint64_t>() ||
      !m["sha256"].is<const char*>() || !m["key_id"].is<const char*>()) {
    return false;
  }
  if (!m["hardware_revision"].isNull() && !m["hardware_revision"].is<const char*>()) return false;
  out = "";
  out.reserve(512);
  out += "{\"manifest_version\":";
  out += String((uint32_t)m["manifest_version"]);
  out += ",\"artifact_id\":\"";
  appendJsonEscaped(out, m["artifact_id"].as<const char*>());
  out += "\",\"kind\":\"";
  appendJsonEscaped(out, m["kind"].as<const char*>());
  out += "\",\"version\":\"";
  appendJsonEscaped(out, m["version"].as<const char*>());
  out += "\",\"version_code\":";
  out += String((uint64_t)m["version_code"]);
  out += ",\"hardware_model\":\"";
  appendJsonEscaped(out, m["hardware_model"].as<const char*>());
  out += "\",\"hardware_revision\":";
  if (m["hardware_revision"].isNull()) {
    out += "null";
  } else {
    out += "\"";
    appendJsonEscaped(out, m["hardware_revision"].as<const char*>());
    out += "\"";
  }
  out += ",\"anti_rollback\":";
  out += String((uint64_t)m["anti_rollback"]);
  out += ",\"size\":";
  out += String((uint64_t)m["size"]);
  out += ",\"sha256\":\"";
  appendJsonEscaped(out, m["sha256"].as<const char*>());
  out += "\",\"key_id\":\"";
  appendJsonEscaped(out, m["key_id"].as<const char*>());
  out += "\"}";
  return true;
}

/// Full device-side gate: pinned key, signature, hardware kind/model, version.
/// Returns an empty string on success, or a short error code for the backend.
inline String verifyManifest(const String& manifestJson, const String& signatureHex, const String& publicKeyHex,
                             OtaInfo& info, const char* deviceKind, const char* hardwareModel,
                             uint32_t currentVersionCode) {
  JsonDocument doc;
  DeserializationError err = deserializeJson(doc, manifestJson);
  if (err) return "bad_manifest";
  JsonObjectConst m = doc.as<JsonObjectConst>();
  String canonical;
  if (!canonicalManifest(m, canonical)) return "bad_manifest";

  if (!publicKeyHex.equalsIgnoreCase(OTA_PUBLIC_KEY_HEX)) return "untrusted_key";

  info.artifact_id = m["artifact_id"].as<const char*>();
  info.kind = m["kind"].as<const char*>();
  info.version = m["version"].as<const char*>();
  info.version_code = (uint32_t)(uint64_t)m["version_code"];
  info.hardware_model = m["hardware_model"].as<const char*>();
  info.has_hardware_revision = !m["hardware_revision"].isNull();
  if (info.has_hardware_revision) info.hardware_revision = m["hardware_revision"].as<const char*>();
  info.anti_rollback = (uint32_t)(uint64_t)m["anti_rollback"];
  info.size = (uint32_t)(uint64_t)m["size"];
  info.sha256 = m["sha256"].as<const char*>();
  info.key_id = m["key_id"].as<const char*>();

  if (!info.kind.equals(deviceKind)) return "wrong_kind";
  if (!info.hardware_model.equalsIgnoreCase(hardwareModel)) return "wrong_hardware";
  if (info.version_code < currentVersionCode) return "version_too_old";
  if (info.anti_rollback < currentVersionCode) return "anti_rollback";
  if (info.size == 0 || info.size > 8u * 1024u * 1024u) return "bad_size";
  if (info.sha256.length() != 64) return "bad_hash";

  uint8_t pk[32];
  uint8_t sig[64];
  if (!hexToBytes(publicKeyHex, pk, 32)) return "untrusted_key";
  if (!hexToBytes(signatureHex, sig, 64)) return "bad_signature";
  if (ed25519_sign_open((const unsigned char*)canonical.c_str(), canonical.length(), pk, sig) != 0) {
    return "bad_signature";
  }
  return "";
}

}  // namespace pmp

// Host regression vector: canonical OtaManifest signed by power-core (Ed25519 seed 07..07).
// Regenerate message/signature with: cargo run -p power-core --example manifest_vector
// Build/run: bash scripts/host_tests.sh
#include <stdio.h>
#include <string.h>
#include "ed25519.h"

static int hv(char c) { return c >= '0' && c <= '9' ? c - '0' : (c >= 'a' && c <= 'f' ? c - 'a' + 10 : c - 'A' + 10); }
static size_t unhex(const char* s, unsigned char* out) { size_t n = strlen(s) / 2; for (size_t i = 0; i < n; ++i) out[i] = (unsigned char)((hv(s[2 * i]) << 4) | hv(s[2 * i + 1])); return n; }

int main(void) {
  static const char* msg = "{\"manifest_version\":1,\"artifact_id\":\"11111111-2222-3333-4444-555555555555\",\"kind\":\"node-panel\",\"version\":\"2.0.0\",\"version_code\":20000,\"hardware_model\":\"esp32\",\"hardware_revision\":null,\"anti_rollback\":20000,\"size\":829072,\"sha256\":\"abababababababababababababababababababababababababababababababab\",\"key_id\":\"dev-1\"}";
  const char* sigHex = "0a3e34078eeea7100e92d5bebe0754508147b31fb8eb909582f12a3b7d109e5ef405ee248991d52514bbda489ccffb67eb0763642f3a35d25c89fb2beffd8107";
  const char* pkHex = "ea4a6c63e29c520abef5507b132ec5f9954776aebebe7b92421eea691446d22c";
  unsigned char sig[64], pk[32];
  unhex(sigHex, sig);
  unhex(pkHex, pk);
  int ok = ed25519_sign_open((const unsigned char*)msg, strlen(msg), pk, sig);
  char tampered[1024];
  strncpy(tampered, msg, sizeof(tampered) - 1);
  tampered[sizeof(tampered) - 1] = 0;
  tampered[strlen(tampered) - 2] = '9';  // flip last version/key digit in key_id
  int bad = ed25519_sign_open((const unsigned char*)tampered, strlen(tampered), pk, sig);
  printf("Rust->C Ed25519 vector: valid rc=%d tampered rc=%d\n", ok, bad);
  return (ok == 0 && bad != 0) ? 0 : 1;
}

#!/usr/bin/env bash
# Host-side checks that don't need an ESP32 or Docker:
#   1. C++17 serial framing test vs the Rust-compatible wire format.
#   2. Rust -> C Ed25519 manifest vector (canonical JSON + ed25519-donna verify-only).
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TMP="${TMPDIR:-/tmp}/powerd-host-tests"
mkdir -p "$TMP"

g++ -std=c++17 -Wall -Wextra -I"$ROOT/firmware/shared/include" \
  "$ROOT/firmware/test/test_protocol.cpp" -o "$TMP/test_protocol"
"$TMP/test_protocol"

gcc -DED25519_CUSTOMRANDOM -DED25519_REFHASH -I"$ROOT/firmware/lib/ed25519-donna" \
  "$ROOT/firmware/test/test_ed25519_vector.c" "$ROOT/firmware/lib/ed25519-donna/ed25519.c" \
  -o "$TMP/test_ed25519_vector"
"$TMP/test_ed25519_vector"

# Verify the Rust producer still matches the C test vector.
cargo run --quiet --manifest-path "$ROOT/Cargo.toml" -p power-core --example manifest_vector > "$TMP/manifest_vector.txt"
if ! grep -qF '"manifest_version":1,"artifact_id":"11111111-2222-3333-4444-555555555555"' "$TMP/manifest_vector.txt"; then
  echo "manifest_vector output changed; regenerate firmware/test/test_ed25519_vector.c" >&2
  exit 1
fi
echo "host tests passed: protocol framing + Rust->C Ed25519 manifest vector"

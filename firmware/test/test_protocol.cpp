// Host test for shared protocol framing. Build/run:
//   g++ -std=c++17 -I shared/include test/test_protocol.cpp -o /tmp/proto_test && /tmp/proto_test
#include "protocol.hpp"
#include <assert.h>
#include <stdio.h>

using namespace pmp;

static void testRoundtrip() {
  Frame f;
  f.kind = FRAME_OTA_CHUNK;
  f.flags = FLAG_ACK_REQUIRED | FLAG_PRIORITY;
  f.seq = 4242;
  f.ack = 17;
  for (int i = 0; i < 512; ++i) f.payload.push_back((uint8_t)(i & 0xFF));
  std::vector<uint8_t> wire;
  assert(encodeFrame(f, wire));
  assert(wire.back() == 0);
  Frame back;
  assert(decodeFrame(wire.data(), wire.size(), back));
  assert(back.kind == f.kind && back.flags == f.flags && back.seq == f.seq && back.ack == f.ack);
  assert(back.payload == f.payload);
}

static void testCorruption() {
  Frame f;
  f.kind = FRAME_CONFIG;
  f.seq = 7;
  f.payload = {'{', '"', 'x', '"', ':', '1', '}'};
  std::vector<uint8_t> wire;
  assert(encodeFrame(f, wire));
  std::vector<uint8_t> bad = wire;
  bad[3] ^= 0x55;
  Frame out;
  assert(!decodeFrame(bad.data(), bad.size(), out));

  StreamDecoder dec;
  std::vector<uint8_t> stream = {'g', 'a', 'r', 0};
  stream.insert(stream.end(), wire.begin(), wire.end());
  stream.insert(stream.end(), bad.begin(), bad.end());
  stream.insert(stream.end(), wire.begin(), wire.end());
  auto frames = dec.feed(stream.data(), stream.size());
  assert(frames.size() == 2);
  assert(frames[0].kind == FRAME_CONFIG);
  assert(dec.corrupt() >= 1);
}

static void testLargeAndEmpty() {
  for (size_t len : {0ul, 1ul, 254ul, 255ul, 1000ul, MAX_PAYLOAD}) {
    Frame f;
    f.kind = FRAME_TELEMETRY_JSON;
    f.seq = 99;
    f.payload.assign(len, 0xCC);
    std::vector<uint8_t> wire;
    assert(encodeFrame(f, wire));
    Frame back;
    assert(decodeFrame(wire.data(), wire.size(), back));
    assert(back.payload.size() == len);
  }
  Frame tooBig;
  tooBig.kind = FRAME_OTA_CHUNK;
  tooBig.payload.assign(MAX_PAYLOAD + 1, 1);
  std::vector<uint8_t> wire;
  assert(!encodeFrame(tooBig, wire));
}

int main() {
  testRoundtrip();
  testCorruption();
  testLargeAndEmpty();
  printf("protocol host tests passed\n");
  return 0;
}

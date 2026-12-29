// Custom random source for ed25519-donna. Devices only verify signatures;
// signing on-device is intentionally not part of the firmware trust model.
#ifdef ESP_PLATFORM
#include <esp_system.h>
#else
#include <stdio.h>
#include <stdlib.h>
#endif
void ed25519_randombytes_unsafe(void *p, size_t len) {
#ifdef ESP_PLATFORM
  esp_fill_random(p, len);
#else
  FILE *f = fopen("/dev/urandom", "rb");
  if (f) { size_t n = fread(p, 1, len, f); (void)n; fclose(f); }
#endif
}

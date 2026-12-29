// Strong ESP-IDF application descriptor override.
//
// The prebuilt Arduino ESP32 SDK ships esp_app_desc.c.obj with the generic
// "arduino-lib-builder" version. Defining esp_app_desc here (placed in
// .rodata_desc, which the linker puts at the start of DROM) gives every image
// the real Power Monitoring version and project name so the backend image
// validator can prove that declared == embedded before signing an OTA release.
#pragma once
#include <esp_app_format.h>

#ifndef FW_PROJECT_NAME
#define FW_PROJECT_NAME "power-monitoring-firmware"
#endif

extern "C" __attribute__((section(".rodata_desc"), used, aligned(4))) const esp_app_desc_t esp_app_desc = {
    ESP_APP_DESC_MAGIC_WORD,
    0,
    {0, 0},
    FW_VERSION,
    FW_PROJECT_NAME,
    __TIME__,
    __DATE__,
    "arduino-esp32-2.0.17+powerd",
    {0},
    {0},
};

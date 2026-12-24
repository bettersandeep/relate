### Notes

- ESP-IDF builds (ESP32-S3) now carry a 2 MiB query worker and a host-stack budget in the parser, sized from device measurements, so nested statements are refused with the typed nesting error instead of crashing the device (ADR-1038). Native and wasm32 are unchanged.

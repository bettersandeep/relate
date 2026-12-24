### Notes

- The storage crate's file locks, directory barrier and no-follow opens are now target seams (ADR-1035): ESP-IDF (ESP32-S3) takes a process-wide lock registry that keeps the single-writer guarantee, and a no-op directory barrier. Native and wasm32 behaviour is unchanged.

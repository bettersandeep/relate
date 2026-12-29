---
type: adr
area: infra
claim: e325fd60c48909a08c518438e9d62e08566390b5
date: 2026-12-23
deciders: the maintainers
name: 1037-esp-idf-is-a-supported-embedding-target-checked-by-a-compile-only-lane
status: accepted
tags:
  - ci
  - portability
  - workspace
title: ESP-IDF is a supported embedding target for the engine, built without default features and checked by a compile-only lane
REFERENCES:
  - "[[adr/1026-64-bit-atomics-come-from-one-relate-core-seam]]"
  - "[[adr/1035-esp-idf-store-locks-are-a-process-wide-registry-and-directory-syncs-are-the-hosts-own]]"
---

# ADR-1037: ESP-IDF is a supported embedding target for the engine

## Context

The `relate` crate is an embedded engine, and microcontrollers running ESP-IDF
(the ESP32 family) are a natural host for an on-device graph. A port built the
engine for `xtensa-esp32s3-espidf` and ran it on an ESP32-S3 module with 16 MB
of flash and 8 MB of PSRAM: an in-memory store opened in 18 ms, a durable store
on LittleFS opened in 0.1 to 0.7 s, persisted across reboots and refused a
second writable open.

What stood in the way, and where each piece is decided:

- ESP-IDF is a `unix`-family target whose maximum atomic width is 32 bits:
  [ADR-1026](./1026-64-bit-atomics-come-from-one-relate-core-seam.md).
- Its VFS refuses to open a directory as a file, it has no `flock` and no
  `O_NOFOLLOW`:
  [ADR-1035](./1035-esp-idf-store-locks-are-a-process-wide-registry-and-directory-syncs-are-the-hosts-own.md).
- Arrow does not build for Xtensa, so the Parquet codec
  ([ADR-0105](./0105-optional-parquet-codec.md)) is unavailable.
- The query worker's 64 MiB stack
  ([ADR-0259](./0259-query-execution-stack-provisioning.md)) is larger than the
  whole device's memory; a smaller worker needs a host-stack budget, which is a
  later record.
- The firmware is about 10 MB. The original ESP32 maps only about 3.2 MB of
  code from flash and cannot hold it; the ESP32-S3 maps it.

Nothing stopped new engine code from breaking the target again: a `main` that
added direct `AtomicU64` imports after the port was made would have failed on
the device only.

## Decision

1. **The engine crates build for the `*-espidf` targets** with default features
   off, so stores use the JSON checkpoint codec. Parquet stays a native-only
   feature, as it is for wasm32 ([ADR-0085](./0085-wasm32-build-split.md)).
2. **Target differences are gated by `target_os = "espidf"` or a capability
   `cfg` at the existing seams** (atomics, file locks, the host directory
   barrier, file identity), never inside shared bodies. ESP-IDF keeps threads,
   so unlike wasm32 the query worker and the background workers run as on
   native hosts.
3. **A compile-only lane checks the target on every pull request** that
   touches the engine: `cargo +esp check -p relate --lib --no-default-features
   -Z build-std=std,panic_abort --target xtensa-esp32s3-espidf` with the
   Espressif Rust toolchain installed by `espup`. It runs no tests and no clippy:
   the Espressif toolchain is newer than the pinned one and fires lints the
   pinned clippy does not. It reports engine breakage of the target; it does not
   run on a device.
4. **A source guard keeps 64-bit atomics on the seam**
   (`scripts/check_atomic64_seam.py`), because clippy cannot: on native the seam
   is std's type and a re-export resolves to its original path.
5. **Device and emulator verification lives outside this repository**, in
   `relate-embedded`: firmware crates, board configuration, pinned device
   toolchains, QEMU runs of boot, persistence and the stack budget, and the
   per-profile size record. This repository checks that the engine compiles
   for the target; that repository checks that it runs.
6. **Supported targets are tiered:** compile-checked here on every pull request
   (tier 2), and additionally booted in an emulator or on hardware there at
   each release (tier 1). The ESP32-S3 with 8 MB of PSRAM is the first target.
   `no_std` targets and chips without enough RAM or code-mapping space (the
   original ESP32; the C3 and C6 without PSRAM) are out of scope.

## Alternatives considered

- **No lane; rely on the device repository's nightly build.** Rejected: that
  finds a break a day late and after the merge; the engine's own pull request
  should say it.
- **Run the device repository's firmware build per pull request.** Rejected:
  it needs ESP-IDF (a multi-gigabyte download) and runs about fourteen minutes
  cold for the same signal a compile check gives in a few.
- **Treat ESP-IDF like wasm32** and run statements on the caller's thread.
  Rejected: ESP-IDF has threads, and the worker is what gives a statement a
  known stack budget.
- **A `no_std` engine.** Rejected: the engine depends on `std` threads, files
  and collections throughout; ESP-IDF provides `std`.
- **A clippy `disallowed-types` rule for the atomics seam.** Rejected (see
  ADR-1026): it flags the seam's own users on native.

## Consequences

- Breaking the ESP-IDF build becomes a pull-request failure, not a later
  surprise. The lane adds a toolchain install (a few minutes) and a
  `build-std` compile to engine pull requests; its measured wall-clock is
  recorded in the lane's first run.
- On-device behaviour is not covered here. On an ESP32-S3 with LittleFS on
  internal flash, a durable store opened, persisted across reboots and refused
  a second writer; FAT is untested.
- Durable stores on internal flash need the host to route flash operations off
  PSRAM-stack threads (Espressif's `esp_flash_dispatcher`): writing flash
  disables the cache, which ESP-IDF allows only from a task whose stack is in
  internal RAM. The host requirements are documented with the firmware.
- The worker stack size and the host-stack budget for the target are decided in
  a following record; until then a build for the target compiles but a statement
  can overflow the device's stack.

## Later references

- [ADR-1070](./1070-the-esp-idf-compile-lane-also-checks-the-risc-v-esp32-p4-target.md)
  adds the RISC-V ESP32-P4 (`riscv32imafc-esp-espidf`) to the compile-only
  lane as a second job.

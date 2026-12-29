---
type: adr
area: infra
claim: 8b5bf9b24edc97dd234575579a906bb849404651
date: 2026-12-29
deciders: the maintainers
name: 1070-the-esp-idf-compile-lane-also-checks-the-risc-v-esp32-p4-target
status: accepted
tags:
  - ci
  - portability
title: The ESP-IDF compile-only lane also checks the RISC-V ESP32-P4 target
REFERENCES:
  - "[[adr/1026-64-bit-atomics-come-from-one-relate-core-seam]]"
  - "[[adr/1037-esp-idf-is-a-supported-embedding-target-checked-by-a-compile-only-lane]]"
---

# ADR-1070: The ESP-IDF compile-only lane also checks the RISC-V ESP32-P4 target

## Context

[ADR-1037](./1037-esp-idf-is-a-supported-embedding-target-checked-by-a-compile-only-lane.md)
makes ESP-IDF a supported embedding target and checks it with a compile-only
lane for one target, `xtensa-esp32s3-espidf`. The ESP32-P4 is a RISC-V chip
(`riscv32imafc-esp-espidf`) with a dual-core application processor, large PSRAM
and a hardware FPU, so it is the next ESP32-family host for an on-device graph.
Nothing checks that the engine still compiles for it.

What decides how the check can be run:

- `riscv32imafc-esp-espidf` is a tier 3 target in rustc: there is no prebuilt
  `std`, so `-Z build-std` is needed.
- Upstream `std` does not currently build for it. With the pinned toolchain
  (using `RUSTC_BOOTSTRAP`) the build fails inside `std` on `libc` having no
  `AT_FDCWD`, and with a recent nightly on `libc::stat` having no `st_mtime`.
  Neither failure is in the engine.
- Espressif's `esp` Rust toolchain, installed by `espup` for the Xtensa lane,
  carries a `std` that builds, and it also builds the RISC-V ESP-IDF targets.
  A check of the engine for the P4 on that toolchain compiles every engine
  crate, `relate` included.
- The P4 has 32-bit atomics only, like the S3, so
  [ADR-1026](./1026-64-bit-atomics-come-from-one-relate-core-seam.md) already
  covers it; the source guard needs no change.

## Decision

1. **The compile-only lane gains a second job** in the same workflow, with the
   same shape as the Xtensa one: `cargo +esp check -p relate --lib
   --no-default-features -Z build-std=std,panic_abort --target
   riscv32imafc-esp-espidf`, on the Espressif toolchain installed by `espup`.
   It runs on the same pull requests, the same path filter and the same
   timeout as the Xtensa job, runs no tests and no clippy, and does not run on
   a device. All other rules of ADR-1037 apply to it unchanged.
2. **The ESP32-P4 joins the supported targets at tier 2** (compile-checked per
   pull request). Tier 1 (booted in an emulator or on hardware at each
   release) is decided in the device repository once a P4 runs there.
3. **The check depends on the Espressif toolchain's `std`**, not on rustc's.
   If upstream `std` builds the target, the lane may move to the pinned
   toolchain; until then a breakage of the `esp` toolchain is a lane failure
   to investigate, not a reason to drop the check.

## Alternatives considered

- **Pinned toolchain or a nightly with `-Z build-std`.** Rejected: both fail
  inside `std` for this target today (see Context).
- **Check only the engine crates that do not need `std` for files.** Rejected:
  a partial check says less than the Xtensa lane and hides breakage in the
  crates the device actually runs.
- **Leave the P4 unchecked until a board runs in the device repository.**
  Rejected: that finds an engine break after the merge, the reason ADR-1037
  has a lane at all.

## Consequences

- A pull request that breaks the engine for the P4 fails a check in the pull
  request, as for the S3. The job adds one `espup` install and a `build-std`
  compile (about a minute of compiling after the toolchain install).
- Whether the new job is a required check is a branch-protection setting, not
  part of this record.
- On-device behaviour of the P4 is not covered here: no ESP32-P4 has run the
  engine yet, and its flash, PSRAM and stack limits are decided with the device
  repository, as ADR-1037 does for the S3.

### Notes

- The all-features and wasm32 lint gates each have a checked-in can-fail test (`test_clippy_all_features_seeded.sh`, `test_clippy_wasm32_seeded.sh`): a scratch workspace whose only lint sits behind a non-default feature, or behind `cfg(target_arch = "wasm32")`, must turn the gate red and the same gate green without it. `scripts/clippy-all-features.sh` takes an optional `CLIPPY_WORKSPACE_ROOT` (unset in CI); the `lint-features` and `wasm` stages run their tests with `RELATE_REQUIRE_TOOLS=1`, so a missing tool fails there.

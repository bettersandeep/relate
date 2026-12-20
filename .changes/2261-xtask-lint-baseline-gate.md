### Notes

- `cargo xtask lint-baseline` counts every `#[expect(..)]` lint waiver per
  crate and lint and holds the count to the committed
  `testing/xtask/lint-baseline.txt`, which may only shrink (ADR-0963). It
  runs in the lint job after `shape`.

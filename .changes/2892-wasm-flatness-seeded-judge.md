### Notes

- The wasm linear-memory flatness verdict is now one judge (`assertFlat` in `surfaces/relate-wasm/tests/judges.mjs`) with bundle-free seeded fixtures in `judges.test.mjs` (a case that gained a page must fail naming itself, flat readings must pass), and the bundle test requires the judge to read a planted leak (a database the harness never frees) red. The manual `Background cadences` run gains `only: wasm` to run the full wasm lane alone.

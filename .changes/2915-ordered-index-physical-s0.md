### Notes

- Behind the `physical-plan` preview, `ORDER BY n.k [DESC] [SKIP s] [LIMIT l]` over a RANGE-indexed label lowers to an
  ordered index scan plus a lazy null scan (ADR-1083 S0, a measurement prototype): tied buckets stream in bounded
  chunks, `SKIP`/`LIMIT` resolve as literals or parameters with the interpreter's validation, and a read the index
  cannot answer in key order (mixed `Int`/`Float`, `NaN`, a pinned older snapshot, pending writes) runs the
  interpreter. The index-kind check for physical `NodeIndexSeek` ranking now requires a RANGE index.

### Notes

- Behind the `physical-plan` preview, `n.k IN <list|$param>` over a RANGE-indexed label — both unordered and under
  `ORDER BY n.k [DESC] [SKIP s] [LIMIT l]` — lowers to `NodeIndexMultiSeek` under `ChooseAccess`, priced once at
  statement open by bounded index cardinality instead of a fixed list-length cutoff (ADR-1083 S4). Non-list or
  unindexable parameter values fall back to the scan/ordered arm with the interpreter's semantics, and `USING SCAN`
  prunes the multi-seek.

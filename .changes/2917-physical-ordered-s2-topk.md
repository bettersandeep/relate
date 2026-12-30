### Notes

- Physical ordered execution (ADR-1083 S2, behind `PreviewFeature::PhysicalPlan`) now elides the null-scan `Concat` arm when `WHERE` guarantees `n.k IS NOT NULL` (including `NOT (n.k IS NULL)`), bounds `OrderedIndexScan` walks to open-resolved `RangeWindow` intervals (literal and `$param`), and falls back cleanly in-plan to a memory-charged bounded `TopK` operator via zero-clone `ChooseAccess` when an index is ineligible or pruned by `USING SCAN`.

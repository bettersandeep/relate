### Notes

- `PROFILE` now executes through compiled `PhysicalOp` plans (ADR-0914) instead of falling back to the clause interpreter, reporting real `PlanNode` reads, index attribution (`served_by`), rows, and exact early-stop `LIMIT` node reads.

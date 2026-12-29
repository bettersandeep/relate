### Fixed

- `USING SCAN n:N` is now honoured by an ordered `ORDER BY ... LIMIT` page
  over a range-indexed property, including `RETURN DISTINCT`: the hinted
  query scans the label instead of reading the index, while the unhinted
  query keeps its index access.

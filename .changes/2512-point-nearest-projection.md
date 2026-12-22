### Changed

- Nearest-page queries that project only the distance, or the distance plus
  other properties of the same node, now use the `POINT` index's exact walk
  instead of scanning the label: results and order are unchanged, and the
  page reads only the nodes it returns.

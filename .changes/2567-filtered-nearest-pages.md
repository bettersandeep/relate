### Changed

- A nearest page filtered by one boolean equality on the same node now
  reads the `POINT` index's distance prefixes instead of every equality
  match: rows, order and ties are unchanged, and
  `RELATE_POINT_FILTERED_NEAREST=off` runs the ordinary plan.

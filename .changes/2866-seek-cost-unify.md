### Changed

- Unified bounded posting-length costing (`scan::count_until`, `ExecGraph::lookup_*_cardinality_capped`, `Seek::cardinality_capped`) and collapsed ordered-walk decline decisions into one shared `ordered_walk_declines_to_seek` helper.

### Fixed

- Seek unbound undirected relationships by `id(r)` / `elementId(r)` (or pre-bound relationship variables) through `RelSeek` instead of scanning all nodes and adjacencies, emitting both valid orientations for non-loops and one row for self-loops.

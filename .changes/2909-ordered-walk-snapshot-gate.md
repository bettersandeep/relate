### Fixed

- Ordered range-index walks (`ordered_posted_walk_from` / `ordered_posted_walk_in_window`) now verify that the statement snapshot matches the latest committed snapshot with no active write window both before and after draining the index dirty set, preventing a superseded unpostable (`NaN`) value from being omitted at a pinned older snapshot or under a concurrent commit.

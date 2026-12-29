### Changed

- Replaced recursive GPM fixed-prefix backward search with an explicit iterative frame stack, stamped `phase_walk` on parallel middle-start counts, and consolidated subquery-fold raise-safety and row-preserving `RETURN` checks onto `BindingKinds::projection_items_that_can_raise` and `ReturnWithSuffix::row_preserving`.

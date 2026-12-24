### Fixed

- `coll.zip`, `coll.hasAnyOf`, `coll.hasAllOf` and `coll.hasNoneOf` now answer null when any argument is null and a sibling's type is only known per row (`coll.zip(n.missing, n.age)`, `coll.hasAnyOf(n.age, n.missing)`), instead of raising a type error. An argument of a statically known wrong type (a literal, or a `WITH`- or `UNWIND`-bound constant) is refused at plan time even beside a null (`coll.hasAnyOf(null, 1)`), with `Invalid input 'INTEGER' for argument at index 1 of function coll.hasAnyOf(). Expected to be LIST.`, instead of answering null.

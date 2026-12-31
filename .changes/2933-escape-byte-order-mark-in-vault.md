### Fixed

- A byte order mark (U+FEFF) in a value, a key or a label no longer makes a
  markdown vault unopenable: it is written as a `\ufeff` escape in the
  frontmatter and reads back unchanged. A vault already broken this way
  opens again once the raw mark in its note is replaced by `\ufeff` or removed.

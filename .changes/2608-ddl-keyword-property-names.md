### Fixed

- Schema DDL and index hints accept a clause keyword as a property name,
  as expressions and Neo4j do: `CREATE INDEX FOR (n:L) ON (n.BY)` plans
  instead of failing with 42N06.

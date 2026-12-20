# Cypher Syntax Reference

Relate implements the [openCypher](https://opencypher.org/) query language (measured by the spec harness against the openCypher TCK — coverage reported per PR, regressions gated, ADR-0482, ADR-0520, ADR-0661) plus a large slice of Neo4j's post-standard Cypher (GQL alignment), verified against an evaluation suite derived from ~200 Neo4j CIP documents. This page documents the openCypher base first, then the Neo4j / GQL extensions.

For the full language semantics behind the extensions, consult the
[Neo4j Cypher Manual](https://neo4j.com/docs/cypher-manual/current/introduction/)
and the [Cypher refcard](https://neo4j.com/docs/cypher-manual/current/cheat-sheet/) --
Relate tracks that surface via the CIP evaluation suite rather than
re-documenting every detail here.

## Identifiers

Unquoted identifiers -- variables, labels, relationship types, property keys,
map keys, aliases and parameter names -- may contain Unicode letters. Under
CYPHER 25 the rule is a BMP-only Unicode 13.0.0 predicate with no exceptions
([ADR-0182](../adr/0182-unicode-identifiers.md)):

- an **identifier start** has `General_Category` in {`Lu`, `Ll`, `Lt`, `Lm`,
  `Lo`, `Nl`, `Pc`} and is not `Pattern_Syntax`;
- an **identifier part** has `General_Category` in the start set plus
  {`Mn`, `Mc`, `Nd`, `Sc`} and is not `Pattern_Syntax`.

ASCII `[A-Za-z_]` / `[A-Za-z0-9_]` is always valid; supplementary-plane
characters (beyond U+FFFF) are never identifier characters; and the tables
are Unicode 13.0.0, not a newer runtime's. Identifiers are compared
code-point-exact: there is no normalization, no case folding and no keyword
lookalike -- `ſKIP` (U+017F) is an ordinary identifier, not the `SKIP`
keyword.

```cypher
CREATE (a:Ärzte {Größe: 'Dr. Müller'})-[:BESCHÄFTIGT]->(b:Praxis {Größe: 'Praxis Ünver'});
MATCH (a:Ärzte)-[:BESCHÄFTIGT]->(b:Praxis)
WHERE a.Größe = $größe
RETURN labels(a) AS labels, b.Größe AS größe;
```

Anything else -- a supplementary-plane character or a name with punctuation --
still goes in backticks: `` `café` ``. A reserved word needs no backticks
where it is read as a symbolic name: aliases after `AS`/`YIELD`, variable
references, binding variables (node, relationship and path patterns,
`FOREACH`, comprehensions, quantifiers, `reduce`, `CALL` import) and map
keys accept any keyword spelling unquoted, kept as written
([ADR-0191](../adr/0191-keywords-as-symbolic-names.md)). It does need them
where an existing meaning wins: the literals `TRUE`, `FALSE`, `NULL`, `INF`,
`INFINITY` and `NAN`; a prefix `NOT`; `DISTINCT`/`ALL` directly after
`RETURN`/`WITH` or inside `fn(`; the `CASE`/`COUNT`/`EXISTS`/`COLLECT`
forms; the inline element predicate (`(WHERE 1 = 1)`); and `IS NOT`
negation (`n IS Not`, ADR-0169). Non-ASCII names are always re-emitted
backtick-quoted by the formatter.

`INF`, `INFINITY` and `NAN` (any case) are float literals in every
expression position, even when a variable of that name is in scope — the
same as Neo4j. `UNWIND [1] AS inf RETURN inf` returns `Infinity`, and
`MATCH (inf:X) RETURN inf.id` fails with a type error because `inf` is a
float. Binding the name is legal and silent; backticks select the variable:
`` UNWIND [1] AS `inf` RETURN `inf` `` returns `1`. A property or map key
named `inf` after a dot or inside a map literal is unaffected, and
`DELETE inf` is rejected with a message that names the backtick form
([ADR-0280](../adr/0280-inf-nan-variable-semantics.md)).

## Reading clauses

### MATCH

Find patterns in the graph:

```cypher
MATCH (n:Label {prop: 'value'})
RETURN n;
```

#### Node patterns

```cypher
(n)                      -- any node
(n:Person)               -- node with label
(n:Person:Employee)      -- multiple labels
(n {name: 'Alice'})      -- with properties
(n:Person {name: 'Alice'}) -- label + properties
```

#### Relationship patterns

```cypher
(a)-[r]->(b)             -- directed right
(a)<-[r]-(b)             -- directed left
(a)-[r]-(b)              -- undirected
(a)-[:KNOWS]->(b)        -- with type
(a)-[:KNOWS|LIKES]->(b)  -- multiple types
(a)-[r:KNOWS {since: 2020}]->(b)  -- with properties
```

#### Variable-length paths

```cypher
(a)-[*1..3]->(b)         -- 1 to 3 hops
(a)-[:KNOWS*2]->(b)      -- exactly 2 hops
(a)-[*..5]->(b)          -- up to 5 hops
```

An explicit upper bound above the traversal-depth admission limit
(500 hops by default) on a general enumeration pattern is rejected at
admission with `TraversalDepthExceeded`, a traversal-work safety limit
rather than a database limit. Trail-or-stricter shortest-path selectors
and `shortestPath()` / `allShortestPaths()` expressions are exempt. Raise
the limit with `--max-traversal-depth N` (1 through 10000) or
`RELATE_MAX_TRAVERSAL_DEPTH`; an unbounded upper bound (`*`, `*1..`)
is exempt: a classic walk is not capped at a hop count, it runs to the
live relationship count (see
[Limitations](../limitations.md#traversal-depth)). See
[ADR-0466](https://github.com/relatedb/relate/blob/main/docs/adr/0466-traversal-depth-admission-limit.md),
[ADR-0843](https://github.com/relatedb/relate/blob/main/docs/adr/0843-engine-aware-traversal-depth-limit.md),
and [Limitations](../limitations.md#traversal-depth).

#### Named paths

Bind a matched path to a variable:

```cypher
MATCH p = (a:Person)-[:KNOWS]->(b:Person)
RETURN p, nodes(p), relationships(p), length(p);
```

Named paths work with variable-length patterns and path functions like `nodes()`, `relationships()`, and `length()`.

### OPTIONAL MATCH

Like `MATCH`, but returns `null` for unmatched patterns instead of filtering the row:

```cypher
MATCH (p:Person)
OPTIONAL MATCH (p)-[:LIVES_IN]->(c:City)
RETURN p.name, c.name;
```

### WHERE

Filter results:

```cypher
MATCH (p:Person)
WHERE p.age > 25 AND p.city = 'NYC'
RETURN p.name;
```

#### Comparison operators

| Operator | Description |
|----------|-------------|
| `=` | Equal |
| `<>` | Not equal |
| `<` | Less than |
| `>` | Greater than |
| `<=` | Less than or equal |
| `>=` | Greater than or equal |

#### Chronological comparisons

Cypher 25's four temporal comparison operators are default dialect
(ADR-0922) — no preview opt-in, valid wherever a comparison is:

| Operator | Meaning |
|----------|---------|
| `IS [NOT] BEFORE` | left instant strictly precedes the right |
| `IS [NOT] AFTER` | left instant strictly follows the right |
| `IS [NOT] SAME INSTANT` | both denote the same UTC instant |
| `IS [NOT] SAME REPRESENTATION` | same temporal instant type and equal under `=` (local clock plus zone identity) |

All four operators compare same-family temporal instants (`DATE`, `LOCAL TIME`,
`ZONED TIME`, `LOCAL DATETIME`, `ZONED DATETIME`). Mixed families,
non-temporals, and `DURATION` values return `null` for `BEFORE`/`AFTER` and
`false` for `SAME INSTANT`/`SAME REPRESENTATION` (`true` when negated with
`NOT`).

```cypher
RETURN datetime('2020-01-01T12:00+01:00') IS SAME INSTANT datetime('2020-01-01T11:00Z');
```

The four words stay ordinary identifiers everywhere else.

#### Boolean operators

`AND`, `OR`, `NOT`, `XOR`

#### String predicates

```cypher
WHERE p.name STARTS WITH 'A'
WHERE p.name ENDS WITH 'son'
WHERE p.name CONTAINS 'lic'
```

#### Null checks

```cypher
WHERE p.age IS NULL
WHERE p.age IS NOT NULL
```

#### List membership

```cypher
WHERE p.age IN [25, 30, 35]
```

### SEARCH

Restrict a `MATCH` to the entities of a vector or full-text index (Neo4j's
`SEARCH` clause, CIP-224 / CIP-225). The query is `FOR <expr>`, the `LIMIT`
is mandatory, and an optional `SCORE AS <var>` exposes the relevance score:

```cypher
-- Vector search (exact top-k): nearest neighbours of a query vector
MATCH (n:Doc)
SEARCH n IN (VECTOR INDEX doc_embed FOR $queryVector LIMIT 10)
SCORE AS relevance
RETURN n.title, relevance;

-- Full-text search: term match over the indexed string properties
MATCH (n:Doc)
SEARCH n IN (FULLTEXT INDEX doc_text FOR 'graph database' LIMIT 10)
SCORE AS relevance
RETURN n.title, relevance;
```

Rules, matching Neo4j:

- the binding variable (the `n` after `SEARCH`) must be declared by the same
  `MATCH` pattern the SEARCH annotates, and the search query cannot reference it
- the index must exist and be of the matching kind (a full-text search over a
  vector index raises `WrongIndexType`); an index created inside the open
  transaction is still populating — searching it raises the transient
  `IndexStillPopulating` rejection until the transaction ends; a
  full-text index created eventually consistent (its
  `fulltext.eventually_consistent` config) raises
  `EventuallyConsistentIndexNotSupported` — the
  `db.index.fulltext.query*` procedures remain the supported surface for
  such an index, and `CALL
  db.index.fulltext.awaitEventuallyConsistentIndexRefresh()` is the
  void no-op that waits for nothing (committed updates apply
  synchronously)
- `WHERE` inside the search serves both index kinds; its predicates name the
  binding variable and may read the index's `WITH [...]`-declared properties
  (a vector source's declared set — a full-text source's inner WHERE reads
  the entity's own properties, whatever they are), test the entity itself
  (`n IN <expr>`, the match filter), or test its id (`id(n) IN <expr>`). A
  right-hand side may be any expression over the incoming row, a correlated
  `COLLECT` subquery included. The admitted property predicates are the
  simple comparisons (`=`, `<`, `<=`, `>`, `>=`), `IS [NOT] NULL` and
  `IN <list>`, joined by `AND` (at most one predicate per property, or one
  lower plus one upper bound); `OR`, general `NOT`, `STARTS WITH`,
  `ENDS WITH`, `CONTAINS` and `=~` are rejected with
  `InvalidSearchFilterPredicate`. On a vector source the engine evaluates
  the admitted property predicates as a pre-filter on the candidate scan
  where that pays (the exact scan then scores only rows whose filter
  properties pass); the answer is unchanged either way
- `SKIP`/`OFFSET` is **full-text only**; on a vector search it is rejected
- `WITH ANALYZER <expr>` is accepted on full-text searches: a STRING names
  one of the admitted analyzers (`db.index.fulltext.listAvailableAnalyzers`
  lists them) and overrides the query side only; null is no override, so
  the index's own analyzer runs
- the searched `MATCH` pattern may be any pattern the general `MATCH`
  machinery accepts: multi-component, multi-hop, variable-length,
  quantified, selected and multi-variable patterns all carry a SEARCH
  clause (the shape restriction and its preview gate were retired with
  the reference implementation's own graduation, ADR-0678)

The window — `SKIP` and `LIMIT` — pages over the entities the whole
`MATCH` statement keeps: the pattern's own labels and predicates, the
outer `WHERE` (written before or after the SEARCH), and a binding the
earlier clauses already bound all restrict the candidate set before the
window, so the `LIMIT` counts surviving entities rather than raw hits and
a WHERE-passing entity ranked below the raw top-k still enters. A
constraint the index definition already implies (its own labels or types)
restricts nothing, so such patterns keep the unrestricted window. Every
row of a kept entity rides along: the window counts entities, not rows.

#### Hybrid search (COMBINE, preview)

Two or more index searches can be fused into a single ranking with weighted
reciprocal rank fusion (`COMBINE`), behind the `RELATE_PREVIEW=hybrid-search`
preview gate (`--preview hybrid-search`, `OpenOptions.preview`, or
`relate.yaml`, ADR-0371 / ADR-0379); without the opt-in, a statement whose
`SEARCH` clause uses a combined source fails closed with the authored
preview error before anything of it lowers or plans:

```cypher
MATCH (n:Movie)
SEARCH n IN (
  COMBINE (
    VECTOR INDEX plot_embed FOR $queryVector LIMIT 10 WEIGHT 0.7,
    FULLTEXT INDEX plot_text FOR $queryText LIMIT 10 WEIGHT 0.3
  ) USING WRRF WITH CONSTANT 60
  LIMIT 5
) SCORE AS score
RETURN n.title, score;
```

Rules:

- the combined body needs **two or more** weighted sources (fewer is a syntax
  error); a source may itself be a nested `COMBINE`, with its own `WEIGHT`
- each source is a full index specification: `FOR`, optional `WITH ANALYZER` /
  `WHERE` / `SKIP`-`OFFSET`, and a mandatory `LIMIT`, exactly as at the top
  level; every source must index the same entity kind (node/relationship) as
  the `SEARCH` binding variable
- `WEIGHT <expr>` (default 1) and `WITH CONSTANT <expr>` (default 60) must
  evaluate to INTEGER NOT NULL or FLOAT NOT NULL, at least 0 and at most Java's
  `Integer.MAX_VALUE` (2147483647); neither may reference the search binding
  variable
- the fused score is the sum over the sources of `weight / (constant + rank + 1)`
  (0-based rank within each source's own ranked, limited result list); an
  entity missing from a source gets nothing from that source. Results are
  ordered by fused score descending, ties on entity id ascending
  (implementation-dependent tie-break), then the combined `LIMIT`
  keeps the n highest

## Writing clauses

### CREATE

Create nodes and relationships:

```cypher
CREATE (n:Person {name: 'Alice'});
CREATE (a)-[:KNOWS {since: 2020}]->(b);
CREATE (a:Person {name: 'Alice'})-[:KNOWS]->(b:Person {name: 'Bob'});
```

### MERGE

Match or create. Ensures a pattern exists:

```cypher
MERGE (p:Person {name: 'Alice'})
ON CREATE SET p.created = timestamp()
ON MATCH SET p.lastSeen = timestamp();
```

### SET

Update properties and labels:

```cypher
SET n.name = 'Alice'          -- set a property
SET n.age = 31, n.city = 'LA' -- set multiple
SET n:Employee                 -- add a label
SET n = {name: 'Alice'}        -- replace all properties
SET n += {age: 31}             -- merge properties
```

### REMOVE

Remove properties and labels:

```cypher
REMOVE n.age          -- remove property
REMOVE n:Employee     -- remove label
```

### DELETE

Delete nodes and relationships:

```cypher
DELETE n               -- delete a node (must have no relationships)
DETACH DELETE n        -- delete node and all its relationships
```

## Composing clauses

### RETURN

Project results:

```cypher
RETURN n.name, n.age
RETURN n.name AS name
RETURN DISTINCT n.city
RETURN *                 -- all variables
```

#### ORDER BY

```cypher
RETURN n.name ORDER BY n.age DESC
```

#### SKIP and LIMIT

```cypher
RETURN n.name SKIP 5 LIMIT 10
```

`SKIP` and `LIMIT` take a non-negative integer
([ADR-0175](../adr/0175-list-and-string-form-conversions.md)). A float
literal fails at parse time (`SKIP 1.0` → error
`InvalidArgumentType: SKIP requires an integer value`), and any float
value at runtime — `1.0`, NaN and ±Infinity included — fails with
`InvalidArgumentType: SKIP/LIMIT must be an integer`; there is no
truncation:

```cypher
UNWIND [1,2,3] AS x RETURN x SKIP head([1.0, 'x'])
-- error: type error: InvalidArgumentType: SKIP/LIMIT must be an integer
```

#### GROUP BY

Explicit grouping keys (CIP-236): the keys replace the inference from the
non-aggregating items; `GROUP BY ()` aggregates globally and `GROUP BY ALL`
takes every non-aggregating item:

```cypher
RETURN n.city AS city, count(*) AS cnt GROUP BY city
RETURN count(*) AS cnt GROUP BY ()
```

### WITH

Pipe results between query parts:

```cypher
MATCH (p:Person)
WITH p.city AS city, count(*) AS cnt
WHERE cnt > 5
RETURN city, cnt;
```

Supports `DISTINCT`, `GROUP BY` (CIP-236, between the items and the
order/page clauses), `ORDER BY`, `SKIP`, `LIMIT`, `WHERE`.

### UNWIND

Expand a list into rows:

```cypher
UNWIND [1, 2, 3] AS x
RETURN x;
```

A list generator bound through `WITH` streams the same way when every
read of the variable is an `UNWIND`: `WITH range(1, 50000000) AS xs
UNWIND xs AS i RETURN count(i)` never builds the list — the generator is
inlined into the `UNWIND` and answers under the default expression cap,
exactly like the direct form. The list is still built (and the cap still
applies) when the variable is read anywhere else (`RETURN xs`,
`size(xs)`), when the generator is volatile (`rand()` in its arguments)
or reads a row variable, or when the alias is rebound before the
`UNWIND`.

#### FOR

The GQL-compliant successor spelling of UNWIND, with the binding variable
*before* the expression (CIP-250):

```cypher
FOR x IN [1, 2, 3]
RETURN x;
```

Rules:

- valid wherever `UNWIND` is valid (after `MATCH`/`WITH`, inside `CALL`
  subqueries and `FOREACH` bodies, before `RETURN`); `UNWIND` is not
  deprecated — the two spellings coexist and produce identical results
- per input row: a list source produces one row per element, `null`
  produces no rows, and a non-list value is coerced to a singleton list
  (one row), exactly as `UNWIND` behaves
- the clause is normalized onto the existing `UNWIND` machinery: the
  query plan shows the same `Unwind` operator, and no new plan operator
  exists
- the binding variable follows the same scoping rules as the `UNWIND`
  alias (any keyword spelling works unquoted, ADR-0191)
- malformed shapes are parse errors: a missing `IN`, a missing binding
  variable, and the UNWIND-shaped `FOR <expr> AS <var>` (the variable must
  precede the expression)
- GQ11 (`WITH ORDINALITY`), GQ24 (`WITH OFFSET`) and GQ23 (binding table
  references) are out of scope, reserved for future CIPs

### UNION / UNION ALL

Combine results from multiple queries:

```cypher
MATCH (p:Person) RETURN p.name
UNION
MATCH (c:Company) RETURN c.name;
```

`UNION` removes duplicates. `UNION ALL` keeps all rows.

### FOREACH

Iterate over a list and apply update clauses:

```cypher
FOREACH (name IN ['Alice', 'Bob', 'Charlie'] |
  CREATE (:Person {name: name})
);
```

### LOAD CSV

Import CSV data:

```cypher
LOAD CSV WITH HEADERS FROM 'file.csv' AS row
CREATE (:Person {name: row.name});

LOAD CSV FROM 'file.csv' AS row
RETURN row;
```

Sources are local files under the directory `--load-csv-dir` allows. With the
CLI's `--load-csv-remote`, an `http://` or `https://` URL also works.

## Schema clauses

### CREATE INDEX

```cypher
CREATE INDEX idx_name FOR (n:Label) ON (n.property);
CREATE INDEX idx_name IF NOT EXISTS FOR (n:Label) ON (n.property);
CREATE VECTOR INDEX idx FOR (n:Label) ON (n.embedding)
  OPTIONS {indexConfig: {`vector.dimensions`: 384, `vector.similarity_function`: 'cosine'}};
CREATE VECTOR INDEX idx FOR (n:Label) ON (n.embedding) WITH [n.category];
CREATE FULLTEXT INDEX idx FOR (n:Label) ON EACH [n.title, n.body];
CREATE FULLTEXT INDEX en FOR (n:Label) ON EACH [n.title, n.body]
  OPTIONS {indexConfig: {`fulltext.analyzer`: 'english'}};
CREATE POINT INDEX idx FOR (n:Label) ON (n.location);
```

The `indexConfig` keys are dotted (`vector.dimensions`,
`vector.similarity_function`) and must be backticked — a map literal
takes name keys, so an unquoted dotted key (`{vector.dimensions: 384}`)
is a parse error. A relationship vector index targets the relationship
pattern form: `CREATE VECTOR INDEX idx FOR ()-[r:TYPE]-() ON
(r.embedding)`.

`WITH [...]` declares the additional properties a vector search may filter
on (see SEARCH). `CREATE FULLTEXT INDEX` indexes one or more string
properties for full-text search. The default analyzer (`standard-no-stop-words`)
does no stemming (`deploy` does not match `Deploying`); only three analyzers
differ from it — `english` (English stop words and Porter stemming),
`standard-folding` (Latin diacritic folding), and `cjk` (overlapping CJK
bigrams). `CALL db.index.fulltext.listAvailableAnalyzers()` lists all 45
Neo4j-admitted analyzer names with Neo4j's catalogue descriptions for
compatibility, but every other name (such as `latvian`, `german`, or
`swedish`) falls back to `standard-no-stop-words` with no stemming or
stop-word filtering. `SHOW INDEXES` reports the index's analyzer in its
`options` column (`options.indexConfig.\`fulltext.analyzer\``). The query
syntax and the analyzers' effects are under CALL procedures.

### DROP INDEX

```cypher
DROP INDEX idx_name;
DROP INDEX idx_name IF EXISTS;
```

### CREATE CONSTRAINT

```cypher
CREATE CONSTRAINT name FOR (n:Label) REQUIRE n.prop IS UNIQUE;
CREATE CONSTRAINT name FOR (n:Label) REQUIRE n.prop IS NOT NULL;
CREATE CONSTRAINT name FOR (n:Label) REQUIRE (n.a, n.b) IS NODE KEY;
```

### DROP CONSTRAINT

```cypher
DROP CONSTRAINT name;
DROP CONSTRAINT name IF EXISTS;
```

## Query prefixes

### EXPLAIN

Show the query execution plan without running the query. Nothing is
executed — writes, procedures, and `LOAD CSV` are only planned. The result
is the plan tree as an operator table (`Operator`, `Id`, `Details`) under a
`Query:` / `Plan:` header, and the machine modes carry the structured plan
(`relate.plan/v1`); see [EXPLAIN and PROFILE output](../api/cli/spec.md#explain-and-profile-output-adr-0344adr-0345):

```cypher
EXPLAIN MATCH (n) RETURN n;
```

```text
Query: MATCH (n) RETURN n
Plan:
+------------------+----+-------------------------------+
| Operator         | Id | Details                       |
+------------------+----+-------------------------------+
| + ProduceResults | 0  | 1 item(s)                     |
+------------------+----+-------------------------------+
| | + AllNodesScan | 1  | (n), strategy: MorselPipeline |
+------------------+----+-------------------------------+
```

### PROFILE

Execute the query and show profiling statistics. The query's own rows
print first, then the same operator table with measured columns (`Rows`,
`Time (ms)`, `Total (ms)`, `Db Hits`, `Memory (Bytes)`,
`Expression Built (Bytes)`); there are no extra columns on the query's
rows:

```cypher
PROFILE UNWIND [1, 2] AS x RETURN x;
```

```text
+---+
| x |
+---+
| 1 |
| 2 |
+---+
Query: UNWIND [1,2] AS x RETURN x
Plan:
+------------------+----+-----------+------+-----------+------------+---------+----------------+--------------------------+
| Operator         | Id | Details   | Rows | Time (ms) | Total (ms) | Db Hits | Memory (Bytes) | Expression Built (Bytes) |
+------------------+----+-----------+------+-----------+------------+---------+----------------+--------------------------+
| + ProduceResults | 0  | 1 item(s) | 2    | 0.029     | 0.040      | 0       | 50             | 120                      |
+------------------+----+-----------+------+-----------+------------+---------+----------------+--------------------------+
| | + Unwind       | 1  | AS x      | 2    | 0.011     | 0.011      | 0       | 25             | 0                        |
+------------------+----+-----------+------+-----------+------------+---------+----------------+--------------------------+
```

A write-only statement such as `PROFILE CREATE (:Person {name: 'Alice'})`
returns no rows, so only the plan table prints.

## Expressions

### Literals

| Type | Examples |
|------|----------|
| Integer | `42`, `-7`, `0` |
| Float | `3.14`, `-0.5` |
| String | `'hello'`, `"world"` |
| Boolean | `true`, `false` |
| Null | `null` |
| List | `[1, 2, 3]` |
| Map | `{name: 'Alice', age: 30}` |

Interpolated string literals (CIP-261) embed `{expressions}` inline;
`\{`/`\}` escape literal braces, and a null embed makes the whole string
null:

```cypher
RETURN s'Hello {name}!';          -- with name = 'World': 'Hello World!'
```

A `\uXXXX` escape names one UTF-16 code unit. A high surrogate escape
immediately followed by a low one is the single supplementary code point
(`'\uD83D\uDE00'` is one character); a surrogate escape with no partner is
one U+FFFD replacement character, as in Neo4j
([ADR-0865](../adr/0865-lone-surrogate-escape-in-string-literals.md)), so
`size('\uD83D')` is `1`.

### Arithmetic

`+`, `-`, `*`, `/`, `%`

The `+` operator also concatenates strings and lists.

Integer `+`, `-`, `*` and unary minus raise `integer out of range` on
overflow, as do `/ 0` and `% 0`. Two cases at the INTEGER limits follow
Neo4j's plain Java operators instead and do **not** raise
([ADR-0175](../adr/0175-list-and-string-form-conversions.md)):
`(-9223372036854775807 - 1) / -1` wraps to `-9223372036854775808` and
`(-9223372036854775807 - 1) % -1` is `0` — a deliberate replication of a
Neo4j quirk (a silent, mathematically wrong wrap) for cross-engine
portability. Float division and modulo keep IEEE semantics (`1.0 / 0` →
Infinity, `1.0 % 0.0` → NaN).

### CASE expressions

```cypher
-- Simple form
CASE n.type
  WHEN 'A' THEN 'Alpha'
  WHEN 'B' THEN 'Beta'
  ELSE 'Unknown'
END

-- Generic form
CASE
  WHEN n.age < 18 THEN 'minor'
  WHEN n.age >= 65 THEN 'senior'
  ELSE 'adult'
END
```

### CALL subqueries

Execute a subquery for each input row:

```cypher
MATCH (p:Person)
CALL {
  WITH p
  MATCH (p)-[:KNOWS]->(friend)
  RETURN count(friend) AS friendCount
}
RETURN p.name, friendCount;
```

### CALL procedures

Call built-in procedures:

```cypher
CALL db.index.vector.queryNodes('embedding_idx', 10, $queryVector)
YIELD node, score
RETURN node.title, score;
```

`db.index.fulltext.queryNodes(indexName, query [, options])` and
`db.index.fulltext.queryRelationships(indexName, query [, options])` query
a FULLTEXT index, yielding `(node, score)` or `(relationship, score)`
respectively.
`queryNodes` matches the labels of a node index, `queryRelationships` the
types of a relationship index; both take the index name and the query
string in the Lucene-style query syntax below. The optional third
argument is the options map: `{skip: N, limit: M}` pages the ranked hits
(the whole ranking without it), `{}` is the whole ranking, and
`analyzer` names the query-side analyzer exactly as
`SEARCH ... WITH ANALYZER` does (an unknown name is rejected with the
analyzer reader's own error; null is no override). Any other key is
rejected with an argument error. The `SEARCH` clause
(see SEARCH) is the current-search replacement and takes the same syntax.

To inspect **one node's BM25 score**, pass the node itself to the read-only
`db.index.fulltext.explainNode(indexName :: STRING, query :: STRING, node :: NODE)`
procedure. For example, run these statements in an empty database:

```cypher
CREATE (:Doc {title:'relate', body:'query'}), (:Doc {title:'query', body:'relate'});
CREATE FULLTEXT INDEX ft FOR (n:Doc) ON EACH [n.title, n.body];
MATCH (n:Doc {title:'relate'})
CALL db.index.fulltext.explainNode('ft', 'title:relate^2 OR body:relate', n)
YIELD clause, field, term, tf, df, boost, fieldScore, contribution, score
RETURN clause, field, term, tf, df, boost, fieldScore, contribution, score;
```

The title matches clause 1. Its field score is about 0.315067 and its
boost of 2 gives a total of about 0.630134. Selecting the other node
instead shows clause 2 on the body with boost 1.

Each matching clause and field produces one row, in analyzed clause order
then index property order. The columns are:

| Column | Type | Meaning |
| --- | --- | --- |
| `clause` | INTEGER | One-based analyzed clause number, counting misses and repeated terms separately |
| `field`, `term` | STRING | Indexed property and analyzed term |
| `tf`, `df` | INTEGER | Occurrences in this field of the node, and number of indexed nodes carrying the term in this field |
| `boost` | FLOAT | Clause multiplier (default 1) |
| `fieldScore`, `contribution` | FLOAT | Unboosted BM25 addend and that addend times the boost |
| `score` | FLOAT | Total for this node, repeated on each row. Ranking adds fields before applying each boost, so summing contributions can differ by rounding |

The procedure is specified by [ADR-0949](../adr/0949-fulltext-explain-node-procedure.md)
and is additive (no existing surface changes). The diagnostic uses the index analyzer. It accepts exact terms, implicit
or explicit OR, field qualifiers and term boosts. After analysis, groups,
required or prohibited clauses, multi-term phrases, fuzzy terms and
wildcards raise an argument error. A null query or node, a node outside
the current index population, or no matching terms gives no rows.
Use a node FULLTEXT index; a relationship index or a numeric node ID is
an error. The score is for this source alone, before other filters or
ranking windows. A cold call can build the whole index corpus.

To show **which words matched** in one node's text, pass the node to the
read-only
`db.index.fulltext.snippetNode(indexName :: STRING, query :: STRING, node :: NODE [, options :: MAP])`
procedure. It re-analyzes the node's stored text with the index analyzer, so
a stemmed or folded match marks the word as written. For example, in an empty
database:

```cypher
CREATE (:Doc {title:'Refunds', body:'The refunds were issued after a long review of the order and its refunding rules'});
CREATE FULLTEXT INDEX ft FOR (n:Doc) ON EACH [n.title, n.body]
  OPTIONS {indexConfig: {`fulltext.analyzer`: 'english'}};
MATCH (n:Doc)
CALL db.index.fulltext.snippetNode('ft', 'refund', n, {fragmentSize: 40, maxFragments: 2})
YIELD field, snippet, spans
RETURN field, snippet, spans;
```

The `title` row is `<mark>Refunds</mark>`. The `body` row is
`The <mark>refunds</mark> were issued after a long rev… …r and its <mark>refunding</mark> rules`
(two 40-character fragments), and its `spans` are the byte ranges of the two
marked words in `n.body`. The columns, one row per matching text in index
property order:

| Column | Type | Meaning |
| --- | --- | --- |
| `field` | STRING | Indexed property. A string-list property gives one row per matching element, in list order |
| `snippet` | STRING | Fragments of the text, HTML-escaped, with each matched run wrapped in the markers; a cut edge is `…` and fragments are joined by one space |
| `spans` | LIST<LIST<INTEGER>> | `[start, end)` UTF-8 byte ranges, in the stored text (the element's text for a list), of the matched runs in the fragments shown |

The optional `options` map takes `fragmentSize` (characters per fragment,
default 150), `maxFragments` (default 3), `preTag` and `postTag` (default
`<mark>` and `</mark>`, empty allowed) and `analyzer` (the query-side
analyzer, as for `queryNodes`). Any other key or a bad value is an argument
error. The output is bounded by `maxFragments` times `fragmentSize`
characters per text, however long the text is, and only the markers are
markup. A run crossing the end of its fragment is cut there; fragment edges
fall on characters, not grapheme clusters.

Every boolean shape is accepted (groups, `AND`, `+`, field qualifiers,
boosts) and marks the exact terms of the clauses that may match; a
prohibited clause (`NOT`, `-`, `!`) marks nothing. Phrases, fuzzy terms and
wildcards are an argument error, raised before the node is looked up. The
procedure marks text; it does not decide whether the node is a hit, so run it
after `SEARCH` or `queryNodes` for the hits. A null query or node, a node
outside the index population, or no matching terms gives no rows. Use a node
FULLTEXT index; a relationship index is an error. The procedure is specified
by [ADR-0955](../adr/0955-fulltext-snippet-node-procedure.md) and is
additive; no existing surface changes.

Fulltext query syntax (shared by `SEARCH ... FULLTEXT INDEX` and the
procedures):

| Form | Meaning |
| --- | --- |
| `a b` / `a OR b` | either term (implicit OR; `||` is an alias for `OR`) |
| `a AND b`, `NOT a` | both terms / exclusion (uppercase operators only; `&&` is an alias for `AND`) |
| `+a`, `-a`, `!a` | Lucene clause modifiers: `+` requires the clause (`Must`), `-` and `!` prohibit it (`MustNot`). Apply to terms, phrases, wildcards, fuzzy terms, `field:term`, and groups (`+(a OR b)`, `-(a OR b)`, `!(a OR b)`, `+title:"alpha beta"`). Internal `-` and `+` inside words (`GPT-4`, `foo-bar`, `C++`) remain part of the term. When a group has any required clause, `Should` clauses act as optional score boosters without filtering; a query or group with only prohibited clauses matches nothing |
| `(a OR b) AND c` | grouping parentheses: nested boolean sub-queries (up to 64 levels deep, 1024 clauses/groups total) with optional group boost (`(a OR b)^2`). A non-matching group contributes zero score |
| `field:(a OR b)` | field group: applies `field:` as the default property for unqualified clauses inside the group (`title:(alpha OR "beta gamma")^2`); inner `other:term`, `other:(...)`, `*:term`, or `*:(...)` overrides it for that subtree |
| `"alpha beta"` | exact phrase: matches the analyzed tokens in order at their exact relative positions within one indexed field (never across different properties or distinct elements of a string-list property). Under the `english` analyzer, dropped stop words leave position gaps (`"cat in the hat"` does not match `"cat hat"`). Composes with `property:` prefixes, `+`/`-`/`!` modifiers, grouping, `^B` boosts, and boolean operators (`+title:"alpha beta"^2 -body:"gamma delta"`) |
| `property:term` | restrict the term or phrase to one indexed property (`title:alpha`, `title:"alpha beta"`) |
| `term~`, `term~N` | fuzzy: every indexed term within N edits (N = 0, 1 or 2; bare `~` is 2; larger integers clamp to 2; `~x` with 0 <= x < 1 is a minimum similarity, `floor((1-x) * length)` edits; `~1.5` is an error). Insert, delete, substitute and an adjacent transposition each cost one edit. Up to 50 terms per field, closest then most frequent; a closer match scores higher |
| `term*`, `te?m`, `*term` | wildcard: `*` is any run of characters (including none), `?` exactly one; a leading wildcard is allowed. The term is lowercased (and ASCII-folded under a folding analyzer), never stemmed, and matches whole indexed terms; `?` counts one character of the folded token (`stra?e` does not match `strasse`). A matching field scores a constant 1.0 (times any boost) however many terms match; there is no expansion cap. `*` (also `field:*`, `*:*`) matches every entity with a token in the field; a `~N` suffix on a wildcard is ignored. `\*` and `\?` are literal characters, and inside quotes `*` and `?` are plain text |
| `term^B` | multiply the clause's (or group's) score by B (a non-negative number); matching is unchanged |
| `field:term~N^B` | the forms combine |

Escaping query-syntax characters: backslash (`\`) escapes any syntax character
(`+`, `-`, `!`, `(`, `)`, `{`, `}`, `[`, `]`, `^`, `"`, `~`, `*`, `?`, `:`,
`\`, `/`) or whitespace, and `"..."` quotes treat every character inside as
literal text (use `\"` for a literal quote and `\\` for a literal backslash
inside quotes). Wrapping natural-language input in quotes matches it as an
exact phrase (`"GPT-4: overview"`, `"what is (attention)?"`); escaping
individual syntax characters keeps ordinary term/OR matching (`GPT-4\:
overview`, `what is \(attention\)\?`, `a\ b`). Note that unescaped `?` and `*`
are wildcards, so escape them (`\?`, `\*`) or quote the term when passing raw
user text.

A FULLTEXT index's configured `fulltext.analyzer` analyzes its stored tokens
and — without `WITH ANALYZER` — its query terms: `standard-folding` folds Latin
diacritics and ligatures (`é` to `e`, `ß` to `ss`, `æ` to `ae`) in both, so
`eifrem` finds `Eifrém` (Greek and Cyrillic are not folded), and `english`
drops English stop words and Porter-stems both, so `refunds` finds `refund`
and `charge` finds `charged` while `the` matches nothing; `cjk` emits
overlapping bigrams over Han, Hiragana and Katakana runs, so `中文` finds
`中文搜索引擎` (a one-character run yields no bigram and is not searchable
under `cjk`); every other admitted name (including language names such as
`latvian`, `german`, or `swedish`) falls back to the plain tokenizer (no
stemming, no stop-word filtering — the default analyzer is
`standard-no-stop-words`). `CALL db.index.fulltext.listAvailableAnalyzers()`
lists all 45 admitted names with Neo4j's catalogue descriptions for
compatibility, while its `stopwords` column reflects what Relate actually
applies (33 English stop words for `english`, empty for every other name). The
tokenizer itself
splits the scripts written without spaces between words the way UAX #29
has it — one term per Han ideograph and per Hiragana character, a whole
Katakana run as one term — so `搜索` finds `中文搜索引擎` under the default
analyzer too (ADR-0672). Wildcard terms are folded too on a folding index, so `Müll*`,
`mull*` and `MÜLL*` all find `Müller` (a deliberate deviation from Neo4j, which
leaves wildcards unfolded; ADR-0583); wildcard and fuzzy terms are never
stemmed. Fuzzy terms are lowercased only, as in
Neo4j: `eifrém~0` misses on a folding index. `WITH ANALYZER` changes the query
side only; `WITH ANALYZER null` is no override.

A malformed suffix (`term^x`, `term^`, `term^-1`, `term~1.5`, `(a OR b)~1`, a suffix with no term) is a
syntax error rather than a stray term. So is every Lucene construct this
query syntax does not implement — ranges (`[a TO b]`, `{a TO b}`),
regular expressions (`/re/`, also after a field prefix), phrase slop
(`"alpha beta"~2`), empty or unbalanced grouping parentheses (`()`, `(a`, `a)`),
groups nested deeper than 64 levels, doubled or misplaced modifiers (`++a`,
`--a`, `a +`, `title:+a`), a stray or repeated `:` (`:alpha`, `title:`, `a:b:c`),
an operator with no term on both sides (`a AND`, `AND a`, `a OR OR b`), and an
empty query. Every syntax error names the offending character in backticks
(for example ``unexpected `[` ``, ``a `:` field prefix needs a term after it``)
and points to the `\` escape or quoting path where applicable. Quotes make a
single analyzed token literal (`"tok1*"` is the term `tok1`, also after a field
prefix as in `title:"alpha"`, and `"AND"`, `"+alpha"`, `"/re/"` are ordinary
terms), and when the analyzer produces two or more tokens inside quotes, they
are matched as an exact phrase.
Grouping, modifier, phrase, fuzzy, and boost behaviour follows Lucene's classic
query parser and is calibrated against Neo4j 2026.09-enterprise (ADR-0578,
ADR-0583, ADR-0672, ADR-0805, ADR-0927).

```cypher
CREATE FULLTEXT INDEX relNotes FOR ()-[r:RELATED_TO]-() ON EACH [r.note];
CALL db.index.fulltext.queryRelationships('relNotes', 'lamp')
YIELD relationship, score
RETURN relationship.note, score;
```

The `db.ontology.*` procedures (ADR-0121, ADR-0226, ADR-0227, ADR-0364)
manage the store's single ontology document, their contracts revised
(ADR-0667 — see the
[ontology procedures reference](ontology-procedures.md)). They
require `RELATE_PREVIEW=ontology` (ADR-0378; ADR-0371's opt-in): with it
off, every call fails with `SemanticError: preview feature 'ontology' is not
enabled: set RELATE_PREVIEW=ontology` and `SHOW PROCEDURES` omits them;
the stored document and the store's open/replay path are unaffected. The
procedures act on the session or `USE`-target database, which must be `neo4j`:

```cypher
CALL db.ontology.set($ontology);        -- validate + store a JSON or YAML document (a null or empty argument clears)
CALL db.ontology.get() YIELD ontology;  -- the stored document, 'yaml' by default, 'json' on request, null when unset
CALL db.ontology.apply() YIELD ontology, constraintsCreated, constraintsDropped, skipped;
                                        -- set the current graph type from the stored ontology and report the delta
CALL db.ontology.drop();                -- remove the stored ontology (succeeds when unset)
```

`set` accepts the published Ontology Graph Spec 1.1.0 document shape
(ADR-0364, raised by ADR-0487): `version` is a string, property existence
is `must_exist`, and `constraints` is an id-keyed map with `type: EXISTS |
KEY | UNIQUE | PROPERTY_TYPE`. A pre-bump document (including the 1.0.0
main dialect) fails at `set`; there is no dual gate or migration.
The stored document is reachable only through the procedures: the opt-in
adds no database, and `SHOW DATABASES` lists the two CE rows with it set
as without it (ADR-0830). See the
[ontology procedures reference](ontology-procedures.md) for the preview
gate, the accepted document shape, the storage behavior and runnable
examples.

`db.schema.nodeTypeProperties()` infers the property schema of the stored node
categories by scanning the data (ADR-0112). `nodeType` is the full sorted label
set (`:A:B`), `propertyTypes` are `valueType()` names, and `mandatory` is true
when the key is present on every node of the category. A category with no
properties yields one row with `propertyName: null` and `propertyTypes: []`.
Syntax: `CALL db.schema.nodeTypeProperties() YIELD ... RETURN ...`.

| Name | Type |
|------|------|
| `nodeType` | `STRING` |
| `nodeLabels` | `LIST<STRING>` |
| `propertyName` | `STRING` |
| `propertyTypes` | `LIST<STRING>` |
| `mandatory` | `BOOLEAN` |

```cypher
CREATE (:Person {name: 'Alice', age: 30});
CALL db.schema.nodeTypeProperties()
YIELD nodeType, nodeLabels, propertyName, propertyTypes, mandatory
RETURN nodeType, propertyName, propertyTypes, mandatory;
```

`db.schema.relTypeProperties()` is the same inference for stored relationship
categories. `relType` is the single type rendered as `[:TYPE]`, and the
property-less row rule is the same.

| Name | Type |
|------|------|
| `relType` | `STRING` |
| `propertyName` | `STRING` |
| `propertyTypes` | `LIST<STRING>` |
| `mandatory` | `BOOLEAN` |

```cypher
CREATE (:Person {name: 'Alice'})-[:KNOWS {since: 2020}]->(:Person {name: 'Bob'});
CALL db.schema.relTypeProperties()
YIELD relType, propertyName, propertyTypes, mandatory
RETURN relType, propertyName, propertyTypes, mandatory;
```

`db.schema.visualization()` renders the inferred schema as a graph (LABS-150):
one row whose `nodes` list holds one virtual node per stored label (Neo4j's
`{name, indexes, constraints}` property shape) and whose `relationships` list
holds one virtual relationship per distinct `(startLabel, relType, endLabel)`
triple, with multi-label endpoints expanded over every label combination.
Each virtual node's `indexes` is a sorted list of property names, one per
non-constraint-backing catalog index on that label (a uniqueness or key
constraint's backing index is excluded: Neo4j lists it only as `ownedIndex`
on the constraint string, a field relate omits), and its `constraints`
is a name-sorted list of
`Constraint( name='<name>', type='<TYPE>', schema=(:<Label> {<props>}) )`
strings, one per node constraint on that label, with `<TYPE>` in Neo4j's
space style (`'NODE PROPERTY UNIQUENESS'`, `'NODE KEY'`,
`'NODE PROPERTY EXISTENCE'`, `'NODE PROPERTY TYPE'`,
`'NODE LABEL EXISTENCE'`). Relate has no schema-rule ids, so the strings
carry no `id`/`ownedIndex` fields, and relationship constraints appear on no
virtual node. Virtual entities carry negative ids and resolve through
`startNode()`/`endNode()`; each virtual relationship carries one property,
`name`, a `STRING` equal to its relationship type (Neo4j's shape; ADR-0187),
and the empty graph yields zero rows.

| Name | Type |
|------|------|
| `nodes` | `LIST<NODE>` |
| `relationships` | `LIST<RELATIONSHIP>` |

The optional `options` argument is a `BOOLEAN` (Cypher 25): the omitted
argument and `true` (and the legacy options `MAP`, whose contents are
ignored) report the synthesized ("ghost") relationship combinations of a
type; `false` reports only the label combinations that exist in the data;
`null` selects nothing (zero rows); any other type is an
`InvalidArgumentType` error.

```cypher
CREATE (:Person {name: 'Alice'})-[:KNOWS {since: 2020}]->(:Person {name: 'Bob'});
CALL db.schema.visualization()
YIELD nodes, relationships
RETURN nodes, relationships;
```

```cypher
-- only relationships that exist in the data
CALL db.schema.visualization(false)
YIELD relationships
RETURN size(relationships) AS relationshipCount;
```

These procedures report no counts; use plain Cypher
(`MATCH (n:Label) RETURN count(n)`) for aggregates.

`apoc.meta.schema()` (ADR-0846) answers the APOC meta-schema map Neo4j's
MCP server (`mcp-neo4j-cypher`) reads for `get_neo4j_schema`: one row
whose `value` is a map keyed by label and relationship type. A label entry
carries `type: "node"`, an exact `count`, an empty `labels` list,
`properties` (per key: `type` as a bare `valueType()` name — `LIST<…>`
collapses to `"LIST"` with `array: true` — plus `existence`, `indexed`
and `unique` read from the catalog's constraints and indexes), and a
`relationships` block keyed by relationship type with the exact
per-direction `count`, the `direction` from the label's perspective, the
other end's `labels`, and the type's `properties` repeated. A
relationship-type entry carries `type: "relationship"`, `count` and
`properties` (no `unique` flag). The optional `config` map (`{sample:
1000}`, …) is accepted and ignored — unlike upstream's sampling, every
count is exact.

| Name | Type |
|------|------|
| `value` | `MAP` |

```cypher
CREATE (:Person {name: 'Alice'})-[:KNOWS {since: 2020}]->(:Person {name: 'Bob'});
CALL apoc.meta.schema({sample: 1000}) YIELD value RETURN value;
```

`db.stats.retrieve('GRAPH COUNTS')` (ADR-0497, ADR-0696) returns one row of
`section` (the argument echoed back) and `data`, a map with five lists:
`constraints` and `indexes` (one entry per named constraint or index, the
rows `SHOW CONSTRAINTS` and `SHOW INDEXES` render), `keyStatistics`, the
per-key value statistics the engine has built, and `nodes` and
`relationships`, the live entity counts the engine maintains. Any other
section name is an `InvalidArgumentValue` error, and a `null` section is
rejected the same way.

`nodes` and `relationships` carry the exact live counts the counting
operator itself answers from — read in one consistent snapshot, never a
scan. Each list leads with a total entry carrying only `count` (the exact
whole-population count, label-less nodes and every type included), then one
entry per label (`{label, count}`) or relationship type
(`{relationshipType, count}`) carrying live entities, ordered by name. A
multi-labeled node counts once per label entry, so the per-label counts may
sum above the total entry. A label or type with no live entity has no
entry. The counts describe the last committed state; a concurrent commit
that stays in flight for the whole read window fails the call with an
execution error instead of reporting torn numbers — issuing the call again
after the commit lands is the caller's choice, not a driver-managed retry.

```cypher
CREATE (:Person {name: 'Alice'})-[:KNOWS {since: 2020}]->(:Person {name: 'Bob'});
CALL db.stats.retrieve('GRAPH COUNTS')
YIELD data
RETURN data.nodes AS nodeCounts, data.relationships AS relCounts;
-- nodeCounts: [{count: 2}, {label: 'Person', count: 2}]
-- relCounts: [{count: 1}, {relationshipType: 'KNOWS', count: 1}]
```

`keyStatistics` lists one entry per `(label, property)` whose statistics are
**currently built**, ordered by label then property. The engine builds a
label's statistics lazily, on the first planning consult of one of its keys
(one scan of the label covers all of its keys), and serves the build after a
later statement completes; a write burst past a threshold ages them out. So
a label nothing has consulted is absent, and **reading the counts never
builds or requests a build**: the list is the built set as of the statement.
Only value types worth an estimate are measured: integers, booleans, floats
(not NaN), temporal values, points, node and relationship references and
strings up to 64 bytes; a key whose values are mostly long strings, lists or
vectors has no entry. Each entry is a map:

| Key | Type | Meaning |
|-----|------|---------|
| `label`, `property` | `STRING` | the decoded names |
| `provenance` | `STRING` | `sketched` (an estimate); `upperBound` and `exact` are reserved for answers read off an index or a built equality pair |
| `count` | `INTEGER` | values measured |
| `declined` | `INTEGER` | values of the key the type gate skipped |
| `distinct` | `INTEGER` | estimated number of distinct values (a sketch, about 3% error), never above `count` |
| `min`, `max` | value or `null` | smallest and largest value, for a key whose values are numbers, booleans or one temporal kind; `null` otherwise (strings, mixed kinds) |
| `sum`, `mean` | `INTEGER`/`FLOAT` or `null` | for numeric keys; `null` for other keys, and `mean` is `null` when the sum is not finite |
| `heavy` | `LIST<MAP>` | the values clearly frequent (roughly above a tenth of the rows), each `{value, count}`; the `count` is an upper bound, and a key with no dominant value lists none |

```cypher
CREATE (:City {country: 'DE', pop: 3600000}), (:City {country: 'DE', pop: 1800000});
-- statistics are built after a planning consult, so the first statements
-- over a label list nothing; then:
CALL db.stats.retrieve('GRAPH COUNTS')
YIELD data
RETURN data.keyStatistics AS keyStatistics;
```

The statistics are best effort (a bounded budget keeps the structured keys
first when a graph has very many) and are recomputed, not persisted: they
are empty after a restart until a consult asks again. The procedure is the
same row of `SHOW PROCEDURES`; only its payload grew. These behaviours are
pinned by the executor tests in `graph_counts/key_statistics_tests.rs` and the
`Connection` tests in `tests/key_statistics_counts.rs`.

#### Transaction metadata: `tx.setMetaData` and `tx.getMetaData`

`CALL tx.setMetaData(map)` attaches a map to the current transaction and
`CALL tx.getMetaData()` reads it back. The map is per-transaction state:

- A statement outside an explicit transaction is its own transaction, so the
  map set by one statement is visible to the rest of that statement and gone
  afterwards.
- Inside an explicit transaction (`.begin` … `.commit`/`.rollback` in the
  shell, or a client's `begin()`) the map stays for every later statement of the
  transaction; `COMMIT` or `ROLLBACK` ends it, and the next transaction
  starts with the empty map.
- `tx.setMetaData` **replaces** the map, it does not merge: `{b: 2}` after
  `{a: 1}` leaves `{b: 2}`; `{}` clears it. Nested values (lists, maps,
  `null` entries) round-trip unchanged.
- With nothing set, `tx.getMetaData()` returns the empty map `{}`.
- A non-map argument is the type error `InvalidArgumentType`; `null` is
  `InvalidArgumentValue: tx.setMetaData expects a MAP, got NULL`.

```cypher
-- inside one explicit transaction (`.begin` in the shell, `begin()` in a client)
CALL tx.setMetaData({job: 'nightly-import', batch: 7});
CALL tx.getMetaData() YIELD metadata RETURN metadata;   -- {job: "nightly-import", batch: 7}
CALL tx.setMetaData({job: 'cleanup'});
CALL tx.getMetaData() YIELD metadata RETURN metadata;   -- {job: "cleanup"}
-- after `.commit`, in the next transaction:
CALL tx.getMetaData() YIELD metadata RETURN metadata;   -- {}
```

Limits of this support: `SHOW TRANSACTIONS` does not report the map, there is
no query log to insert it into, and the Bolt `tx_metadata` extra a driver can
send is not read — the map is only ever what a `tx.setMetaData` call put
there. Neo4j's default map also carries the driver's own entries (`app`,
`type`); Relate's default is the empty map.

### EXISTS subquery

Test if a pattern exists as a boolean expression:

```cypher
MATCH (p:Person)
WHERE EXISTS {
  MATCH (p)-[:KNOWS]->(:Person {name: 'Alice'})
}
RETURN p.name;
```

### List comprehensions

Filter and transform lists:

```cypher
RETURN [x IN range(1, 10) WHERE x % 2 = 0 | x * x] AS squares;
-- Returns [4, 16, 36, 64, 100]
```

There is no expression-local binding form (`LET` is a clause). A singleton
comprehension such as `head([x IN [e] | f(x)])` works as one, but costs about
2x the direct form in a hot loop (it builds a list and a scope per evaluation),
so repeat the sub-expression where it is cheap.

### Map comprehensions and map addition

Map comprehensions (CIP-272) project a list or map into a map --
`{item IN list | keyExpr : valueExpr}` and `{k : v IN map | keyExpr : valueExpr}`:

```cypher
RETURN {i IN [1, 2] | 'k' + toString(i): i};   -- {k1: 1, k2: 2}
RETURN {k : v IN {a: 1, b: 2} | k: v * 10};    -- {a: 10, b: 20}
```

The `+` operator on maps (CIP-273) merges them with last-write-wins on
duplicate keys: `RETURN {a: 1} + {a: 2, b: 3}` → `{a: 2, b: 3}`.

### reduce

Reduce a list to a single value:

```cypher
RETURN reduce(total = 0, x IN [1, 2, 3, 4] | total + x) AS sum;
-- Returns 10
```

### shortestPath / allShortestPaths

Find shortest paths between nodes:

```cypher
MATCH (a:Person {name: 'Alice'}), (b:Person {name: 'Dave'})
RETURN shortestPath((a)-[*..10]->(b)) AS path;

MATCH (a:Person {name: 'Alice'}), (b:Person {name: 'Dave'})
RETURN allShortestPaths((a)-[*..10]->(b)) AS paths;
```

As a `MATCH` pattern, `shortestPath` returns one row for each connected
(start, end) pair and `allShortestPaths` one row per shortest path; a
pair with no path gives no row. In the expression form above, each
input row gets one value (`null` when unreachable). A classic (non-shortest)
`MATCH` walk has no hop cap on an unbounded `[*]` (on a 40-node chain it
reaches 39 hops), and the `MATCH p = shortestPath(...)` route explores
without a hop cap too (both bounded by the relationship count). Only the
expression form stops at 32 hops.

```cypher
MATCH (a:Person {name: 'Alice'}), (b:Person {name: 'Dave'})
MATCH p = shortestPath((a)-[:KNOWS*]-(b))
RETURN p, length(p) AS hops;
```

`shortestPath()` and `allShortestPaths()` reject a start and end node that
resolve to the same node (`ShortestPathCommonEndNodes`, 51N23) unless the
lower bound is 0, where the zero-length path answers the pair. A `WHERE`
conjunct that reads only the two endpoints is applied to that pair first,
as Neo4j does, so an open end can exclude its own start: the one-pass
all-pairs form below runs one search per `Person` and skips the pairs
`n <> p` drops. A pair no endpoint conjunct drops (no `WHERE`, a predicate
that reads the path, an `OR` the pair satisfies) still raises.

```cypher
MATCH path = shortestPath((p:Person)-[*1..3]-(n))
WHERE n <> p
RETURN count(*) AS pairs, sum(length(path)) AS hops;
```

A relationship predicate inside the pattern — `-[r:KNOWS WHERE r.since < $year]->`,
or a property map like `[:KNOWS {level: 2}]` — is applied to each relationship
during the search itself, so the shortest route is picked over the
relationships that satisfy it. The same holds for a `WHERE` conjunct of the
`shortestPath()`/`allShortestPaths()` spellings that asks a universal question
over the path's relationships (`none(...)`/`all(...)` over `relationships(p)`).
The keyword selectors (`ALL SHORTEST`, `ANY SHORTEST`, `SHORTEST k`) select
the shortest paths first and apply a clause-level `WHERE` to the selected
paths afterwards, as GQL does: a `WHERE` that drops every selected path
leaves no row rather than promoting a longer route — an empty result, not an
error. A conjunct the search cannot decide per relationship (an existential
`any(...)`, a fold over `nodes(p)`, a `length(p)` bound) is likewise answered
per completed path.

### Parameters

Use `$name` to reference query parameters:

```cypher
MATCH (p:Person {name: $name}) RETURN p.age;
```

## Neo4j / GQL extensions

The following are implemented beyond standard openCypher, matching Neo4j's Cypher 25 / GQL-aligned behavior. Where Relate is an embedded single-process engine, some server-oriented commands are adapted (see notes).

### Label expressions

Labels and relationship types accept GQL boolean expressions — `&` (and), `|` (or), `!` (not), `%` (wildcard), and parentheses. The `IS` keyword is an alternative to the leading colon.

```cypher
MATCH (n:Person&Employee)         RETURN n;   -- has both labels
MATCH (n:Admin|Moderator)         RETURN n;   -- either label
MATCH (n:Person&!Bot)             RETURN n;   -- Person but not Bot
MATCH (n IS Person)               RETURN n;   -- IS form
RETURN labelExpression;
MATCH ()-[r:FOLLOWS|BLOCKS]->()   RETURN r;   -- relationship type expression
```

The `LABELED` predicate tests labels in expression position:

```cypher
MATCH (n) WHERE n IS LABELED Person&Employee RETURN n;
```

Keywords also work unquoted as label and relationship-type names, as in Neo4j (ADR-0169): in patterns, label expressions, `IS`, `n:Label` predicates, and `SET`/`REMOVE`. `:Order` and `` :`Order` `` name the same label. A keyword directly after `:`, `IS`, `|`, `&` or `!` is always read as a label or type name, even when it starts the next line (`WHERE n:` followed by `OPTIONAL MATCH …` makes `OPTIONAL` the label), so when label text is spliced into a query, pass it through [dynamic labels](#dynamic-labels-types-and-properties) `$(...)` instead.

```cypher
CREATE (:Order {id: 1})-[:ORDER]->(:Product {name: 'Chai'});
MATCH (o:Order)-[:ORDER]->(x) RETURN o.id, x.name;
MATCH (n) WHERE n IS Order SET n:Where RETURN labels(n);
MATCH (n:Product|Order) RETURN count(n);
```

Beyond labels and types, keywords are accepted unquoted as symbolic names
in four position groups, as in Neo4j
([ADR-0191](../adr/0191-keywords-as-symbolic-names.md)): aliases after
`AS`/`YIELD`, variable references, binding variables (node, relationship and
path patterns, `FOREACH`, comprehensions, quantifiers, `reduce`, and the
`CALL` import list) and map keys (map literals, map projections and pattern
property maps), each kept exactly as written. Where an existing meaning wins
the keyword still needs backticks: the literals `TRUE`, `FALSE`, `NULL`,
`INF`, `INFINITY` and `NAN`; a prefix `NOT`; `DISTINCT`/`ALL` directly after
`RETURN`/`WITH` or inside `fn(`; the `CASE`/`COUNT`/`EXISTS`/`COLLECT`
forms; and the inline element predicate (`(WHERE 1 = 1)`). A label named
`Not` in a `WHERE n IS` predicate also needs backticks, because `IS NOT` is
a negation (ADR-0169):

```cypher
MATCH (order:Order) RETURN order.id;
RETURN {order: 1} AS m;
WITH 1 AS a RETURN a AS as;
MATCH (n) WHERE n IS `Not` RETURN n;
```

### Inline pattern predicates

A `WHERE` may appear inside a node or relationship pattern:

```cypher
MATCH (n:Person WHERE n.age > 30)-[r:KNOWS WHERE r.since < 2020]->(m)
RETURN n, m;
```

### Quantified path patterns (QPP)

Repeat a parenthesized path pattern with a quantifier (`{n,m}`, `{n,}`, `*`, `+`), binding group variables:

```cypher
MATCH (start:Stop)((a)-[:NEXT]->(b)){1,5}(end:Stop)
RETURN end.name;
```

### Path modes and selectors

```cypher
MATCH p = TRAIL (a)-[:R]->*(b) RETURN p;          -- path mode: TRAIL / ACYCLIC / WALK
MATCH p = ANY SHORTEST (a)-[:R]->+(b) RETURN p;   -- selector: ANY / ALL / SHORTEST k
MATCH p = SHORTEST 3 (a)-[:R]->+(b) RETURN p;
```

The `SIMPLE` path mode (only a path's first and last node may repeat) is
behind the `RELATE_PREVIEW=simple-path-mode` preview gate (ADR-0857);
without it a statement writing `SIMPLE` fails with the preview error.

Where a `WHERE` that reads the path applies depends on the spelling, as in
Neo4j. For a keyword selector (`SHORTEST k`, `ANY SHORTEST`, `ALL SHORTEST`,
`SHORTEST k GROUPS`) a `MATCH`-clause `WHERE` over the path filters the
selected paths afterwards: `MATCH p = SHORTEST 1 (a)-[*]-(b) WHERE length(p) >= 2`
returns no row for a pair whose shortest path is one hop. The function
spellings (`shortestPath()`, `allShortestPaths()`) and an inline `WHERE`
inside the pattern restrict the search itself and return the shortest path
that satisfies the predicate.

### Dynamic labels, types, and properties

Use `$(expr)` (or `$all(expr)`) where a static label/type goes, and `n[keyExpr]` for a dynamic property key. The expression must evaluate to a string or list of strings.

```cypher
CREATE (n:$(['Person','Admin']))            -- dynamic labels from a list
MATCH (n:$($labelParam))          RETURN n; -- from a parameter
CREATE ()-[r:$('KNOWS')]->()                -- dynamic relationship type
SET n:$(labelVar), n[$keyVar] = 42          -- dynamic label + property key
MATCH (n) RETURN n[$key] AS value;
```

### Type predicates and value types

```cypher
RETURN 5 IS :: INTEGER AS a;             -- true
RETURN 'x' IS NOT :: INTEGER AS b;       -- true
RETURN valueType([1, 2.0]) AS t;         -- "LIST<INTEGER NOT NULL | FLOAT NOT NULL> NOT NULL"
```

Property **type** constraints:

```cypher
CREATE CONSTRAINT FOR (n:Person) REQUIRE n.age IS :: INTEGER;
```

### New clauses

```cypher
-- LET: bind variables without a full WITH
MATCH (n:Person) LET adult = n.age >= 18 RETURN n.name, adult;

-- FILTER: filter rows (WHERE as a standalone clause)
UNWIND [1,2,3,4] AS x FILTER x % 2 = 0 RETURN x;

-- NEXT: chain statements linearly
MATCH (n:Person) RETURN n.name AS name NEXT RETURN upper(name) AS shout;

-- Conditional clause
MATCH (n:Person) WHEN n.age >= 18 THEN RETURN 'adult' ELSE RETURN 'minor';

-- FINISH: run for side effects, return nothing
MATCH (n:Temp) DELETE n FINISH;

-- INSERT (GQL alias for CREATE)
INSERT (:Person {name: 'Alice'});

-- UNION DISTINCT (explicit), RETURN ALL, NODETACH DELETE
MATCH (n) RETURN n.name UNION DISTINCT MATCH (m) RETURN m.name;
MATCH (n) NODETACH DELETE n;
```

### Subquery expressions

```cypher
RETURN COUNT { (n:Person)-[:KNOWS]->() } AS knownCount;
RETURN COLLECT { MATCH (n:Person) RETURN n.name } AS names;
MATCH (n) WHERE EXISTS { (n)-[:OWNS]->(:Car) } RETURN n;
```

### CALL scope clause & CALL IN TRANSACTIONS

```cypher
-- Variable-scope CALL: import outer variables explicitly
MATCH (n:Person) CALL (n) { RETURN n.age * 2 AS doubled } RETURN doubled;

-- Batched transactions with status and error handling
UNWIND range(1, 1000) AS i
CALL (i) { CREATE (:Row {v: i}) } IN TRANSACTIONS OF 100 ROWS
  REPORT STATUS AS s
  ON ERROR CONTINUE
RETURN s.committed;

-- The legacy importing-WITH form (no scope-clause parens) batches too —
-- the standard bulk-delete idiom:
MATCH (n) CALL { WITH n DETACH DELETE n } IN TRANSACTIONS OF 100 ROWS;

-- A concluding CALL { } IN TRANSACTIONS whose body ends in RETURN
-- returns the body's rows:
CALL { MATCH (n:Row) RETURN n } IN TRANSACTIONS;
```

`ON ERROR RETRY` parses but does not retry yet: a failed batch is handled as under its `THEN` fallback (`FAIL` when none is given), never re-run, and the `FOR` duration is unused. `IN [n] CONCURRENT TRANSACTIONS` (with an optional `DISJOINT BY (…)` key) is accepted and its `n` is validated, but it does not run batches in parallel: the embedded engine has a single writer, so the batches run one after another exactly as `IN TRANSACTIONS` does, with the same results and no speedup. Per-batch rollback is supported. Each batch commits independently (ADR-0210): a committed batch stays committed and durable even when a later batch fails under `ON ERROR FAIL`, and live memory during the statement is bounded by the batch size rather than the total write volume. This independent-commit behavior applies to auto-commit statements; inside an explicit transaction the batches accumulate in the statement's overlay and commit with the enclosing transaction (ADR-0210 Consequences).

Within a batch, each execution of the body observes the writes of the earlier executions of the same batch — and nothing of the later ones — matching Neo4j's nested loop at every batch size (ADR-0748). A body whose graph reads and writes sit in different clauses — in either order — runs one execution per row; reads and writes inside one same clause are coincident when the read is the clause's own pattern matching (a lone `MERGE` upsert keeps the batch pass), while a graph-reading expression inside a write clause (a pattern comprehension, an `EXISTS`/`COUNT`/`COLLECT` subquery) is never coincident — the batch evaluates the clause's expressions for every row before its writes land — so it runs per row. A body carrying a procedure call runs per row. `EXPLAIN` names which path a body takes on the `CallSubquery` operator (`batch pass` / `per-row`).

An unbatched write (`CREATE`, `MERGE`, `SET`, `DELETE`, `REMOVE`, `FOREACH`, or a writing procedure `CALL`) cannot precede `CALL { … } IN TRANSACTIONS` in the same statement — including across an earlier `NEXT` stage (`WriteBeforeCallInTransactions`). Run the write as a separate statement first, or move it inside the subquery. `LOAD CSV` and an earlier `CALL { … } IN TRANSACTIONS` are not unbatched writes and may precede it.

#### Loops that end on an error: the final round rolls back

A fixed-point loop — run the body until nothing is left to do — is commonly
written as `CALL { … } IN TRANSACTIONS OF 1 ROW ON ERROR BREAK`, with a
deliberate error (`1 / 0`) as the exit. The round that raises the error is a
failed batch: **everything it wrote is rolled back**, the rounds before it
stay committed, and `ON ERROR BREAK` stops the remaining rows (they report
`committed: false`). A body that writes first and fails last therefore leaves
the last round's writes undone:

```cypher
CREATE (:C {todo: 3, done: 0});

-- writes, then fails when todo reaches 0 (1 / 0): the 3rd round is rolled back
UNWIND range(1, 1000000) AS x
CALL (x) { MATCH (c:C) SET c.todo = c.todo - 1, c.done = c.done + 1
           WITH c RETURN 1 / c.todo AS q }
  IN TRANSACTIONS OF 1 ROW ON ERROR BREAK REPORT STATUS AS s
RETURN s.committed, s.errorMessage;
-- c.todo = 1, c.done = 2   (the round that took todo to 0 did not commit)
```

Test for termination **before** the body writes, so the failing round has
nothing to undo, and count the work after the loop rather than trusting the
last round:

```cypher
UNWIND range(1, 1000000) AS x
CALL (x) { MATCH (c:C) WITH c, 1 / c.todo AS guard
           SET c.todo = c.todo - 1, c.done = c.done + 1 }
  IN TRANSACTIONS OF 1 ROW ON ERROR BREAK REPORT STATUS AS s
RETURN s.committed;
-- c.todo = 0, c.done = 3
```

The same applies to labels and relationships: a loop that moves a label from
one node per round leaves the last node's old label in place if that round
failed, so a `MATCH` after the loop must not assume the loop finished every
item. A loop ported from a runner that commits the round that ends it needs
this reordering.

### Clause annotations (`@name(params)`, not supported)

A clause may be preceded by one or more annotations (ADR-0454): parsed
and checked, then discarded — no runtime effect, the query answers
exactly as it does without it. Annotations are not supported in this
build: `@` is the ordinary `unexpected character: @` syntax error, and
there is no opt-in (ADR-0756). The form is recorded here for the day it
returns.

```cypher
@profile() MATCH (n) RETURN n
@owner(name: "search", tier: 2) MATCH (n:Person) RETURN n.name
```

Parameters are literals only: a boolean, string, integer or float (a numeric
literal may carry a sign), or a list of those, or a map of those and lists of
those — no nested maps, `null`, expressions, variables or query parameters.
One parameter may be positional or named; two or more must all be named, and
names are unique within one annotation. Annotations go before a clause, never
inside a clause or a pattern; one followed by `ORDER BY`, `SKIP`, `OFFSET`,
`LIMIT` or `UNION` is rejected rather than splitting a clause from its tail.

### Local callables (DEFINE, preview)

`DEFINE PROCEDURE` / `DEFINE FUNCTION` name a query-local callable and
call it from the same query (Neo4j's CIP-231, behind the
`RELATE_PREVIEW=local-callables` preview gate, ADR-0371 / ADR-0382).
A definition block heads any statement block — the top level, or a braced
body (`CALL { … }`, a conditional arm, a `COLLECT { … }` subquery, a NEXT
stage). A procedure that returns no columns may declare `:: VOID` (the same as
omitting the output list):

```cypher
DEFINE FUNCTION isEven(num, radix = 2) =
  CASE WHEN num % radix = 0 THEN true ELSE false END
DEFINE PROCEDURE createPersonNode(name :: STRING) :: (person :: NODE) {
  CREATE (p:Person {name: name})
  RETURN p AS person
}
UNWIND ['Alice', 'Barb'] AS memberName
CALL createPersonNode(memberName) YIELD person AS node
RETURN isEven(2), node.name;
```

Rules (CIP-231):

- definitions are visible from their own position onward, only inside the
  statement block that contains them (and blocks nested within it); a
  definition never escapes its braces. Procedure and function names are
  independent namespaces; each must be unique across the whole query
- no calls before the definition, no recursive calls, and no calls of a
  callable whose body contains the call site (a parent definition)
- arguments are call-by-value: each is evaluated exactly once per outer
  row, before the body runs; default values are evaluated once per
  invocation. A function with a query body is an implicit scalar subquery:
  the body must have a single return item and either `LIMIT 1` or a total
  aggregation; zero rows yield `null`
- cost: a function with an expression body that uses only its parameters
  and plain scalar forms (operators, `CASE`, property access, built-in
  non-aggregate functions) expands into the call site, so a call costs about
  what the written expression costs and spends no nested-evaluation budget
  (ADR-0813). A braced body that is exactly one `RETURN <expr> LIMIT 1`
  is the same function and takes the same path (ADR-0924), and a call of
  a local function that is not itself inlinable inside such a body does not
  stop the expansion: the helper runs as a subquery only where the body
  reaches it (ADR-0925). Any other body
  (a query body with further clauses, a comprehension, a subquery, an
  aggregate) and every procedure runs as a nested subquery per call and
  counts two passes of the per-statement nested-evaluation budget
- parameter/output/return types are parsed and validated (no `NOT NULL`
  anywhere in a signature type; a literal default must match its parameter
  type). A declared parameter type is enforced at every call: an argument
  whose statically-known kind contradicts it is a compile-time error, and
  every other argument is checked when it is bound to the parameter
  (ADR-0917); output and return types are not enforced
- no `USE` inside a callable body; no `CALL { … } IN TRANSACTIONS`
  anywhere in a query that also has a `DEFINE`; no local function in
  `SKIP`/`LIMIT` (already constants-only); no `DISTINCT` with a local
  function; a local callable shadows a built-in of the same name for the
  whole query
- every return item of a procedure body's emitting `RETURN` must be aliased;
  `YIELD` maps the body's columns (a `FINISH` body needs none). `YIELD …
  WHERE` on a local procedure call is not supported yet (an authored error)

### GQL VALUE definitions (VALUE, preview)

`VALUE` names a query's own constants (GQL's value variable
definitions, behind the `RELATE_PREVIEW=gql-value` preview gate,
ADR-0371 / ADR-0811). One or more `VALUE` clauses head a statement
block — the top level, or a braced body (`CALL { … }` / `CALL (…) { … }`,
a conditional arm, a subquery expression, a braced `NEXT` statement) —
ahead of every clause including `USE`:

```cypher
VALUE minAge = 18, scale = 2
MATCH (p:Person)
WHERE p.age >= minAge
RETURN p.age * scale AS scaled;
```

Bindings are scope constants, evaluated once per scope entry: a
statement-level `VALUE` evaluates once for the whole statement — shared
across `UNION` arms and the `NEXT` chain, so `VALUE x = rand() RETURN x
UNION RETURN x` yields one value — while a `VALUE` inside a braced body
evaluates on every entry (per outer row for a correlated `CALL`), and a
binding inside a braced statement crosses `NEXT` only through that
stage's `RETURN`. From their clause onward, bindings read like
parameters: usable inside aggregating projections without grouping by
them, and a later `VALUE` clause can read an earlier binding
(`VALUE x = 1 VALUE y = x + 1`; `VALUE x = 1, y = x` is rejected —
bindings of one clause cannot read each other).

Rules:

- `VALUE` sits only at the head, before every clause (`USE g VALUE x = 1`
  and `RETURN 1 NEXT VALUE y = 2` are syntax errors; `VALUE x = 1 USE
  neo4j RETURN x` is fine)
- binding names must be new — a collision with a name already in scope,
  or within the same clause, is rejected; inside a `CALL () { … }` body
  a `VALUE` binding may shadow a descoped outer name
- an initializer may not directly contain an aggregating function; any
  other expression runs, including graph-reading subquery expressions
  (`VALUE x = EXISTS { (:A)-[:R]->(:B) }`)
- `RETURN *` / `WITH *` never expand `VALUE` bindings — name them
  explicitly (`RETURN *, x`), or let a projection that lists them carry
  them (`WITH x RETURN *` expands `x`)
- the deprecated importing-`WITH` subquery call and `VALUE` cannot be
  combined, from either side; `CALL { … } IN TRANSACTIONS` cannot sit
  directly in a statement block carrying `VALUE` (a `VALUE` inside such
  a call's inner body is fine)
- `EXPLAIN`/`PROFILE` show the definitions as a `Value` plan node
  naming the bindings

A `VALUE` initializer may call a local function
([above](#local-callables-define-preview)) when both gates are on.

### Vector type

```cypher
RETURN vector([1.0, 2.0, 3.0], 3, FLOAT32) AS v;
RETURN valueType(vector([1.0, 2.0], 2, FLOAT32));   -- "VECTOR<FLOAT32 NOT NULL>(2) NOT NULL"
RETURN vector.similarity.cosine([1.0,0.0], [0.9,0.1]) AS sim;
CREATE VECTOR INDEX embIdx FOR (n:Doc) ON n.embedding OPTIONS { indexConfig: {} };
CALL db.index.vector.queryNodes('embIdx', 5, $query) YIELD node, score RETURN node, score;
```

### UUID type

A first-class 128-bit UUID value (CIP-246) with `uuid()` (random,
v7-shaped), `uuid('...')` (strict RFC-9562 parse), and
`uuid(mostSigBits, leastSigBits)` constructors plus the
`uuid.mostSignificantBits`/`uuid.leastSignificantBits` accessors; usable in
`IS :: UUID` predicates, `valueType()` (`UUID NOT NULL`), `toString`, and
string interpolation. See [UUID functions](./functions.md#uuid-functions).

### Graph types

Declare and inspect a schema (graph type):

```cypher
CREATE GRAPH TYPE socialGT {
  (p:Person => {name :: STRING NOT NULL, age :: INTEGER}),
  (p)-[:KNOWS => {since :: INTEGER}]->(p)
};

ALTER CURRENT GRAPH TYPE SET { (:City => {name :: STRING NOT NULL}) };
SHOW CURRENT GRAPH TYPE YIELD specification RETURN specification;
```

`ALTER CURRENT GRAPH TYPE SET` replaces the whole graph type, and, as in
Neo4j, it also drops every constraint created with `CREATE CONSTRAINT` before
installing the constraints the new body derives — including a uniqueness
constraint on the same label and property. `ADD`, `ALTER` and `DROP` leave
independent constraints alone. After a `SET`, re-run `CREATE CONSTRAINT` for
any rule you still need, or declare it in the body, and check with
`SHOW CONSTRAINTS`.

Property declarations also accept the GQL `IS [::]` spelling instead of
`::` (ADR-0211). The `=>` (or `IMPLIES`) marker after the label stays
mandatory before a property block — without it the label is not an
explicitly denoted identifying label and the statement is a compile-time
syntax error (Neo4j behaves the same way):

```cypher
CREATE GRAPH TYPE SOGraph AS {
  (t:Tag => {name IS STRING}),
  (q:Question => {title IS STRING}),
  (q)-[:TAGGED]->(t)
};
```

A single-label node element type with no implied labels and no properties
(`(:Tag =>)` or `(:Tag => {})`) is rejected as ineffectual — a declared
node type must carry at least one property declaration or implied label
(for example `(:Tag => :Thing)`). Relationship endpoints can still constrain
a label without declaring a node type for it by using a plain label
reference without `=>` (for example `(:Question =>)-[:TAGGED =>]->(:Tag)`).

`CREATE GRAPH TYPE` only registers a named type; the database's *current*
graph type is separate and stays empty until set (Neo4j behaves the same
way, but offers no promotion statement). Promote a declared type with
`ALTER CURRENT GRAPH TYPE SET GRAPH TYPE <name>` (ADR-0211 — an unknown
name fails with `GraphTypeNotFound`), and render the current type as
synthetic graph elements with `SHOW CURRENT GRAPH TYPE AS GRAPH [SINGLE |
SEPARATE]` (CIP-257; one row with `nodes`/`relationships` columns, like
`db.schema.visualization`):

```cypher
ALTER CURRENT GRAPH TYPE SET GRAPH TYPE SOGraph;
SHOW CURRENT GRAPH TYPE AS GRAPH;
```

A relationship type is declared once in a graph type: `CREATE GRAPH TYPE`
refuses a second declaration of the same type (`duplicate identifying
label`), and an endpoint cannot be a label alternation (`(:A|:B)`), so a
type that legitimately runs between two label pairs cannot be given a
current graph type. An endpoint rule that data or a write breaks fails with
`ConstraintValidationFailed: endpoint label presence verification failed`,
naming the missing label, which end of the relationship lacks it, the
relationship type, the relationship's `id(r)` and the labels the endpoint node
carries — for example `expected A on the start node of relationship type R
(relationship id 0; the node has labels B)` — so `MATCH ()-[r:R]->() WHERE
id(r) = 0` finds the edge. `CREATE GRAPH TYPE` with an existing name replaces
that declaration; there is no `DROP GRAPH TYPE`.

Three element-type constructs are registered but not supported in this
build: a statement using one fails closed with a plain not-supported
error, and none has an opt-in (ADR-0756). Their semantics, for the day
they return:

- the optional property — a bare `ANY`
  value type in an element type's property declarations
  (`(:Label => {prop :: ANY})`). It restricts nothing (any storable value
  fits, an absent property violates nothing) and works with the
  key/uniqueness shorthands. Independent property type constraints keep
  rejecting `ANY`.
- property default values — `DEFAULT ON COMMIT <value
  expression>` on an element-type property, restricted to literals and the
  allowed type constructors (`uuid()` without arguments, the date/time
  constructors, `duration()`, `point()`, `vector()`). The default applies at
  the transaction boundary — the statement is this engine's transaction —
  when an entity is created or gains the identifying label without the
  property (an explicit non-null value always wins; a same-statement removal
  is ignored; two unrelated element types both defaulting one property on a
  node fail instead of picking one).
- implied-label inheritance — an implied label may name another
  node element type's identifying label, making the child inherit the
  parent's implied labels and property definitions (a re-specification must
  repeat exactly or further restrict; a diamond intersects the parents'
  effective definitions, a parent not defining the property contributing
  `ANY`; inheritance must be acyclic; an inherited node element type cannot
  be dropped while a child implies it). Derived constraints enforce it: a
  child's nodes must carry the parent's labels and satisfy its rules.

`SHOW CURRENT GRAPH TYPE` also has two display variants (ADR-0638),
registered but not supported in this build: either one fails closed with
a plain not-supported error, and there is no opt-in (ADR-0756). Both only
change what is shown — nothing is altered or persisted — and they are
mutually exclusive, written before `AS GRAPH`. They are recorded here for
the day they return:

- `AS CONSOLIDATED` — independent property-existence and property-type
  constraints (on labels and relationship types that identify no element
  type) shown as the element types they would be: a type constraint is
  `p :: T`, an existence constraint `p :: ANY NOT NULL`, both `p :: T NOT
  NULL`. Key and unique constraints stay constraints. The result is what
  to `ALTER CURRENT GRAPH TYPE SET` to switch from constraints to element
  types (it may be rejected when the pieces conflict).
- `AS FLATTENED` — every node element type with everything it inherits
  through its implied labels, transitively: all implied labels, the
  effective properties (defaults included) and the undesignated
  constraints of every ancestor; independent constraints on implied labels
  count as if dependent. Not a graph type to `SET`: it is the overview of
  which rules actually apply to a node element type.

```cypher
ALTER CURRENT GRAPH TYPE SET {
  (:A => :B {p1 :: STRING}),
  (:C => :A&D {p2 :: FLOAT NOT NULL}),
  CONSTRAINT FOR (n:D) REQUIRE n.p IS :: INTEGER
};
SHOW CURRENT GRAPH TYPE AS CONSOLIDATED;   -- adds (:D => {p :: INTEGER})
SHOW CURRENT GRAPH TYPE AS FLATTENED AS GRAPH;
```

### Cypher version selection

One Cypher version is supported: 25. The `CYPHER 25` statement preamble is
an accepted no-op — it parses and changes nothing, since an unprefixed
statement already speaks Cypher 25
([ADR-0584](../adr/0584-one-cypher-version-cypher25-noop.md)):

```cypher
CYPHER 25 MATCH (n) RETURN n;   -- identical to the unprefixed statement
MATCH (n) RETURN n;
```

Every other `CYPHER <n>` integer — `CYPHER 5` included — fails at parse with
`UnsupportedCypherVersion: <n> is not a valid option for cypher version. Valid options are: 25`.
The one other surface admitting a Cypher version,
`ALTER DATABASE … SET DEFAULT LANGUAGE`, likewise accepts `CYPHER 25` only —
every other integer fails the command with the same error (ADR-0116 §2,
narrowed by ADR-0584).

### Extended functions

Beyond the openCypher function set, Relate adds GQL string functions (`trim(BOTH/LEADING/TRAILING x FROM s)`, `normalize(s, NFC)`, `char_length`), IEEE-conformant and hyperbolic math, the `||` string/list concatenation operator, `NULLIF`, `allReduce()`, `elementId()`, `valueType()`, aggregate set-quantifiers (`count(DISTINCT x)`), and many GQL function aliases. See the [Functions reference](./functions.md).

The GQL standard-deviation spellings `stddev_samp` and `stddev_pop` are
default dialect (ADR-0873): aliases of `stDev` and `stDevP`, with the
`DISTINCT`/`ALL` set quantifiers, and listed by `SHOW FUNCTIONS`.

The collection functions `coll.zip`, `coll.hasAnyOf`, `coll.hasAllOf` and
`coll.hasNoneOf` are default dialect (ADR-0881): callable with no opt-in
and listed by `SHOW FUNCTIONS`.

### Path construction and concatenation

Build a path value from alternating node and relationship expressions with
`PATH [n1, r1, n2, ...]` behind the `path-construction` preview gate
(`RELATE_PREVIEW=path-construction`, `--preview path-construction`,
`OpenOptions.preview`, or `relate.yaml`; ADR-0637, ADR-0872), and join two
paths with `||` behind `path-concatenation`
(`RELATE_PREVIEW=path-concatenation`, ADR-0637). Without `path-construction`,
a statement using `PATH [ ... ]` fails closed with the authored preview error;
without `path-concatenation`, `||` on paths keeps the existing `||` operand
type error (`||` on strings and lists is never gated).

```cypher
MATCH (a:Person)-[r:KNOWS]->(b:Person)
RETURN PATH [a, r, b] AS p;

MATCH p1 = (a:Person)-[:KNOWS]->(b:Person),
      p2 = (b)-[:WORKS_AT]->(c:Company)
RETURN p1 || p2 AS joined;
```

The constructor list requires an odd number of at least three elements
alternating node, relationship, ..., node: even element counts fail with a
syntax error, `PATH []` is a syntax error, and a one-element `PATH [x]` always
parses as a subscript on the variable `PATH`. A relationship matches in either
stored direction and retains its stored direction; cycles and repeated
relationships are accepted. Any `null` element or a relationship that does not
connect its neighbouring nodes raises a malformed-path error (`22G0Z`), and a
non-node or non-relationship element raises a type mismatch. Path concatenation
joins two paths at their shared boundary node (raising a malformed-path error
`22G0Z` when boundaries do not match) and propagates `null`.

### Scope note

Server- and multi-user-oriented Cypher (RBAC & privileges, user auth, remote/composite/sharded databases, clustering) is intentionally **not** implemented — Relate is a single-process embedded engine. Multi-database surface follows Neo4j Community Edition over two fixed namespaces (`neo4j`, `system`; ADR-0116, ADR-0830): `USE` routes a statement to one of them (unknown names fail with 42N00), composite forms (`USE graph.byName`, composite databases) fail with 42N72/51N27, and `SHOW DATABASES` lists the two fixed rows, as CE does. `SHOW` commands are supported over local metadata with a stable column subset. The CIP-derived evaluation suite in the spec harness tracks this scope per CIP (`features/cip-eval`, ADR-0482, ADR-0520).

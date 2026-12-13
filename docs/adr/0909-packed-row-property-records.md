---
type: adr
area: engine
claim: abc12624876f685df514d78a5ddb83aab21a3820
date: 2026-12-12
deciders: the maintainers
name: 0909-packed-row-property-records
status: proposed
tags:
  - memory
  - storage
  - values
title: Packed per-node property records read through a borrowed view replace the Vec<Value> property map
REFERENCES:
  - "[[adr/0033-compact-live-records-typed-csr]]"
  - "[[adr/0042-graph-memory-limit]]"
  - "[[adr/0665-vortex-columnar-property-store]]"
  - "[[adr/0720-flat-bytecode-node-predicate-evaluator]]"
  - "[[adr/0864-checkpoint-promotion-from-global-key-counts]]"
  - "[[adr/0900-token-dictionaries-and-label-sets]]"
  - "[[adr/0904-value-boxes-temporal-and-point]]"
  - "[[adr/0908-node-property-vectors-charge-real-capacity]]"
---

# 0909: Packed per-node property records read through a borrowed view

## Context

The live store holds each node's properties as two parallel power-of-two
vectors — interned key ids (`u32`) and `Value` slots — plus one heap
allocation per string ([ADR-0033](./0033-compact-live-records-typed-csr.md)).
On the 5.4M-node StackOverflow store (47.9M properties, 8.8 per node: ~54%
integers, ~25% canonical datetime strings, ~21% other strings) the charged
census is 863 B/node: a u32 pays a whole `Value` slot, and the 598 MB of
string content costs ~2x itself in per-string allocation overhead. The census
is the engine's *charge model* (4 B plus logical bytes per property), not
resident bytes; resident bytes add allocator rounding and are the figure
[ADR-0908](./0908-node-property-vectors-charge-real-capacity.md) moves the
charge toward. Boxing the two widest `Value` variants
([ADR-0904](./0904-value-boxes-temporal-and-point.md), merged) shrank the slot
from 48 B to 32 B, not the shape.

Checkpoint column promotion
([ADR-0864](./0864-checkpoint-promotion-from-global-key-counts.md)) is a
file-format decision only: the restored live store materializes every
property into the same vectors. The columnar experiment
([ADR-0665](./0665-vortex-columnar-property-store.md)) covers at most the
promoted base tier; the residual tail (28% of this store's properties), rows
written since the checkpoint, and deployments with the experiment off stay
row-store properties at full slot cost.

Facts about today's code this decision rests on:

- **Reads cross a seam that returns owned values.** `PropStore::point` and
  `point_batch` return `Option<Value>`. `Value::String` is an `Arc<str>`, so a
  string point read is a refcount bump today.
- **Borrowed access is wide.** `&Value` is borrowed at hundreds of sites
  across `graph/` and `overlay/` (index postings, the declared-index seek,
  order and text paths, range seek, unique checks, overlay reads,
  vector companions, key statistics) — not a couple of dozen.
- **Writes do not edit the record mid-statement.** The first write to a node
  in a transaction materializes the whole node into the overlay's
  `Arc<PropertyMap>` (and posts its properties to the overlay equality
  index); `SET` edits that map; the live record is re-encoded at commit. A
  version in the chain is a full `LiveNode`, not a delta.
- **Equality is one policy.** `group_key.rs` normalization is the single
  source of truth for `=` against equivalence (per-NaN keys, Int/Float
  mathematical comparison, zoned-datetime identity).
- **Nothing on disk or in the WAL carries a key id.** Redo ops hold the key
  name and a `Value`; checkpoints serialize names.

Measured on real data (a read-only census of the property columns, analytic
bytes with no allocator rounding or record header): the StackOverflow store
at 5.4M nodes (8.8 properties per node, 46% strings, 100% type-pure keys, 19
distinct key sets; ~581 B/node today including string allocations against
~152 B for the layout below, ~124 B with the civil pack) and a one-in-forty
sample of its 78M-node form (the same shape); the Pokec profiles at 1.63M
nodes (24 properties per node, 79% strings, several columns averaging
250-720 B, 34 of 59 columns mixing integers and strings, 637k distinct key
sets; ~2630 B/node today against ~1008 B for the layout below), where every
datetime string carries a `.0` fraction; and the SNW person data, whose values
are already typed (integer, string, date, boolean, float).

Prior art (survey in the design record): Neo4j's 41 B property record packs
four 8 B blocks of 24-bit key id + 4-bit type + 36-bit inline payload,
spilling long values to 128 B dynamic-store blocks; SQLite grades integers
1/2/3/4/6/8 B behind a serial-type byte; Umbra, DuckDB and Kuzu converged on
the 16 B German-string handle (12 B inline); PostgreSQL `jsonb` and MySQL's
binary JSON keep a sorted key array and an entry table of offsets ahead of the
values; JavaScriptCore NaN-boxes a value into 8 B; LiveGraph keeps an untyped
per-vertex property blob in copy-on-write blocks.

## Decision (proposed)

**Scope.** Node properties only. Relationship payloads keep their current
representation; this decision does not touch them. A node with no properties
holds no allocation (an empty record is the absence of one), so property-less
nodes do not regress against today's empty vectors.

1. **One exact-size record per node version** replaces the two vectors.
   Layout, in order: a header byte (key-id width `u8`, `u16` or `u32`, and
   offset width `u8`, `u16` or `u32`, each chosen per record so a node holding
   multi-KB strings never overflows an offset), the property count, the **key ids
   sorted ascending** (every encode sorts, so equal maps encode to equal
   bytes), one type-tag byte per property, an **offset table** (each entry
   the start of that value's bytes; a value's size is the next entry minus
   this one), then the payload. Payloads are width-graded: zigzag-varint
   integers, fixed 8 B floats, tag-only booleans, length-prefixed string
   bytes, nested packed blobs for lists and maps. Absent keys cost nothing.
   Offsets live only inside the record and never leave it. A point read
   searches the sorted key array (a SIMD equality over the narrow key array
   at this size, a binary search beyond it), then reads one value by offset
   without decoding the others.
2. **Canonical date and datetime-shaped strings store as a fixed civil pack
   and stay `Value::String`.** Two grammars are pinned, each a tag of its own.
   - **Date**, exactly `YYYY-MM-DD`: a 3 B pack (year 14 bits, month 4, day
     5).
   - **Datetime**, exactly `YYYY-MM-DD` + one separator (space or `T`,
     recorded in the pack) + `HH:MM:SS`, optionally followed by `.` and one
     to three fraction digits: an 8 B pack (year 14 bits, month 4, day 5,
     separator 1, hour 5, minute 6, second 6, then the fraction as three
     digits left-justified to a 10-bit value plus a 2-bit digit count, where
     an absent fraction is count 0 (so `HH:MM:SS` sorts before `HH:MM:SS.0`), so
     `.0`, `.5`, `.50` and `.500` stay distinct and decode byte-identically).
     A fraction of four or more digits, a zone suffix (`Z` or an offset) and a
     second of 60 are outside the grammar.
   - **Datetime with a fixed offset**, the datetime grammar followed by `Z`,
     `+HH:MM` or `+HHMM` (or the `-` forms): a 10 B pack (the 8 B datetime
     pack, then a 12-bit signed offset in minutes and a 2-bit spelling so
     `Z`, `+00:00` and `+0000` stay distinct). This is the form the LDBC
     datasets carry (`2010-03-13T07:37:21.718+0000`, ~24% of that data's
     string bytes). A named zone (`[Europe/Paris]`) is outside the grammar.
   - Every field is zero-padded to its exact width and in calendar range,
     checked by the engine's one civil-date predicate (leap years honoured),
     not a second calendar implementation. Fields are packed most-significant
     first with the separator between date and time and the fraction last, so
     the pack's integer order equals the string's byte order within one
     tag; a comparison across the two tags, or against an unpacked string,
     decodes the packed side.

   A string outside both grammars is stored as an ordinary string; this is the
   encoding of a subset, not a fallback, and the decoder returns the exact
   original bytes. A proptest over the full field space proves
   `decode(pack(s)) == s` and order preservation for every accepted string,
   and that every rejected string round-trips as a plain string. Widening the
   grammar (more fraction digits, zone suffixes) is a new tag, not a change to
   these. Promoting a date-string column to a typed temporal moves the value's
   type, so it remains the columnar tier's lever
   ([ADR-0665](./0665-vortex-columnar-property-store.md)).
3. **Reads go through a borrowed view, and the view never owns a comparator.**
   A `ValueRef<'a>` view (scalars by value, strings as `&str` into the
   record, list and map sub-views) serves the borrowed sites; it feeds the
   existing `GroupKey` normalization for equality and equivalence, so there is
   still one policy. A view is valid only under the node read guard and never
   escapes it; anything that outlives the guard materializes an owned value.
   The batch read — gather key K from a morsel's records into a typed column
   plus a validity mask — is an operand loader for `NodeBytecode`
   ([ADR-0720](./0720-flat-bytecode-node-predicate-evaluator.md)); it is not
   a new predicate kernel. Gathering has no stride across nodes (records are
   separate allocations), so the kernel is a gather with prefetch; contiguous
   strides belong to the columnar tier.
4. **Owned string reads: slice 1 copies, and says so.** Today's string point
   read costs one `Arc<str>` clone; with `Value::String(Arc<str>)` unchanged
   (relate-core's public value type), a packed record must allocate and copy
   for every owned string, so **slice 1 regresses string-heavy owned reads and
   measures the regression** — borrowed-view paths (predicates, comparison,
   hashing, index probes) do not allocate and are not affected. Removing the
   regression needs a new owned-string representation in `Value` itself: a
   short string stored inline with no allocation, and a longer one as a 16 B
   handle sharing a refcounted record (the record's refcount, a `u32` offset
   and a `u32` length; the handle keeps its whole record alive, bounded by the
   record's size, and a workspace row that retains one is charged its slot
   size, not the pinned record, a gap to close in that decision). That changes
   the public value type every surface, `canonical_key`, `GroupKey` and serde
   consume, and every `match Value::String` arm, so it is **its own ADR, not
   part of this decision**; this record is correct without it and does not
   assume it. If that ADR lands, the record becomes refcounted and its
   counter header is charged and measured then.
5. **Write path: unchanged in-statement, one encode at commit.** The overlay
   materializes the node into its map exactly as today; the commit applies the
   map by encoding one record. `SET` cost in the statement is today's; the
   commit adds one encode, measured per node width. Redo ops and the
   checkpoint codecs carry `Value` already, so nothing on disk moves and
   migration is a restart. Null is absent today and stays absent: a removal
   re-encodes without the key.
6. **Charge by real bytes.** A packed record is charged at its allocation
   (record bytes) and the `LiveNode` field cost, by
   the real-capacity rule of
   [ADR-0908](./0908-node-property-vectors-charge-real-capacity.md), so
   [ADR-0042](./0042-graph-memory-limit.md)'s limit does not move silently.
7. **Measured shape.** Estimated from the census, not yet measured end to
   end: ~175 B/node for an interleaved key-and-tag encoding, ~185-195 B for
   this layout once the offset table is counted, against 863 charged today
   (a ~4.5x cut). The figure also depends on the `LiveNode` and
   `Chain<LiveNode>` stride: the record handle replaces two vector headers,
   which changes the size the chain's niche layout and size assertion
   (`graph/chain.rs`) are built on; slice 1 re-derives both. Slice 1 replaces
   the estimate with allocator-adjusted resident bytes.

## Alternatives considered

Bytes/node on the 5.4M-node store, computed from its property census (25.7M
ints, 12.2M datetime strings, 10.0M other strings, 598 MB string content);
today's figure is the charged census:

| Option | B/node |
| --- | --- |
| Today (charged census) | 863 |
| 32 B slot (merged) | ~600 |
| 16 B typed slot + German string | ~310 |
| 8 B NaN-tagged word | ~220 |
| Neo4j record (41 B, 4x8 B blocks) | ~330 |
| Per-label typed columns | ~165 |
| Strings only (German handles, 32 B slot) | ~660 |
| Interleaved key-and-tag varint record | ~175 |
| **Sorted keys + tags + offset table (this ADR)** | **~185-195** |

- **Interleaved key-and-tag varint record.** The smallest layout, but a point
  read is a sequential decode that grows linearly with node width, and a
  wide node pays it on every probe. The sorted-key layout costs ~10-20 B/node
  more for an O(log n) key search and an O(1) value skip. Rejected for slice
  1; measured against the chosen layout in slice 1.
- **Key-presence bitmask with popcount rank.** Fast and branch-free, but only
  useful once the hot keys hold low ids, and today one interner serves labels,
  relationship types and property keys with a concurrent per-slice restore, so
  ids carry no frequency order. Deferred behind per-kind dictionaries
  ([ADR-0900](./0900-token-dictionaries-and-label-sets.md)) and a
  deterministic restore interning order.
- **Value-type class encoded in the key-id range.** Saves roughly one tag byte
  per property, but freezes type policy into interning, and a schemaless key
  that drifts reintroduces tags through an escape path: a second encoding
  regime for a nibble. The StackOverflow keys are 100% type-pure, but 34 of
  the 59 Pokec profile columns mix integer and string values. Rejected.
- **A per-node shared shape (key set stored once).** Removes key bytes and
  specializes batch kernels, but only where nodes share few key sets: the
  StackOverflow stores have 17-19 key sets (the top ten cover 96-99% of
  nodes), while the Pokec profiles have 637,482 distinct key sets over 1.63M
  nodes (the top ten cover 35%), where a shape table would be nearly as large
  as the data. It adds shape-table lifetime under MVCC for a win that
  depends on the dataset. Rejected for the row store; shared key sets are
  what the columnar tier is.
- **A node label mask.** A label question, decided with the label-set
  interning of [ADR-0900](./0900-token-dictionaries-and-label-sets.md), not
  here.
- **Neo4j's fixed-block record as-is.** A u32 costs 8 B, the right instinct,
  but 36-bit inline payloads waste bytes on the small ints that dominate this
  store, and its dynamic store would park every 19 B date string in a 128 B
  block. Kept as the baseline; not copied.
- **Alphabet-restricted string packing (Neo4j's numerical, lower-case alpha,
  alpha, alphanumeric, UUID and IP encodings, plus alpha with common
  punctuation `.,:?!-`).** Classifying every string value by shape and
  charging the tightest packing: on the StackOverflow store the civil pack
  saves ~28 B/node of ~114 B of string payload, while every alphabet class
  together saves ~9 B/node (~6% of the record), and no UUID or IP value occurs
  at all; on the Pokec profiles the alphabets save ~130 B/node (~13%) but
  nearly all of it is free text at 6-7 bits per character, which a general
  string compressor (a symbol-table scheme such as FSST) beats on the long
  strings that carry the bytes. An alphabet-packed string also cannot be read
  in place: it has no `&str` into the record, so every comparison but equality
  against a packed constant decodes it, which gives up the borrowed-view reads
  this decision is built on. Not adopted for the row store as alphabets.
  **Static-symbol-table compression (FSST) is the better tool for the long
  strings and is measured as a later slice.** On StackOverflow text, with the
  `fsst-rs` crate (a small, single-dependency Apache-2.0 crate of about 2,600
  lines, today a transitive dependency of the experimental columnar feature;
  the maintainers accept it as a permanent direct dependency of the executor,
  pinned to the version the columnar tier uses and covered by the publish-closure
  and wasm checks), a table trained on 16k
  values compresses each value independently to 0.56x (`body`, 162 to 90 B),
  0.58x (`title`, 50 to 29 B) and 0.49x (`tags`, 27 to 13 B), about 24 B/node
  (~16% of the record) across the store; decoding costs 40-80 ns per value
  (0.7-2 GB/s), and a `CONTAINS`-style scan that decodes each value is 1.3-1.9x
  slower than a raw scan (hot-cache microbenchmark, to be repeated under the
  harness). Equality, hashing and grouping run on the compressed codes at raw
  speed, because the encoding is deterministic for one table (a constant is
  compressed with the same table, and a value stored plain or under another
  table version is compared by decoding one side). Ordering is not
  preserved by the codes: sorting and range comparison decode, or use an
  uncompressed leading prefix kept beside the code (decisive when prefixes
  differ, a tie decodes), or an order-preserving key encoding in the ordered
  index, which owns its keys. A `STARTS WITH` constant is pre-filtered by its
  compressed codes minus the last symbol and then verified. Predicates on
  indexed keys are served by the index postings, which own their terms and do
  not read the record, so a compressed record string is read only by
  projection, verification and unindexed scan filters; the cost lands on those
  paths and an index build decodes each value once. A compressed value has no
  `&str` into the record, so a read decodes into a per-morsel scratch buffer
  for a filter and into an owned string for a projection. The table is trained
  at import or checkpoint from the key statistics, stored with the store and
  versioned in the tag; a store without one stays plain. It lands only through
  the memory-against-latency acceptance rule below. The string tag space is extensible:
  fixed-size canonical forms that compare in the packed domain (a UUID as 16
  B, an IPv4 address as 4 B, an IPv6 address as 16 B, each accepted only in
  its one canonical text spelling, the rest staying plain strings) can be added
  as tags if a measured dataset carries them; none of the measured datasets
  does.
- **Per-label typed columns in the row store.** Matches the packed bytes and
  wins batch decode, but versions a shared array under copy-on-write and
  duplicates the columnar tier. It is the columnar tier's shape, not the row
  store's.
- **8 B NaN-tagged words, or strings-only German handles in a 32 B slot.**
  The word spills f64 and wide integers and caps inline strings at 5-6 B; the
  handles-only variant leaves ~460 B/node of slot cost. Rejected as endpoints.
- **Value interning / a global string dictionary.** A refcounted pool under
  MVCC adds an atomic update per string write and an epoch reclamation
  problem, so a live, mutable global pool is rejected. Interning pays only
  where values repeat, which the census locates: on the StackOverflow store one
  key (`contentLicense`, 3 distinct values over 5M nodes, 12 B each) would save
  ~10 B/node (~6% of the record) and `tags` (61% distinct) ~3 B/node, while
  the unique-valued keys (`title`, `body`, `TagName`, the dates) save nothing;
  on the Pokec profiles a region-like column has 185 distinct values over 1.6M
  nodes and several free-text columns repeat a third of their values. The
  bounded form is a **load-time, per-key, immutable dictionary** built at
  import or restore for keys whose distinct count (from the checkpoint's key
  statistics) is low against their value count, with ids chosen in sorted
  order. A record stores the id under its own tag; an owned read returns the
  table's shared string by refcount, with no copy; equality, grouping and
  `DISTINCT` run on ids, and ordering on ids too while both sides come from
  the load-time table. A value written after load is stored as a plain
  string, so the table is never mutated and has no refcount, epoch or growth
  problem; the next restore rebuilds it. Because values written after load are
  plain, a live store compares dictionary ids against plain strings as its
  steady state: the view resolves an id to its table string (one table probe)
  before the `GroupKey` normalization, which stays the only comparator, and the
  id-only fast path applies only when both sides are table values. This is
  slice 3, behind the same memory-against-latency acceptance rule as the packed
  string tags.
- **Hash-and-verify equality indexes (no key copy).** Saves the duplicated
  key, but adds a record fetch per candidate to seeks that today are served
  from the posting key alone, and must hash the identical normalization. Not
  taken in this decision; index key storage is unchanged.

## Consequences

- Slices, each with before/after resident bytes, RSS and query-latency
  evidence: (1) the packed record behind the existing `CompactProps` API, the
  borrowed view, owned string reads by copy
  (~863 charged to ~190-195 B); (2) the datetime civil pack (~25 B/node
  more); (3) a per-key low-cardinality dictionary, only if its win survives
  slice 2. Exact-fit property vectors are subsumed by slice 1. The inline and
  record-slice owned-string representation of decision 4 is a separate ADR,
  proposed only if slice 1's measured string-read regression warrants it.
- Slice 1 requires, before it merges: bytes/node and allocator-adjusted RSS on
  at least two stores (this one and a string-heavy one); point-read ns by
  node width, including nodes of 50 or more properties and tiny nodes of 0-2;
  string point-read ns against today's `Arc<str>` clone; the batch
  gather-and-compare against today's `point_batch`, with no data-dependent
  branch per row in the fixed-width path; the `SET` and commit-encode cost per
  node width; the count of distinct key sets per label (to size the shape
  question); the record counter-header cost; and the standard perturbation
  suite (inline against clause predicates, parameters against literals,
  reversed directions) staying on its current plans.
- Every packed string tag is measured as a memory-against-latency trade, not
  adopted for bytes alone: for each tag the harness reports bytes saved per
  node on each dataset, and ns per value for the operations that stay in the
  packed domain (equality, ordering, range, hashing) against those that decode
  (`CONTAINS`, `=~`, `substring`, output), plus end-to-end query latency with
  the tag switched on and off (a measurement switch on the open options, not a
  product setting). A tag lands only if it saves at least 2% of the record on
  a measured dataset and moves no query p50 or perturbation-suite ratio by
  more than 3%; both thresholds are the maintainers' to set. The bound is
  deliberately conservative and has a known consequence: a compression tag
  whose cost lands on unindexed string scans (the `CONTAINS` case above,
  1.3-1.9x on a raw scan) can fail the p50 bound exactly where it saves the
  most bytes, and then needs its own explicit ruling rather than a quiet
  threshold change.
- The borrowed-view migration is the largest cost: every `&Value` site moves
  to the view or to an owned value. The slice lists the sites by file and
  moves them in reviewable groups; none sees the packed form outside the
  store module, and the columnar experiment's adapter implements the same
  seam.
- Nested lists and maps no longer share their sub-values by refcount; a read
  of a nested value decodes its blob, bounded by the existing nesting depth
  limit.
- If the columnar store graduates, promoted base-tier properties leave the row
  store and this record serves the residual tail and the write overlay; the
  two changes are independent and land in either order.
- Key-id frequency ordering at import and restore, and any use of low ids by
  the record, wait on per-kind token dictionaries and a deterministic restore
  interning order; this record is correct with any id assignment.
- The 32 B `Value` slot stays for transient query values; this decision
  supersedes it only as the stored-property representation.

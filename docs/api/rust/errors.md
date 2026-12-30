# Rust crate — typed error variants

Part of the [Rust spec](spec.md). These `relate::Error` variants carry
an error class typed, so a surface maps it without reading the message
(ADR-0307: the Bolt server sends a Neo4j status code per variant). Each
renders exactly the text of the error it replaced, so the C ABI, Python,
JS, Java, Go, HTTP and MCP messages are unchanged, and
`binding_error_metadata` and the CLI error envelope classify each as they
classified its predecessor — with three deliberate exceptions: the WAL
payload cap's capacity kind (ADR-0494), which changed both its message
and its class from the storage error it replaced, while no external
clients existed; the uniqueness violation, whose text gains a
label-and-properties suffix (ADR-0913); and the vector dimension
mismatch, whose text gains the index name and both dimensions.

## The one classification — `error_info` (ADR-0502 §2)

`relate::error_info(&Error) -> relate::ErrorInfo` is the engine's
single-source classification of any `Error`: `ErrorInfo { neo4j_code,
gql_status, stage, retryable }` — the Neo4j status code the caller-facing
classes carry (the internal class carries the genericized
`Neo.DatabaseError.General.UnknownError`, ADR-0260), the GQLSTATUS, the
`ErrorStage` (`Compile` the statement is rejected before any work,
`Runtime` it is discovered while producing rows, `Internal` it is not the
statement's fault — ADR-0319), and the drivers' transient test (`true`
only for a write-write conflict and a retryable processing cap). The match
is exhaustive: a new `Error` variant does not compile until it is
classified. Bolt's FAILURE rendering, HTTP's error envelope, the CLI's
exit-code classifier, Python and the C ABI derive from it — never a
second table. The GQLSTATUS values are the codes the surfaces emit today
(the engine-documented fixed-namespace codes of ADR-0116 §9 and the GQL
general code `42000` for every other caller-facing class); a nested
`<Class>:` token in a still-stringly `Syntax`/`Semantic`/`Execution`
payload carries its own documented code, resolved by the same canonical
scan the bindings use. The per-class code constants
(`relate_error::SYNTAX_ERROR_CODE`, …) are the classification's own
data, defined and exported by `relate_error` (the `relate` facade
re-exports `error_info`, `ErrorInfo`, `ErrorStage`, `client_message`,
`embedded_message`, `log_internal_original`, `INTERNAL_ERROR_INFO` and
`INTERNAL_MESSAGE`); the
GQLSTATUS values HTTP's envelope restates are likewise public there
(`relate_error::GQLSTATUS_GENERAL`, `GQLSTATUS_SYNTAX`,
`GQLSTATUS_DATABASE_NOT_FOUND`).

Bolt 6.0's FAILURE status is its own record beside the classification:
`relate_error::gql_status(&Error)` returns the `GqlStatus { gql_status,
description }` a 6.0 FAILURE carries (ADR-1018 decision 6). Its match is
exhaustive over the engine error classes and has no fallback row — a new
variant does not compile until its FAILURE status is decided. The
`description` is the status code's canonical description; the diagnostic
record's `_classification` (`CLIENT_ERROR`, `TRANSIENT_ERROR`,
`DATABASE_ERROR`) is not part of this record — Bolt derives it from the
class the error's `neo4j_code` already names. The syntax, unknown-graph,
procedure and division rows carry the 6.0 probe's values.

Beside the classification sit the two message policies, one per
boundary kind (ADR-0745): `relate::client_message(&Error)` is the
**remote** boundary's — the caller-facing classes' `Display` text, the
internal class fixed `internal error` (ADR-0260; Bolt and HTTP read
it) — and `relate::embedded_message(&Error)` is the **in-process
embedder's** — the engine's `Display` text for every engine error but
the engine-internal variant,
storage, locked and IO messages included, because the embedder owns
the process and supplied the store path those messages name (the C
ABI and Python read it; wasm's Display conversion yields the same
text for every error but the engine-internal variant, where wasm keeps
its raw Display — the one recorded divergence, to be closed by the
future policy change that adds wasm's typed port (ADR-0745 item 4).
`Error::Internal` keeps the fixed text because its messages are
engine internals — including the panic payloads the engine's own
containment wraps into it). `relate::binding_error_metadata(&Error)`
answers the machine kind (`"StorageError"`, `"SyntaxError"`, …) the
bindings map onto their exception trees and the C ABI's error shape
carries as its `kind` field (with `relate::INTERNAL_ERROR_KIND`, the
boundary failures' own spelling).

| Variant | Contract |
| --- | --- |
| `ParameterMissing(String)` | A referenced parameter was not supplied (ADR-0308). `Display` `semantic error: ParameterMissing: Expected parameter(s): <names>`: each missing name once, in order of first appearance, joined by `, `. Raised before execution; `EXPLAIN` plans without parameter values. `Error::parameters_missing(names)` builds it. |
| `DatabaseNotFound { name }` | A session namespace (`connect_namespace`, `set_namespace`, a Bolt `db`) or static `USE` target that is not a fixed namespace (ADR-0146, ADR-0307). `Display` `semantic error: DatabaseNotFound: Graph not found: <name>`, byte-identical to the `Semantic` text it replaced. `typed_detail()` returns `("DatabaseNotFound", "Graph not found: <name>")`; `Error::database_not_found(name)` builds it. |
| `UniquenessViolation { name, label, properties }` | A write violated a `unique`/`key` constraint (ADR-0172, ADR-0765; ADR-0913). `name` is the constraint's name, `label` its label (the relationship type for a relationship constraint) and `properties` its property keys in declaration order. `Display` `semantic error: ConstraintValidationFailed: `<name>` uniqueness (label `<label>`, properties `<p1>`, `<p2>`)`: the pinned prefix plus the suffix; no property value is ever rendered. The class, GQLSTATUS and Bolt code are unchanged. `typed_detail()` returns `("ConstraintValidationFailed", "`<name>` uniqueness (label …, properties …)")`; `Error::uniqueness_violation(name, label, properties)` builds it. A downstream `match` naming only `name` must add `..`. |
| `Error::undefined_variable(name)` (a `Syntax` error) | A variable with no binding in the evaluated row (ADR-0335), raised for the expressions the plan-time binding walks cannot see (a `SHOW … WHERE` predicate lowered at run time). `Display` `syntax error: UndefinedVariable: variable '<name>' not defined`, byte-identical to the front-end's scope-check error; `Error::undefined_variable(name)` builds it. An unbound variable never evaluates to `null`. |
| `Arithmetic(ArithmeticFailure)` | An arithmetic failure while evaluating an expression (ADR-0307). `ArithmeticFailure` is `DivisionByZero` (`Display` `/ by zero`), `ModuloByZero` (`% by zero`) or `RoundingNecessary` (`round(x, p, 'UNNECESSARY')` on a value that needs rounding: `ArithmeticError: rounding necessary`) — each the payload of the `Type`/`Execution` error it replaced. `ArithmeticFailure::detail()` is that payload; `Error::Arithmetic`'s own `Display` composes the legacy full text (`type error: / by zero`, …, ADR-0338). `relate::ArithmeticFailure` is exported. |
| `VectorDimensionMismatch { index, configured, query }` | A vector search whose query vector has a different dimension from the index's configured `vector.dimensions` (`SEARCH`, `COMBINE` vector sources, `db.index.vector.queryNodes`/`queryRelationships`). `Display` is `type error: Vector index '<index>' has a configured dimensionality of <configured>, but the provided vector has dimension <query>.`; classified in the type family (`Neo.ClientError.Statement.TypeError`, runtime stage). An index with no configured dimension never raises it. Built by `Error::vector_dimension_mismatch(index, configured, query)`. |
| `ArgumentValue { kind, detail, fault }` | A run-time function-argument value rejection (ADR-0559, ADR-0565): `range()`'s zero step, the `substring()`/`left()`/`right()` range checks, `point()`'s in-map values, `bar()`'s width, the percentile aggregates' argument, the vector similarity/distance and `vector()` dimension faults, `round()`'s precision/mode checks, `replace()`'s limit, the `trim()` single-character rule and a `CALL … IN TRANSACTIONS` batch-size parameter that is not a positive INTEGER (a FLOAT, whole or not, or an integer outside the range; live's 22N03, ADR-0565 — the float *literal* is the plan-time `InvalidArgumentType` syntax rejection, never this variant). `kind` is the `ErrorKind` naming the argument fault (`NumberOutOfRange`, `InvalidArgumentValue`), `detail` the payload; `Display` composes `semantic error: <Kind>: <detail>` and `typed_detail()` returns `(kind.as_str(), detail)`. Classified as the `ArgumentError` class at the runtime stage (`Neo.ClientError.Statement.ArgumentError`), the same class as the DDL `ArgumentError` variant but its own code and stage. `fault` is an `ArgumentFault` (`InvalidDimension`, `UnknownCrs`, `InvalidLatitude`, `NonFiniteCoordinate`, `Overflow`, `MalformedPath`, `WrongType`, or `General(kind)`) naming a rejection site whose own GQLSTATUS the classifier sends (`22N20`, `22N21`, `22N23`, `22N24`, `22N28`, `22G0Z`, `22G03`); `General(_)` keeps the general `42000`. `Error::argument_value_kind(kind, detail)` builds it with `General(kind)`, `Error::argument_value_fault(fault, detail)` with a specific fault (the fault fixes the kind). (List-slice bounds left this family: a dynamic bound beyond the int32 range saturates instead, ADR-0631.) |
| `TimedOut { limit_ms, requested }` | The statement ran past its deadline (ADR-0692, `Connection::set_statement_timeout`). `Display` `query timed out after <N>s` (`<N>ms` when not a whole second). `requested` is true when the caller, not a server default, set the budget. Neo4j code `Neo.ClientError.Transaction.TransactionTimedOut`, or `…TransactionTimedOutClientConfiguration` when `requested`; `Error::timed_out(limit, requested)` builds it. A plain `CancelToken::cancel` is `Cancelled`, never this. |
| `Cancelled` | The query was stopped through its `CancelToken` (ADR-0111, ADR-0307). `Display` `query cancelled`, the text of the `Execution("query cancelled")` it replaced; `Error::cancelled()` returns it. |
| `Capacity { used, limit, kind: CapacityKind::WalPayload }` | A commit record refused by the per-commit WAL payload cap (ADR-0086; typed ADR-0492; reclassified ADR-0494): its serialized payload crosses the resolved per-commit cap (`Error::WAL_PAYLOAD_CAP_BYTES`, 256 MiB, unless `OpenOptions::wal_payload_limit` / `RELATE_WAL_PAYLOAD_LIMIT` sets another, ADR-0650), so it cannot be journaled — refused before any frame is written or LSN published. A statement run inside an explicit transaction is refused as soon as its redo takes the transaction's record over the cap (ADR-0604), so a bulk load in one `BEGIN … COMMIT` learns the limit where it crossed it rather than at the commit; the transaction is failed there and the session rolls back. The refusal is the capacity family's memory-limit class on every surface (binding kind `MemoryLimitExceeded`, HTTP 507, Bolt `Neo.ClientError.General.TransactionOutOfMemoryError`, CLI kind `capacity`). `used` is the counted byte total at which the bounded serializer stopped — a lower bound of the record the statement tried to commit — and `limit` the bound the check consulted; `Error::capacity_wal_payload(counted, limit)` builds it. `Display` is the communicative capacity line, both figures in whole MiB: `This statement tried to commit a single WAL record of at least <used>. This is a safety limit protecting against memory exhaustion — the per-commit WAL payload cap is <limit> (ADR-0086); commit the data in smaller transactions (CALL { … } IN TRANSACTIONS OF n ROWS, or client-side batches).` (the cap renders the resolved value, `256 MiB` by default; `<used>` is rounded down.) |
| `Capacity { used, limit, kind: CapacityKind::SeekCandidates }` | A shortest-path (`ANY SHORTEST`, `ALL SHORTEST`, `SHORTEST k`) statement whose two endpoint property maps each match more than the listing limit (1,048,576 nodes), so the route would have to materialize both lists to choose its search side (ADR-0567). Refused rather than truncated or scanned unbounded; the memory-limit class on every surface, like the other capacity kinds. `used` is the match count the bounded scan stopped at (a lower bound, `limit + 1`), `limit` the cap; `Error::capacity_seek_candidates(counted, limit)` builds it. `Display`: `A shortest-path endpoint pattern matches at least <used> nodes; the search lists at most <limit> to choose its side. This is a safety limit protecting against memory exhaustion — bind the endpoint or narrow it with an indexed property.` PROFILE Db Hits for the statement count the nodes and index postings the bounded scan examined before it stopped. |

The runnable example is
[examples/typed_error_variants.md](examples/typed_error_variants.md) —
`cargo run -p relate --example typed_error_variants --locked`, built and
run in CI's engine lane; `relate-core`'s `error/tests.rs` pin each
`Display` against the text it replaced.

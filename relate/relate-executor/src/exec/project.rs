//! Projection (`RETURN`/`WITH`): expressions, ORDER BY, DISTINCT,
//! SKIP/LIMIT with top-k selection.

use std::cell::OnceCell;
use std::collections::{BTreeMap, HashSet};

use relate_core::{Error, Result, Value};
use relate_ir::{expr_row_vars, Clause, Projection};

use crate::ctx::ExecCtx;
use crate::eval::expr_vars;
use crate::metrics::ParkedRecord;
use crate::overlay::{ExecGraph, MaterializeCache};
use crate::row::{Row, RowNames};

use super::aggregate::{aggregate_ex, Aggregation, EmptyKeylessAgg};
use super::classification::{ProjectionClass, ProjectionFields, ProjectionShape};
use super::order::{page, PageBounds};
use super::pattern_policies::MatchFold;
use super::post_merge::{adopt_rows, land_feed, Landed, LandedTail};
use super::scope::{
    has_duplicate_names, return_columns, star_keeps_binding, star_scope_names_seeded,
    visible_keys_excluding, Scope,
};
use super::stream::{RowStream, Settle};
use super::{materialize_rows_strict, QueryResult, RowFeed};
use crate::consumer::{SinkStep, StreamSink};
use crate::csv::{carry_position_keys, POSITION_KEYS};

/// The one class construction over a clause's fields and the scope it
/// runs under — the scope's star exclusion becomes the class's own fact
/// here, the single seam that reads it off the scope: the row table
/// ([`project_rows`]), the streaming `WITH` ([`stream_with`]), the
/// streaming terminal ([`stream_terminal_return`]), the grouped
/// finishes (`shortcut_common::finish_grouped_rows`) and the streaming
/// chain's stage classification (`match_chain`) classify through this
/// call, and the two entries that already decided the shape — the
/// `MATCH` fold ([`open_match_fold`]) and the `MATCH` sink
/// (`match_consumer::open_sink`, over no scope: its landing facts are
/// the named-projection family) — ride [`classed_with_shape`] beside
/// it — so a new class input lands here once instead of at every entry.
pub(crate) fn classed<'a>(
    graph: &ExecGraph<'_>,
    fields: &ProjectionFields<'a>,
    scope: Scope<'_>,
    empty_keyless_agg: EmptyKeylessAgg,
) -> Result<ProjectionClass<'a>> {
    Ok(classed_with_shape(
        graph,
        fields,
        ProjectionShape::decide(fields)?,
        scope,
        empty_keyless_agg,
    ))
}

/// [`classed`] over a shape the caller already decided — the sink's and
/// the `MATCH` fold's twin, threading the decision ([`folding_shape`],
/// the sink's own gate) instead of re-deciding it inside the
/// construction and discarding it at the caller.
pub(crate) fn classed_with_shape<'a>(
    graph: &ExecGraph<'_>,
    fields: &ProjectionFields<'a>,
    shape: ProjectionShape,
    scope: Scope<'_>,
    empty_keyless_agg: EmptyKeylessAgg,
) -> ProjectionClass<'a> {
    ProjectionClass::new(
        graph,
        fields,
        shape,
        scope.star_excluded(),
        empty_keyless_agg,
    )
}

/// The statement's result columns for a `RETURN`/`WITH`: the shared
/// [`return_columns`] item set, with a `RETURN *`/`WITH *` item expanded
/// from the first row's visible keys — or, when the table is empty, from
/// the declared scope `star_scope_names_seeded` walks. This answers the
/// *result* shape the dispatcher materializes; the front's compile-time
/// admission set for the following clause is a different question, asked by
/// `clause_introduced_names` / `call_subquery_exports` in `relate-front`.
/// Both the `NEXT` seed columns and the star exclusion are read from `scope`
/// here so every caller passes a [`Scope`] once.
pub(crate) fn projection_result_columns(
    graph: &ExecGraph<'_>,
    items: &[Projection],
    rows: &[Row],
    clauses: &[Clause],
    scope: Scope<'_>,
) -> Result<Vec<String>> {
    let seed_columns = scope.seed_columns();
    let star_excluded = scope.star_excluded();
    return_columns(items, || match rows.first() {
        None => star_scope_names_seeded(clauses, seed_columns, star_excluded),
        Some(row) => {
            let mut keys = visible_keys_excluding(graph, row, star_excluded);
            keys.sort();
            Ok(keys)
        }
    })
}

/// The statement result of a `RETURN`: the result columns, the strict cell
/// move, and the intermediate result carrying the view's own stats. The
/// caller's PROFILE tick has already read the rows, so moving the cells is
/// safe.
pub(crate) fn return_result(
    graph: &ExecGraph<'_>,
    items: &[Projection],
    clauses: &[Clause],
    rows: &mut [Row],
    scope: Scope<'_>,
) -> Result<QueryResult> {
    let columns = projection_result_columns(graph, items, rows, clauses, scope)?;
    let data = materialize_rows_strict(rows, &columns)?;
    Ok(QueryResult::intermediate(columns, data, graph.stats()))
}

/// A row-mapping `WITH` over a produced stream, as a stream (ADR-0555,
/// ADR-0660): the clause's items evaluate one bounded batch at a time as
/// its consumer pulls, so a pass-through or constant-adding `WITH` after a
/// generator never lands its whole output in one container. Only the
/// [`maps_each_row`] shapes reach here (the dispatcher's gate), so each
/// batch projects independently of every other, exactly as the streaming
/// terminal `RETURN` does. The whole [`super::scope::ExecScope`] the clause runs under
/// rides the stream instead of landing it: each batch re-pushes the VALUE
/// scope guard for its own projection (the class carries the star
/// exclusion) and re-attaches the scope's bindings afterwards
/// (`carry_scope_bindings`), so a scoped or VALUE-carrying `WITH` streams
/// too.
pub(crate) fn stream_with<'a>(
    ctx: ExecCtx<'a>,
    stream: RowStream<'a>,
    fields: &ProjectionFields<'a>,
    scope: Scope<'_>,
    record: Option<ParkedRecord<'a>>,
    rows_from: RowSource,
    adaptive: bool,
) -> Result<RowStream<'a>> {
    let class = classed(ctx.graph, fields, scope, EmptyKeylessAgg::Identity)?;
    // The stream owns its scope: a mapped stream outlives the clause that
    // built it (its consumer may be clauses away), so a borrow would pin
    // the clause loop's working scope against the WITH-boundary advance.
    let scope = scope.to_owned_scope();
    let sink_projected = matches!(rows_from, RowSource::SinkProjected);
    let map = move |batch| {
        project_scoped_batch(
            ctx,
            &class,
            Scope::from(scope.as_ref()),
            batch,
            sink_projected,
        )
    };
    Ok(if adaptive {
        stream.map_batches_adaptive(map, record)
    } else {
        stream.map_batches(map, record)
    })
}

/// The terminal `RETURN`'s own projection facts as one borrowed bundle —
/// the classification ([`classed`]'s one construction, its item list the
/// class's own), the scope it runs under, and the clause list its
/// column announcement reads — so the streaming terminal's signature
/// names the facts instead of carrying eight positionals.
pub(crate) struct TerminalProjection<'a> {
    pub(crate) class: ProjectionClass<'a>,
    pub(crate) scope: Scope<'a>,
    pub(crate) clauses: &'a [Clause],
}

/// The terminal `RETURN`'s streaming form (ADR-0682): pull the input one
/// bounded batch at a time, project it, and hand the result cells to the
/// consumer instead of landing them in the part's `Vec<Row>`. The pull is
/// the back-pressure — the next batch is pulled only after the consumer
/// returns — and a consumer answering [`BatchFlow::Stop`] stops the stream
/// and cancels the statement (`Error::Cancelled`, `"query cancelled"`).
///
/// Only the map-each-row shape reaches here (the dispatcher's gate): no
/// aggregation, `DISTINCT`, `ORDER BY`, `SKIP` or `LIMIT`, so each batch
/// projects independently of every other. The columns are announced once,
/// with the first batch — a `RETURN *` learns them from its first row (the
/// star-excluded VALUE bindings never join them), so they cannot go out
/// earlier — or alone when the answer is empty. The returned result
/// carries the columns and the view's own stats but no rows: the consumer
/// has them.
pub(crate) fn stream_terminal_return(
    ctx: ExecCtx<'_>,
    mut stream: RowStream<'_>,
    sink: &mut StreamSink<'_>,
    terminal: &TerminalProjection<'_>,
    rows_from: RowSource,
) -> Result<QueryResult> {
    let graph = ctx.graph;
    let TerminalProjection {
        class,
        scope,
        clauses,
    } = terminal;
    let announce = |sink: &mut StreamSink<'_>, rows: &[Row]| -> Result<Vec<String>> {
        let announced =
            projection_result_columns(graph, class.fields.items, rows, clauses, *scope)?;
        sink.columns(&announced)?;
        Ok(announced)
    };
    let mut columns: Option<Vec<String>> = None;
    while let Some(batch) = stream.next_batch()? {
        let batch = batch.into_vec();
        let input = match rows_from {
            RowSource::Bindings => ProjectionInput::Feed(RowFeed::Held(RowStream::held(batch))),
            RowSource::SinkProjected => ProjectionInput::SinkProjected(batch),
            RowSource::SinkLanded(_) => {
                return Err(Error::internal(
                    "a landed sink reached the streaming terminal",
                ))
            }
        };
        let mut rows = project_classed(ctx, class, input, true, scope.import_row())?;
        let announced = match columns.take() {
            Some(announced) => announced,
            None => announce(sink, &rows)?,
        };
        let cells = materialize_rows_strict(&mut rows, &announced)?;
        columns = Some(announced);
        // ADR-0691: the streamed cells cross the same expansion check the
        // materialized result does, one batch at a time (a batch's memo
        // lives only while the batch does).
        graph.check_result_expansion(&cells)?;
        match sink.batch_step(cells)? {
            SinkStep::Continue => {}
            SinkStep::CapReached => {
                // Engine row cap reached (ADR-1044): stop pulling from the
                // input stream and finish cleanly with the rows delivered so far.
                stream.stop()?;
                break;
            }
            SinkStep::Cancelled => {
                // The consumer's early exit is the stream's: stop the walk
                // (a completing source still runs out its own work), then
                // cancel the statement.
                stream.stop()?;
                return Err(Error::cancelled());
            }
        }
    }
    let columns = match columns {
        Some(columns) => columns,
        // An empty answer still announces its columns once.
        None => announce(sink, &[])?,
    };
    Ok(QueryResult::intermediate(
        columns,
        Vec::new(),
        graph.stats(),
    ))
}

/// Whether a projection only maps rows: no aggregation, `DISTINCT`,
/// `ORDER BY`, `SKIP` or `LIMIT`, so each input row yields at most one
/// output row independent of every other and the clause can run on a stream
/// of bounded batches (a `WHERE` filters per row and streams). The
/// complement — the breakers — keep the held path.
pub(crate) fn maps_each_row(fields: &ProjectionFields<'_>) -> bool {
    !fields.distinct
        && fields.group_by.is_infer()
        && fields.order.is_empty()
        && fields.skip.is_none()
        && fields.limit.is_none()
        && !fields.items_aggregate()
        && !fields.subclause_aggregates()
}

/// The next clause's projection fields and decided shape, when it is a
/// `WITH`/`RETURN` at all — the prologue the `MATCH` fold predicate reads.
/// A shape [`ProjectionShape::decide`] rejects yields `None`: the clause
/// never folds a feed, and the projection itself fails closed at the same
/// decision when the clause reaches it.
fn next_fold_shape<'a>(
    next: Option<&'a Clause>,
) -> Option<(ProjectionFields<'a>, ProjectionShape)> {
    let fields = next.and_then(ProjectionFields::from_clause)?;
    let shape = ProjectionShape::decide(&fields).ok()?;
    Some((fields, shape))
}

/// The fold pair when the clause after a `MATCH` consumes its rows as a
/// stream (a `WITH`/`RETURN` whose projection folds an aggregation as rows
/// arrive — [`ProjectionShape::streams`]): the one derivation both readers
/// take, [`streams_into_projection`]'s answer and [`open_match_fold`]'s
/// fields for the class.
fn folding_shape(next: Option<&Clause>) -> Option<(ProjectionFields<'_>, ProjectionShape)> {
    next_fold_shape(next).filter(|(_, shape)| shape.streams())
}

/// Whether the clause after a `MATCH` consumes its rows as a stream. Every
/// other follower takes the rows as a held vector, as ever.
pub(crate) fn streams_into_projection(next: Option<&Clause>) -> bool {
    folding_shape(next).is_some()
}

/// Open the aggregation a streamed `MATCH` folds into, for the
/// `WITH`/`RETURN` whose shape [`ProjectionShape::streams`] accepts: the
/// plan [`project_rows`] would have built from the collected rows, minus
/// the rows. The parked-key plan is the class's own
/// ([`ProjectionClass::order_keys`]) — one construction, read here. The
/// import scope is an owned snapshot of the clause loop's working scope:
/// the fold outlives the loop iteration, so a borrow would pin the scope
/// the loop's WITH-boundary advance mutates. The whole subclause bundle
/// is the class's own derivation ([`ProjectionClass::group_subclauses`]),
/// never a hand-built literal beside it.
fn open_fold<'a>(
    graph: &ExecGraph<'_>,
    class: &'a ProjectionClass<'a>,
    params: &'a BTreeMap<String, Value>,
    import_scope: Option<std::borrow::Cow<'a, Row>>,
) -> Result<Aggregation<'a>> {
    Aggregation::open(
        graph,
        &[],
        class.fields.items,
        class.fields.group_by,
        params,
        class.group_subclauses(import_scope),
    )
}

/// The fold an uncapped `MATCH` streams into when the clause after it
/// aggregates (`next`), `None` when it does not stream. `class_slot` belongs
/// exclusively to `next` (indexed by its clause position in the query part)
/// and keeps the classification alive for the fold's borrow.
pub(crate) fn open_match_fold<'a>(
    graph: &ExecGraph<'_>,
    next: Option<&'a Clause>,
    class_slot: &'a OnceCell<ProjectionClass<'a>>,
    params: &'a BTreeMap<String, Value>,
    scope: Scope<'_>,
    empty_keyless_agg: EmptyKeylessAgg,
) -> Result<Option<MatchFold<'a>>> {
    let Some((fields, shape)) = folding_shape(next) else {
        return Ok(None);
    };
    // The shape `folding_shape` decided rides the class construction —
    // the one decision, never re-decided (and never re-failed) inside.
    let class = class_slot
        .get_or_init(|| classed_with_shape(graph, &fields, shape, scope, empty_keyless_agg));
    let import_scope = scope
        .import_row()
        .map(|row| std::borrow::Cow::Owned(row.clone()));
    open_fold(graph, class, params, import_scope)
        .map(|aggregation| Some(MatchFold::new(aggregation)))
}

/// The projection's payload-inflation policy: identity, a materializing
/// refresh through the projection's one cache, or — over a feed that still
/// writes entity state (ADR-0859) — the deferral of either until the feed
/// is spent. One value carries both the per-value policy and what the
/// post-projection row sweep does, so the two cannot disagree.
enum Refresh<'a> {
    Identity,
    Materialize(&'a mut MaterializeCache),
    /// Values land as they are; the sweep settles the rows once every
    /// pending write has run, then inflates them when the deferred policy
    /// materializes.
    Deferred {
        settle: Settle<'a>,
        cache: Option<&'a mut MaterializeCache>,
    },
}

impl<'a> Refresh<'a> {
    /// Defer the policy when the feed owes its rows a settle
    /// ([`RowStream::settle_due`]): the values a pending write still
    /// changes are refreshed once, after the feed is spent.
    fn defer_for(&mut self, settle: Settle<'a>) {
        if !settle.is_due() {
            return;
        }
        let cache = match std::mem::replace(self, Refresh::Identity) {
            Refresh::Identity => None,
            Refresh::Materialize(cache) => Some(cache),
            Refresh::Deferred { cache, .. } => cache,
        };
        *self = Refresh::Deferred { settle, cache };
    }

    /// The policy applied to one value.
    fn apply(&mut self, graph: &ExecGraph<'_>, value: Value) -> Value {
        match self {
            Refresh::Identity | Refresh::Deferred { .. } => value,
            Refresh::Materialize(cache) => graph.materialize_cached(value, cache),
        }
    }

    /// What a landing still owes its rows once the feed is spent: the
    /// deferred sweep, nothing for a policy applied per value.
    fn after_landing(&mut self, graph: &ExecGraph<'_>, rows: &mut [Row]) {
        if matches!(self, Refresh::Deferred { .. }) {
            self.rows(graph, rows);
        }
    }

    /// The post-projection sweep: refresh every visible column of every row.
    /// The parked `__ord*` sort keys keep the values the group or sink
    /// produced — they are compared, not returned, so they are not inflation
    /// surface. A deferred policy first re-reads the rows' bound entities.
    fn rows(&mut self, graph: &ExecGraph<'_>, rows: &mut [Row]) {
        let cache = match self {
            Refresh::Identity => return,
            Refresh::Materialize(cache) => cache,
            Refresh::Deferred { settle, cache } => {
                settle.rows(rows);
                match cache {
                    Some(cache) => cache,
                    None => return,
                }
            }
        };
        for row in rows {
            for (key, value) in row.iter_mut() {
                if !graph.is_internal_key(key) {
                    let taken = std::mem::replace(value, Value::Null);
                    *value = graph.materialize_cached(taken, cache);
                }
            }
        }
    }
}

/// Where a `RETURN`/`WITH` projection's incoming rows come from, as the
/// dispatcher's loop carries it between clauses. The sink's caller is the
/// only authority for the projected case: a row carries no marker a user
/// alias could forge, and an ordinary batch whose bindings happen to bind
/// every output name is still evaluated, not passed through. The
/// projection itself reads the decided [`ProjectionInput`], never this
/// flag.
#[derive(Clone, Copy)]
pub(crate) enum RowSource {
    /// Bindings the projection must evaluate its items against.
    Bindings,
    /// The match sink already evaluated this clause's items on every row
    /// (their columns plus the parked `__ord*` sort keys), so only the
    /// sort, page, DISTINCT, and column-extraction stages are left.
    SinkProjected,
    /// A bounded sink already landed these rows in the clause's own
    /// container; the carried facts say which tail stages it ran, so the
    /// projection adopts the landing instead of re-opening a container.
    SinkLanded(LandedTail),
}

/// The one input type of the projection: the rows it evaluates its items
/// against ([`RowFeed`]: held, generated or already folded), or the rows a
/// producer already projected — which owns them, so the sink shape can
/// never hold a generated or folded feed.
pub(crate) enum ProjectionInput<'a> {
    /// Bindings the projection evaluates its items against.
    Feed(RowFeed<'a>),
    /// The match sink's (or a grouped shortcut's) rows, already carrying
    /// this clause's columns plus the parked `__ord*` sort keys: only the
    /// sort, page, DISTINCT and column-extraction stages are left.
    SinkProjected(Vec<Row>),
    /// A bounded sink's landing: the rows in the clause's own container and
    /// the tail stages it already ran.
    SinkLanded(Landed),
}

impl ProjectionInput<'_> {
    /// The rows already in hand, for the decisions that read the row shape
    /// before the walk starts.
    fn probe(&self) -> &[Row] {
        match self {
            Self::Feed(feed) => feed.probe(),
            Self::SinkProjected(rows) => rows,
            Self::SinkLanded(landed) => &landed.rows,
        }
    }

    /// Finish this input when the clause abandons it — a `LIMIT 0` answers
    /// no rows, but it must not cancel the input's own work: a completing
    /// stream (`CALL { … } IN TRANSACTIONS`) runs its remaining batches —
    /// and reports its PROFILE facts — on `stop`, never on drop. The rule
    /// lives on the input type, so a new input kind states its own contract
    /// instead of inheriting "nothing to finish" by silence.
    fn complete(&mut self) -> Result<()> {
        // Exhaustive: every kind names its own answer, so a new input kind
        // fails to compile until it states one.
        match self {
            Self::Feed(RowFeed::Held(stream)) => stream.stop(),
            Self::Feed(RowFeed::Folded(_)) | Self::SinkProjected(_) | Self::SinkLanded(_) => Ok(()),
        }
    }

    /// The reservation the row table this input hands over owes the pool —
    /// the one home of the handoff policy [`prepare_input`] bills at every
    /// exit, read once the input has settled (after the collected
    /// materialize and page, never mid-pipeline). Rows the input itself
    /// holds are reserved here and released when its stage ends; rows
    /// owned elsewhere reserve nothing: a folded feed is priced where it
    /// was built, a generated feed by its producer, and the aggregating
    /// shape's collected rows by its own `InputBill` (InputBill's measure
    /// is the same row walk — a second reservation here would price one
    /// container twice and refuse statements whose real footprint fits
    /// the pool).
    fn reservation(
        &self,
        class: &ProjectionClass<'_>,
    ) -> Result<relate_core::tokens::WorkspaceCharge> {
        match self {
            // A folded feed's rows are priced where the feed was built.
            Self::Feed(RowFeed::Folded(_)) => Ok(relate_core::tokens::WorkspaceCharge::empty()),
            // A generated feed's rows are priced by its producer (its
            // probe is empty, so the buffer charge would be a no-op —
            // stated, not relied on).
            Self::Feed(RowFeed::Held(stream)) if !stream.is_held() => {
                Ok(relate_core::tokens::WorkspaceCharge::empty())
            }
            // The aggregating shape's own input bill reserves its
            // collected rows and releases them per landing.
            _ if matches!(class.shape, ProjectionShape::Aggregate { .. }) => {
                Ok(relate_core::tokens::WorkspaceCharge::empty())
            }
            // Every other input holds its rows for as long as it holds
            // them: the one reservation of the row table it carries.
            settled => crate::workspace::charge_row_buffer(settled.probe()),
        }
    }
}

pub(crate) fn project_rows(
    ctx: ExecCtx<'_>,
    input: ProjectionInput<'_>,
    fields: &ProjectionFields<'_>,
    inflate: bool,
    scope: Scope<'_>,
    empty_keyless_agg: EmptyKeylessAgg,
) -> Result<Vec<Row>> {
    let ExecCtx { graph, .. } = ctx;
    let class = classed(graph, fields, scope, empty_keyless_agg)?;
    project_classed(ctx, &class, input, inflate, scope.import_row())
}

/// One projection's borrowed runtime facts — the runtime twin of
/// [`ProjectionFields`]: the graph view, the parameters, the
/// classification, the scope row the subclause policies read, the
/// refresh policy, and the resolved page bounds, opened once per
/// projection ([`project_classed`]) and handed whole to the merge seams
/// so each names what it reads instead of taking the same six facts
/// positionally.
struct ProjectionRun<'a> {
    graph: &'a ExecGraph<'a>,
    params: &'a BTreeMap<String, Value>,
    class: &'a ProjectionClass<'a>,
    scope: Option<&'a Row>,
    refresh: Refresh<'a>,
    bounds: PageBounds,
}

/// [`project_rows`] over the caller's already-built classification — for
/// the grouped finishes, which park their folded rows through the class's
/// own parked-key plan ([`ProjectionClass::order_keys`]) before handing
/// them over, so one plan both writes and reads the parked columns and no
/// caller re-derives the plan the projection is about to build anyway.
/// The scope here is the bindings row the subclause policies read (the
/// star exclusion is the class's own).
pub(super) fn project_classed(
    ctx: ExecCtx<'_>,
    class: &ProjectionClass<'_>,
    mut input: ProjectionInput<'_>,
    inflate: bool,
    scope: Option<&Row>,
) -> Result<Vec<Row>> {
    let ExecCtx { graph, params, .. } = ctx;
    let mut cache = MaterializeCache::default();
    let mut run = ProjectionRun {
        graph,
        params,
        class,
        scope,
        refresh: if inflate {
            Refresh::Materialize(&mut cache)
        } else {
            Refresh::Identity
        },
        bounds: class.page_bounds(graph, params)?,
    };
    if run.bounds.answers_nothing() {
        input.complete()?;
        return Ok(Vec::new());
    }
    let (input, _input_charge) = prepare_input(input, run.class, run.bounds)?;
    let landed = merge_rows(&mut run, input)?;
    landed.finish(run.graph, run.params, run.class, run.bounds)
}

/// The merge dispatch: which path turns the prepared input into the
/// projection's landed rows. One dispatch over both facts — the input's
/// kind and the clause's shape — so a pre-projected input has to say what
/// it means for every shape, and a shape added later cannot inherit the
/// pass-through by accident.
fn merge_rows<'r, 'f: 'r>(
    run: &mut ProjectionRun<'r>,
    input: ProjectionInput<'f>,
) -> Result<Landed> {
    match (input, run.class.shape) {
        (ProjectionInput::SinkProjected(mut rows), ProjectionShape::Plain) => {
            run.refresh.rows(run.graph, &mut rows);
            adopt_rows(run.graph, run.class, run.bounds, rows)
        }
        (ProjectionInput::SinkLanded(mut landed), ProjectionShape::Plain) => {
            run.refresh.rows(run.graph, &mut landed.rows);
            Ok(landed)
        }
        (ProjectionInput::SinkProjected(_) | ProjectionInput::SinkLanded(_), _) => Err(
            Error::internal("a pre-projected feed reached a shape the sink never projects"),
        ),
        (ProjectionInput::Feed(RowFeed::Held(stream)), ProjectionShape::Star) => {
            star_rows(run, stream)
        }
        (ProjectionInput::Feed(feed), ProjectionShape::Aggregate { .. }) => {
            Ok(LandedTail::untouched().into_landed(aggregate_rows(run, feed)?))
        }
        (ProjectionInput::Feed(RowFeed::Held(stream)), ProjectionShape::Plain) => {
            plain_rows(run, stream)
        }
        (
            ProjectionInput::Feed(RowFeed::Folded(_)),
            ProjectionShape::Star | ProjectionShape::Plain,
        ) => Err(Error::internal(
            "a folded feed reached a shape that cannot finish it",
        )),
    }
}

/// The input as the merge paths consume it — the pipeline's
/// materialization stage: a collected row vector, or — when the projection
/// folds a generated feed ([`ProjectionClass::folds_feed`]: the
/// aggregation, any non-aggregating projection including unlimited
/// `ORDER BY` streamed through `land_feed`, the ordered window over its
/// once-resolved bounds, a pass-through, or a DISTINCT first-seen pass) —
/// the rows still flowing. Any feed that cannot fold (an `Aggregate {
/// star: true }` projection) is collected here under the one retaining
/// charge, and the eager pre-projection page applies at this stage, so a
/// `LIMIT 1` must not evaluate a later row whose projection raises an
/// error. The charge is the container's own reservation
/// ([`crate::workspace::charge_row_buffer`]): the rows it holds for as long
/// as it holds them — a streamed feed's rows belong to its producer and are
/// priced there, so that probe is empty and the reservation is a no-op.
fn prepare_input<'a>(
    input: ProjectionInput<'a>,
    class: &ProjectionClass<'_>,
    bounds: PageBounds,
) -> Result<(ProjectionInput<'a>, relate_core::tokens::WorkspaceCharge)> {
    // One exhaustive dispatch: every input kind states its own handoff, so
    // a new kind fails to compile until it states one. The stream forms
    // stay streams — a generated stream for the shapes that fold it as
    // rows arrive ([`ProjectionClass::folds_feed`]): the window's `land`
    // is a per-row fold, every row is evaluated to compare it, so the
    // producer is never materialized on those shapes; a folded feed is
    // already the producer's state, priced where it was built. Everything
    // else is collected: a pre-projected input stays pre-projected, every
    // collected feed becomes held rows.
    let (rows, wrap): (Vec<Row>, Rewrap<'a>) = match input {
        // A bounded sink's landing is already the clause's answer page (or
        // first-seen set); it carries its own facts and pages itself.
        ProjectionInput::SinkLanded(landed) => {
            let input = ProjectionInput::SinkLanded(landed);
            let charge = input.reservation(class)?;
            return Ok((input, charge));
        }
        ProjectionInput::SinkProjected(rows) => (rows, ProjectionInput::SinkProjected),
        ProjectionInput::Feed(RowFeed::Folded(folded)) => {
            let input = ProjectionInput::Feed(RowFeed::Folded(folded));
            let charge = input.reservation(class)?;
            return Ok((input, charge));
        }
        ProjectionInput::Feed(RowFeed::Held(stream)) if class.folds_feed() && !stream.is_held() => {
            // A streamed feed stays a stream — the guard already excluded
            // the held container (the one source whose probe is
            // non-empty) — and the reservation policy states where its
            // rows are priced.
            let input = ProjectionInput::Feed(RowFeed::Held(stream));
            let charge = input.reservation(class)?;
            return Ok((input, charge));
        }
        // The generator's own materializing form — the one place a feed
        // that cannot fold becomes rows, so its charge cannot drift from
        // the one the clause arm pays.
        ProjectionInput::Feed(RowFeed::Held(stream)) => (stream.materialize()?, held_input),
    };
    // The eager shape pages here, on the clause's one resolved bounds;
    // every other shape leaves the page to the finish tail.
    let input = wrap(if class.eager_paged {
        page(rows, bounds)
    } else {
        rows
    });
    // Every exit bills the same one policy: the input's own reservation,
    // read once the input has settled.
    let charge = input.reservation(class)?;
    Ok((input, charge))
}

/// How collected rows are handed back as the projection's input.
type Rewrap<'a> = fn(Vec<Row>) -> ProjectionInput<'a>;

/// Collected rows as the projection's feed input.
fn held_input(rows: Vec<Row>) -> ProjectionInput<'static> {
    ProjectionInput::Feed(RowFeed::Held(RowStream::held(rows)))
}

/// Project one batch of a `WITH` under its scope — the one spelling the
/// streaming `WITH` ([`stream_with`]) and the streaming chain's `WITH`
/// stage (`match_chain`) share: publish the scope's VALUE frame for the
/// batch's projection, project the held batch under the scope's
/// bindings row, then re-attach the scope's bindings
/// ([`super::scope::carry_scope_bindings`]). The class carries the star exclusion;
/// the frame publishes from the scope the caller hands — the one
/// authority — never the class's classification-time snapshot of it.
pub(super) fn project_scoped_batch(
    ctx: ExecCtx<'_>,
    class: &ProjectionClass<'_>,
    scope: Scope<'_>,
    batch: Vec<Row>,
    sink_projected: bool,
) -> Result<Vec<Row>> {
    let _guard = scope.publish(ctx.graph);
    let input = if sink_projected {
        ProjectionInput::SinkProjected(batch)
    } else {
        ProjectionInput::Feed(RowFeed::Held(RowStream::held(batch)))
    };
    let mut rows = project_classed(ctx, class, input, false, scope.import_row())?;
    scope.carry_into(&mut rows);
    Ok(rows)
}

/// The `RETURN *` mode: the visible incoming bindings plus the explicit
/// items, with every output row charged as it lands. The kept set is
/// [`keep_bindings`]'s walk — unused when the class's exclusion is
/// empty, which [`star_keeps_binding`]'s first disjunct already answers
/// (an unexcluded binding survives `*` unconditionally), the one home
/// of that fact.
fn star_rows<'r, 'f: 'r>(run: &mut ProjectionRun<'r>, stream: RowStream<'f>) -> Result<Landed> {
    let keep = keep_bindings(run.class, run.scope);
    let graph = run.graph;
    let params = run.params;
    let class = run.class;
    land_projected(run, stream, move |refresh, row| {
        star_output_row(graph, params, class, &keep, refresh, row)
    })
}

/// The `*` shape's row assembly: the visible incoming bindings plus the
/// explicit items — a star-excluded VALUE binding stays only when the kept
/// set still names it ([`star_keeps_binding`], the one star-row keep
/// relation). Shared by the collected landing ([`star_rows`]) and the
/// pass-through page fold ([`land_feed`]).
fn star_output_row(
    graph: &ExecGraph<'_>,
    params: &BTreeMap<String, Value>,
    class: &ProjectionClass<'_>,
    keep: &HashSet<String>,
    refresh: &mut Refresh<'_>,
    r: Row,
) -> Result<Row> {
    let mut n = Row::new();
    for (k, v) in &r {
        if !graph.is_internal_key(k) && star_keeps_binding(k, &class.star_excluded, keep) {
            n.insert(k.clone(), refresh.apply(graph, v.clone()));
        }
    }
    carry_position_keys(&r, &mut n);
    for (name, slot) in class.value_items() {
        let value = slot.eval(graph, &r, params)?;
        n.insert(name.clone(), refresh.apply(graph, value));
    }
    drop(r);
    Ok(n)
}

/// The aggregation mode: HAVING (the aggregate-call WHERE) is evaluated per
/// group inside the aggregation, and the group rows were charged in the
/// emission loop. The clause's items, grouping keys, parked-key plan and
/// HAVING predicate are the classification's own — read from it, never
/// handed back as loose parameters.
fn aggregate_rows<'r, 'f: 'r>(run: &mut ProjectionRun<'r>, feed: RowFeed<'f>) -> Result<Vec<Row>> {
    let mut agg = match feed {
        RowFeed::Folded(aggregation) => aggregation.finish(run.graph)?,
        RowFeed::Held(stream) => {
            // The fold drains the feed, so every pending write has landed
            // by the time the sweep below runs.
            run.refresh.defer_for(stream.settle_due());
            aggregate_ex(
                run.graph,
                stream,
                run.class.fields.items,
                run.class.fields.group_by,
                run.params,
                run.class
                    .group_subclauses(run.scope.map(std::borrow::Cow::Borrowed)),
            )?
        }
    };
    run.refresh.rows(run.graph, &mut agg);
    Ok(agg)
}

/// The one landing for the row-assembly shapes: the run's facts unpacked
/// into [`land_feed`] over a builder closure that delegates to the shape's
/// own row assembly ([`star_output_row`], [`plain_output_row`]).
///
/// A feed whose pulls still write entity state (ADR-0859: a `SET`'s
/// barrier the projection streams over) lands its rows under the deferred
/// policy ([`Refresh::Deferred`]) and, once the feed is spent or stopped,
/// re-reads their bound entities and only then inflates them, so a returned
/// or carried entity is the state serial clause order leaves, not the one
/// its own batch left, while the feed keeps streaming into the page.
fn land_projected<'r, 'f: 'r>(
    run: &mut ProjectionRun<'r>,
    stream: RowStream<'f>,
    mut build: impl FnMut(&mut Refresh<'_>, Row) -> Result<Row>,
) -> Result<Landed> {
    let graph = run.graph;
    let params = run.params;
    let class = run.class;
    let bounds = run.bounds;
    // A feed that owes a settle defers the refresh past its last write
    // batch ([`Refresh::defer_for`]).
    run.refresh.defer_for(stream.settle_due());
    let refresh = &mut run.refresh;
    let built = move |row| build(refresh, row);
    let mut landed = land_feed(graph, params, class, bounds, stream, built)?;
    run.refresh.after_landing(graph, &mut landed.rows);
    Ok(landed)
}

/// The plain projection mode: each item over the incoming row, the kept
/// bindings the subclauses may name, then the parked order keys. Precomputes
/// `RowNames` once before the row loop so each row builds with
/// `Row::from_names` and `Vec::with_capacity` without per-row string clones
/// or `RowSchema::appended` locks.
fn plain_rows<'r, 'f: 'r>(run: &mut ProjectionRun<'r>, stream: RowStream<'f>) -> Result<Landed> {
    let mut keep = keep_bindings(run.class, run.scope);
    let fast_schema = (!has_duplicate_names(&run.class.out_names)
        && !run
            .class
            .out_names
            .iter()
            .any(|name| POSITION_KEYS.contains(&name.as_str())))
    .then(|| {
        keep.retain(|name| !run.class.out_names.iter().any(|out| out == name));
        RowNames::new(&run.class.out_names)
    });
    let graph = run.graph;
    let params = run.params;
    let class = run.class;
    land_projected(run, stream, move |refresh, row| {
        plain_output_row(
            graph,
            params,
            class,
            fast_schema.as_ref(),
            &keep,
            refresh,
            row,
        )
    })
}

/// The bindings a plain projection keeps from its incoming row: the ones a
/// `WITH` filter or an `ORDER BY` key may name though the projection does
/// not produce them — and, for a `DISTINCT` under a scope, the scope's own
/// bindings those expressions name. The `distinct` fact selects the
/// accumulation policy once, before the single pass over the subclause
/// expressions — never re-tested inside it.
fn keep_bindings(class: &ProjectionClass<'_>, scope: Option<&Row>) -> HashSet<String> {
    if class.fields.distinct {
        let mut keep = HashSet::new();
        let mut all_vars = HashSet::new();
        for expr in class
            .plain_where()
            .into_iter()
            .chain(class.order_keys.exprs())
        {
            expr_row_vars(expr, &mut keep);
            expr_vars(expr, &mut all_vars);
        }
        keep.extend(
            all_vars
                .into_iter()
                .filter(|name| scope.is_some_and(|s| s.contains_key(name))),
        );
        keep
    } else {
        let mut keep = HashSet::new();
        for expr in class
            .plain_where()
            .into_iter()
            .chain(class.order_keys.exprs())
        {
            expr_vars(expr, &mut keep);
        }
        keep
    }
}

/// The plain shape's row assembly: the item values first, against the
/// incoming row, then the kept bindings, then the items over them — the
/// projected row a key is evaluated against. Shared by the collected
/// landing ([`plain_rows`]) and the pass-through page fold
/// ([`land_feed`]).
fn plain_output_row(
    graph: &ExecGraph<'_>,
    params: &BTreeMap<String, Value>,
    class: &ProjectionClass<'_>,
    fast_schema: Option<&RowNames>,
    keep: &HashSet<String>,
    refresh: &mut Refresh<'_>,
    mut row: Row,
) -> Result<Row> {
    if let Some(schema) = fast_schema {
        let mut values = Vec::with_capacity(class.out_names.len());
        for (_, slot) in class.value_items() {
            let val = slot.eval(graph, &row, params)?;
            values.push(refresh.apply(graph, val));
        }
        let mut row2 = Row::from_names(schema, values);
        carry_position_keys(&row, &mut row2);
        if !keep.is_empty() {
            for (name, value) in row.iter_mut() {
                if keep.contains(name.as_str()) {
                    row2.insert_name(name, std::mem::replace(value, Value::Null));
                }
            }
        }
        drop(row);
        return Ok(row2);
    }
    // Reserved to the item count: `collect::<Result<Vec<_>>>()` reports a
    // size hint of 0, and the first push would allocate spare slots the
    // ledger does not charge.
    let mut projected: Vec<(String, Value)> = Vec::with_capacity(class.out_names.len());
    for (name, slot) in class.value_items() {
        let val = slot.eval(graph, &row, params)?;
        projected.push((name.clone(), refresh.apply(graph, val)));
    }
    let mut row2 = Row::new();
    carry_position_keys(&row, &mut row2);
    if !keep.is_empty() {
        for (name, value) in row.iter_mut() {
            if keep.contains(name.as_str()) {
                row2.insert(name.clone(), std::mem::replace(value, Value::Null));
            }
        }
    }
    for (name, value) in projected {
        row2.insert(name, value);
    }
    // The source row is spent — its kept bindings moved, the rest dropped —
    // so the built row's values are the output container's own and
    // `owned_heap` sees their real ownership: a projected variable read is
    // a clone that shared the source row's `Arc` while it lived, and
    // charging before the drop would skip its payload.
    drop(row);
    Ok(row2)
}

#[cfg(test)]
#[path = "project_refresh_tests.rs"]
mod refresh_tests;

#[cfg(test)]
#[path = "project_maps_each_row_tests.rs"]
mod maps_each_row_tests;

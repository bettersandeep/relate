//! The bounded sinks a `MATCH`'s rows fold into as they are emitted
//! (ADR-0555 §3, ADR-0660): the ordered top-k window of a following
//! `ORDER BY … LIMIT`, the pass-through page of a following named
//! `DISTINCT` (first-seen gate, page, then the trailing plain `WHERE` on the
//! answered page), or the count-only sink of a provably empty page or a
//! `FINISH`-discarded run. One type
//! over the projection's one landing container policy — the container owns
//! the selection, the seen-set keying, the page and the charge; the sink
//! supplies the sink projection and the charge for a rung's finished
//! container.
//!
//! The admission ([`open_sink`]) reads the clause's fields, shape and
//! bounds once, claims the part's classification slot only on the accepting
//! path, and declines every shape whose bounded form the projection's own
//! path owns.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;

use relate_core::{Result, Value};
use relate_ir::Clause;

use crate::ctx::ExecCtx;
use crate::eval::page_bounds_are_row_invariant;
use crate::exec::order_basis::OrderBasis;
use crate::overlay::ExecGraph;
use crate::row::Row;

use super::classification::{
    may_cut, streams_distinct, ProjectionClass, ProjectionFields, ProjectionShape,
};
use super::match_chain::{Landing, LandingKind};
use super::match_clause::charge_and_fold;
use super::pattern_policies::RowFold;
use super::post_merge::{LandedTail, OutputContainer};
use super::project::{classed_with_shape, RowSource};
use super::scope::Scope;
use super::sink::{finish_match_row, sinkable_projection, SinkProjection};

/// A `MATCH`'s emitted rows folded straight into the projection's bounded
/// landing container. `projection` evaluates the following clause's items
/// per row (or keys candidates ahead of projection on a top-k window).
pub(crate) struct BoundedSink<'a> {
    container: RefCell<OutputContainer<'a, 'a>>,
    projection: SinkProjection<'a>,
    params: &'a BTreeMap<String, Value>,
    offered: Cell<u64>,
}

impl<'a> BoundedSink<'a> {
    /// The sink over the admission's own container — the constructor the
    /// admission calls, never a kind it re-derives. The tail is the
    /// container's own answer ([`OutputContainer::tail`]).
    fn open(
        container: OutputContainer<'a, 'a>,
        projection: SinkProjection<'a>,
        params: &'a BTreeMap<String, Value>,
    ) -> Self {
        Self {
            container: RefCell::new(container),
            projection,
            params,
            offered: Cell::new(0),
        }
    }

    /// The sink's landing — the container's rows and the tail facts it ran,
    /// schemas shared — beside the number of rows the producer offered it.
    pub(crate) fn finish(self) -> Landing<'a> {
        let container = self.container.into_inner();
        let tail = container.tail();
        let mut rows = container.finish();
        Row::share_schemas(&mut rows);
        Landing {
            offered: self.offered.get(),
            consumed: 0,
            kind: LandingKind::Rows {
                rows,
                source: RowSource::SinkLanded(tail),
            },
        }
    }

    /// The live container's charged bytes (the PROFILE terminal-retention
    /// fact, read before the landing leaves the run).
    pub(crate) fn retained_bytes(&self) -> u64 {
        self.container.borrow().retained_bytes()
    }
}

impl RowFold for BoundedSink<'_> {
    /// A rung's finished container headed to the sink is retained while it
    /// is folded: charge it first, as a stage does, so a kernel-built
    /// container cannot ride the pool uncharged and make the sink's bounded
    /// state the only figure the cap sees.
    fn offer_container(&self, graph: &ExecGraph<'_>, rows: Vec<Row>) -> Result<()> {
        charge_and_fold(self, graph, rows)
    }

    fn window_basis(&self) -> Option<OrderBasis> {
        let container = self.container.borrow();
        if !container.is_window() {
            return None;
        }
        let basis = self.projection.basis()?.clone();
        // A nearest basis narrows the stream to the window's own bound, which
        // only an untouched window can state.
        match basis {
            OrderBasis::Nearest { .. } => Some(basis.with_keep(container.window_keep()?)),
            other => Some(other),
        }
    }

    fn order_saturated(&self) -> bool {
        self.container.borrow().window_is_full()
    }

    fn page_bound(&self) -> Option<usize> {
        self.container.borrow().page_bound()
    }

    fn dense_skip_budget(&self) -> usize {
        self.container.borrow().skip_budget()
    }

    fn claim_dense_skip(&self, available: usize) -> usize {
        self.container.borrow_mut().jump_skip(available)
    }

    fn offer(&self, graph: &ExecGraph<'_>, row: Row) -> Result<()> {
        self.offered.set(self.offered.get() + 1);
        // The page's own state says it is satisfied; later rows are
        // counted and never projected.
        if self.container.borrow().is_full() {
            return Ok(());
        }
        let projection = &self.projection;
        let mut container = self.container.borrow_mut();
        // A window keys the candidate first and projects it only when it
        // enters: the other 99,9xx candidates of a large scan cost their keys.
        if container.is_window() && projection.keys_before_projection(graph, &row) {
            return container.land_keyed(
                graph,
                self.params,
                |keys| projection.fill_key_values(graph, &row, self.params, keys),
                |keys| projection.row_with_keys(graph, &row, keys, self.params),
            );
        }
        let row = finish_match_row(graph, &row, projection, self.params)?;
        container.land(graph, self.params, row)
    }
}

/// The count-only sink for an answer that needs no rows — a provably empty
/// page (`LIMIT 0`) or a run whose rows a `FINISH` discards: it counts
/// what it is offered and stores nothing — no container, no projection,
/// no keying.
pub(crate) struct CountingSink {
    offered: Cell<u64>,
}

impl CountingSink {
    fn new() -> Self {
        Self {
            offered: Cell::new(0),
        }
    }

    fn finish(self) -> Landing<'static> {
        Landing {
            offered: self.offered.get(),
            consumed: 0,
            kind: LandingKind::Rows {
                rows: Vec::new(),
                // Nothing ran on zero rows: the type's own untouched tail.
                source: RowSource::SinkLanded(LandedTail::untouched()),
            },
        }
    }
}

impl RowFold for CountingSink {
    fn offer(&self, _: &ExecGraph<'_>, _: Row) -> Result<()> {
        self.offered.set(self.offered.get() + 1);
        Ok(())
    }

    /// The count-only sink still holds whatever a rung hands it while it
    /// counts: the canonical charge-then-fold covers it, and `offer`'s own
    /// increment counts the rows.
    fn offer_container(&self, graph: &ExecGraph<'_>, rows: Vec<Row>) -> Result<()> {
        charge_and_fold(self, graph, rows)
    }
}

/// The bounded sink the admission chose: a container fold, or the count-only
/// sink of an answer that needs no rows.
#[allow(clippy::large_enum_variant)]
pub(crate) enum Sink<'a> {
    Bounded(BoundedSink<'a>),
    Counting(CountingSink),
}

impl<'a> Sink<'a> {
    /// The count-only sink: a provably empty page, or a run whose rows a
    /// `FINISH` discards. Every row is still produced (so its errors raise)
    /// and none is retained.
    pub(crate) fn count_only() -> Self {
        Sink::Counting(CountingSink::new())
    }

    pub(crate) fn as_fold(&self) -> &dyn RowFold {
        match self {
            Sink::Bounded(sink) => sink,
            Sink::Counting(sink) => sink,
        }
    }

    pub(crate) fn finish(self) -> Landing<'a> {
        match self {
            Sink::Bounded(sink) => sink.finish(),
            Sink::Counting(sink) => sink.finish(),
        }
    }

    pub(crate) fn retained_bytes(&self) -> u64 {
        match self {
            Sink::Bounded(sink) => sink.retained_bytes(),
            Sink::Counting(_) => 0,
        }
    }
}

/// The bounded sink for the clause after a `MATCH` (or after a run's last
/// stage), when its shape has one: an `ORDER BY … LIMIT` over the top-k
/// window, a named `DISTINCT` over the pass-through page, or a provably
/// empty page over the count-only sink. `None` keeps the held path — no
/// bounded form, a non-plain shape, or page bounds that may resolve
/// differently at the projection.
///
/// `class_slot` belongs exclusively to `next` (indexed by its clause position
/// in the query part), so an earlier clause's sink never blocks a later one,
/// and a fallback arm for the same clause reuses the initialized class.
/// `projection` is taken only when a bounded sink is opened; declining leaves
/// it intact for the caller's fallback path.
pub(crate) fn open_sink<'a>(
    ctx: ExecCtx<'a>,
    next: &'a Clause,
    class_slot: &'a std::cell::OnceCell<ProjectionClass<'a>>,
    projection: &mut Option<SinkProjection<'a>>,
) -> Result<Option<Sink<'a>>> {
    let ExecCtx { graph, params, .. } = ctx;
    if projection.is_none() {
        return Ok(None);
    }
    let Some((fields, shape)) = sink_shape(next) else {
        return Ok(None);
    };
    // The class construction rides the one seam
    // ([`super::project::classed_with_shape`], threading the shape the
    // admission already decided) with no scope: the sink's landing facts
    // describe a named projection — the `*` shape declined by
    // [`sink_shape`] — so no VALUE scope's star exclusion applies to it.
    let class = class_slot.get_or_init(|| {
        classed_with_shape(
            graph,
            &fields,
            shape,
            Scope::None,
            super::aggregate::EmptyKeylessAgg::Identity,
        )
    });
    let bounds = class.page_bounds(graph, params)?;
    // A provably empty page needs no rows: the count-only sink, so no input
    // row is projected or keyed for an answer known to be empty.
    if bounds.answers_nothing() {
        return Ok(Some(Sink::count_only()));
    }
    // The page here is the named-`DISTINCT` form alone: the plain page's rows
    // are the projection path's. A window whose `SKIP + LIMIT` overflows
    // has no capacity and declines.
    let landing = match sink_form(&fields, shape) {
        Some(SinkForm::Window) => match class.window_keep(bounds) {
            Some(keep) => SinkLanding::Window(keep),
            None => return Ok(None),
        },
        Some(SinkForm::Page) => SinkLanding::Page,
        None => return Ok(None),
    };
    let container = match landing {
        SinkLanding::Window(keep) => OutputContainer::window(class, keep, bounds.skip),
        SinkLanding::Page => OutputContainer::page(graph, class, bounds)?,
    };
    let projection = projection.take().expect("checked Some on entry");
    Ok(Some(Sink::Bounded(BoundedSink::open(
        container, projection, params,
    ))))
}

/// The pre-class half of the sink admission, the one gate [`open_sink`]
/// and [`may_open_sink`] share: the clause's fields and shape when the
/// shape is a named projection (a `*` shape's rows key every visible
/// binding, which the merged pass owns) whose bounds resolve alike for
/// every row (a `rand()` limit is the held path's: the sink and the
/// projection must resolve one page). `None` declines.
pub(super) fn sink_shape(clause: &Clause) -> Option<(ProjectionFields<'_>, ProjectionShape)> {
    let fields = ProjectionFields::from_clause(clause)?;
    let shape = ProjectionShape::decide(&fields).ok()?;
    (shape.plain() && page_bounds_are_row_invariant(fields.skip, fields.limit))
        .then_some((fields, shape))
}

/// The bounded container a sink-admitted shape ([`sink_shape`]) lands in,
/// decided before any bound is evaluated — the one classifier
/// [`open_sink`] and [`may_open_sink`] share, so the static answer cannot
/// drift from the landing the sink opens: an `ORDER BY … LIMIT` window
/// ([`may_cut`]) or a first-seen `DISTINCT` page ([`streams_distinct`]).
/// The two are exclusive (`may_cut` declines `DISTINCT`).
fn sink_form(fields: &ProjectionFields<'_>, shape: ProjectionShape) -> Option<SinkForm> {
    if may_cut(fields) {
        Some(SinkForm::Window)
    } else if streams_distinct(fields, shape) {
        Some(SinkForm::Page)
    } else {
        None
    }
}

/// [`sink_form`]'s bounds-free answer: which container, before its
/// capacity is known.
enum SinkForm {
    Window,
    Page,
}

/// Static admission check for [`open_sink`], decided before the class exists
/// or any page bounds are evaluated: `true` when `next` is a sinkable named
/// projection ([`sink_shape`]) with a bounded [`sink_form`] (window or
/// first-seen `DISTINCT` page). At runtime [`open_sink`] may still return
/// `Ok(None)` if a window's `SKIP + LIMIT` overflows (`window_keep` returning
/// `None`), or open [`Sink::count_only`] if the resolved page is empty. A
/// streaming run keeps a last stage that would otherwise hand a collector
/// every row only when this (or [`super::match_cap::has_eager_page`]) holds.
pub(crate) fn may_open_sink(graph: &ExecGraph<'_>, next: &Clause) -> bool {
    sinkable_projection(graph, next).is_some()
        && sink_shape(next).is_some_and(|(fields, shape)| sink_form(&fields, shape).is_some())
}

/// The container the sink admission chose — the closed vocabulary the
/// decision settles into before the part's classification slot is claimed.
enum SinkLanding {
    Window(std::num::NonZeroUsize),
    Page,
}

//! The projection's post-merge pipeline: the landing container every
//! merge path hands its built rows to, the DISTINCT first-seen pass, and
//! the finish tail that pages the merged table — split from `project.rs`
//! (the same move that produced `order.rs`). The family now reads as
//! three: the merge paths stay in `project.rs`, the classification lives
//! in `classification.rs`, and the container and the tail live here.

use std::collections::BTreeMap;

use relate_core::{Result, Value};
use relate_ir::Expr;

use crate::eval::{eval, plain_where_holds};
use crate::overlay::{ExecGraph, RetainedTotal};
use crate::row::Row;

use super::classification::ProjectionClass;
use super::order::{park_order_keys, PageBounds, PageCursor};
use super::stream::RowStream;
use super::top_k::TopKWindow;

#[path = "post_merge_tail.rs"]
mod tail;

use tail::DistinctPass;

/// The merged rows and how they were landed — the rows beside the one
/// shape that says what the landing container already did to them. The
/// funnels report the container they built, so the tail reads what was
/// landed rather than re-deriving the window decision from the
/// classification.
pub(crate) struct Landed {
    pub(crate) rows: Vec<Row>,
    pub(crate) tail: LandedTail,
}

/// What the landing container already did: one shape, not three flags.
/// [`Window`][Self::Window] selected its ordered page from the unfiltered
/// stream (the tail sorts nothing — the window's `skip + limit` rows are
/// still cut by the tail's [`page`]), [`Page`][Self::Page] answered the
/// whole tail on the stream (DISTINCT, page and the trailing WHERE), and
/// [`Collected`][Self::Collected] holds a table the tail still sorts,
/// deduplicates and pages. `distinct_ran` says the collected container's
/// first-seen gate already deduped that table.
#[derive(Clone, Copy)]
pub(crate) enum LandedTail {
    Collected { distinct_ran: bool },
    Window { remaining_skip: usize },
    Page,
}

impl LandedTail {
    pub(crate) fn untouched() -> Self {
        Self::Collected {
            distinct_ran: false,
        }
    }

    pub(crate) fn into_landed(self, rows: Vec<Row>) -> Landed {
        Landed { rows, tail: self }
    }
}

impl Landed {
    /// Run the landing's remaining stages over its own rows — the pair
    /// stays attached, so one landing's tail never runs on another
    /// landing's rows.
    pub(crate) fn finish(
        self,
        graph: &ExecGraph<'_>,
        params: &BTreeMap<String, Value>,
        class: &ProjectionClass<'_>,
        bounds: PageBounds,
    ) -> Result<Vec<Row>> {
        let Landed { rows, tail } = self;
        tail.finish(graph, params, class, rows, bounds)
    }
}

/// The projection's output container — the one landing policy every merge
/// path reads, as one of the containers the clause can have. They are
/// disjoint states, so they are variants rather than nullable fields: the
/// window shape carries a heap, the collected shape the shared retaining
/// rows, and the page shape its own [`PageState`] over those rows. The
/// container answers its own [`Self::tail`], so no caller translates
/// variant to tail.
pub(crate) enum OutputContainer<'k, 'a> {
    /// ADR-0463's retaining rows ([`LandedRows`]): the projection's whole
    /// output, held for the finish tail.
    Collected { rows: LandedRows<'k> },
    /// ADR-0555 §3's bounded top-k window: at most `skip + limit` entries,
    /// charged as entries enter and leave. The selection sees the
    /// **unfiltered** stream: the `WITH` grammar is `WITH projection
    /// [ORDER BY] [SKIP] [LIMIT] [WHERE]`, so the trailing `WHERE` filters
    /// the page this window produced, and [`LandedTail::finish`] applies it
    /// to the window's output. Filtering here would take the page from the
    /// filtered rows instead.
    Window { window: WindowState<'k, 'a> },
    /// The pass-through's output page (ADR-0660), its stage order owned by
    /// [`PageState`]. [`Self::is_full`] answers the page-full stop: the
    /// funnel stops the producer there, so it generates nothing further.
    Page { page: PageState<'k, 'a> },
}

/// The retaining rows the two streamed landing shapes share: ADR-0463's
/// charged output buffer and the optional streamed-`DISTINCT` first-seen
/// pass, with the one gate/keep spelling both shapes call.
pub(crate) struct LandedRows<'k> {
    retained: RetainedTotal,
    out: Vec<Row>,
    distinct: Option<DistinctPass<'k>>,
}

impl<'k> LandedRows<'k> {
    /// The empty retaining rows for `class`, its gate included when the
    /// shape's `DISTINCT` streams.
    fn open<'a>(graph: &ExecGraph<'_>, class: &'k ProjectionClass<'a>) -> Result<Self>
    where
        'a: 'k,
    {
        Ok(Self {
            retained: graph.retain_bytes(0)?,
            out: Vec::new(),
            distinct: class.streams_distinct().then(|| DistinctPass::new(class)),
        })
    }

    /// Whether the row's key columns are new — the one first-seen probe,
    /// read by [`Self::land`] and [`Self::adopt`].
    fn gate(&mut self, graph: &ExecGraph<'_>, row: &Row) -> Result<bool> {
        match self.distinct.as_mut() {
            Some(distinct) => distinct.keep(graph, row),
            None => Ok(true),
        }
    }

    /// Charge and keep one gated row.
    fn keep(&mut self, graph: &ExecGraph<'_>, row: Row) -> Result<()> {
        self.retained.add_row(graph, row.values())?;
        self.out.push(row);
        Ok(())
    }

    /// One row built as the output lands: gated, then kept.
    fn land(&mut self, graph: &ExecGraph<'_>, row: Row) -> Result<()> {
        if self.gate(graph, &row)? {
            self.keep(graph, row)?;
        }
        Ok(())
    }

    /// Take the caller's vector as the output — the pass-through's input
    /// vector *is* its output vector (ADR-0555): its buffer is charged for
    /// the pass, the gate compacts it in place, and the survivors are the
    /// answer. Adoption is a fresh container's: an already-landed one would
    /// drop the rows it holds, so the caller's contract is stated here.
    fn adopt(mut self, graph: &ExecGraph<'_>, rows: Vec<Row>) -> Result<Vec<Row>> {
        debug_assert!(
            self.out.is_empty(),
            "adoption takes a fresh retaining container"
        );
        let mut rows = rows;
        if self.distinct.is_some() {
            // The whole vector is held while the gate compacts it; the
            // charge is released as it shrinks (the `retain_distinct`
            // pre-pass shape).
            let mut held = crate::workspace::charge_row_buffer(&rows)?;
            let mut kept = 0;
            for index in 0..rows.len() {
                if self.gate(graph, &rows[index])? {
                    rows.swap(kept, index);
                    kept += 1;
                }
            }
            rows.truncate(kept);
            held.resize_with(|| crate::workspace::row_buffer_bytes(&rows))?;
            drop(held);
        }
        // Every survivor is billed through `retained`, once, whichever path
        // produced it.
        for row in &rows {
            self.retained.add_row(graph, row.values())?;
        }
        Ok(rows)
    }

    fn finish(self) -> Vec<Row> {
        self.out
    }

    /// Whether no rows have landed yet and no first-seen `DISTINCT` filter is
    /// attached (the condition under which an O(1) dense `SKIP` jump is sound).
    fn is_untouched_plain(&self) -> bool {
        self.out.is_empty() && self.distinct.is_none()
    }

    fn retained_bytes(&self) -> u64 {
        self.retained.total()
            + self
                .distinct
                .as_ref()
                .map_or(0, DistinctPass::retained_bytes)
    }
}

/// The pass-through page's own state (ADR-0660): the shared retaining rows
/// beside the running [`PageCursor`] and the trailing filter, with its
/// per-row landing — the stage order the `WITH` grammar fixes: `DISTINCT`,
/// `SKIP`, `LIMIT`, then the trailing `WHERE` on the answered page.
pub(crate) struct PageState<'k, 'a> {
    rows: LandedRows<'k>,
    predicate: Option<&'a Expr>,
    page: PageCursor,
}

impl PageState<'_, '_> {
    fn land(
        &mut self,
        graph: &ExecGraph<'_>,
        params: &BTreeMap<String, Value>,
        row: Row,
    ) -> Result<()> {
        if !self.rows.gate(graph, &row)? {
            return Ok(());
        }
        if !self.page.admit() {
            return Ok(());
        }
        if plain_where_holds(graph, &row, self.predicate, params)? {
            self.rows.keep(graph, row)?;
        }
        Ok(())
    }

    fn is_full(&self) -> bool {
        self.page.is_exhausted()
    }

    fn finish(self) -> Vec<Row> {
        self.rows.finish()
    }

    fn retained_bytes(&self) -> u64 {
        self.rows.retained_bytes()
    }

    fn skip_budget(&self) -> usize {
        if self.rows.is_untouched_plain() {
            self.page.skip_left()
        } else {
            0
        }
    }

    fn jump_skip(&mut self, available: usize) -> usize {
        if self.rows.is_untouched_plain() {
            self.page.jump_skip(available)
        } else {
            0
        }
    }
}

pub(crate) enum WindowState<'k, 'a> {
    Fresh {
        keys: &'k super::order::OrderKeys<'a>,
        limit: std::num::NonZeroUsize,
        skip_left: usize,
    },
    Active {
        window: TopKWindow<'k, 'a>,
        skip_left: usize,
    },
}

impl<'k, 'a> WindowState<'k, 'a> {
    fn new(
        keys: &'k super::order::OrderKeys<'a>,
        keep: std::num::NonZeroUsize,
        skip: usize,
    ) -> Self {
        let limit = std::num::NonZeroUsize::new(keep.get().saturating_sub(skip))
            .expect("top-k window keep always exceeds its skip budget");
        Self::Fresh {
            keys,
            limit,
            skip_left: skip,
        }
    }

    fn skip_left(&self) -> usize {
        match self {
            Self::Fresh { skip_left, .. } | Self::Active { skip_left, .. } => *skip_left,
        }
    }

    fn skip_budget(&self) -> usize {
        match self {
            Self::Fresh { skip_left, .. } => *skip_left,
            Self::Active { .. } => 0,
        }
    }

    fn jump_skip(&mut self, available: usize) -> usize {
        match self {
            Self::Fresh { skip_left, .. } => {
                let jumped = (*skip_left).min(available);
                *skip_left -= jumped;
                jumped
            }
            Self::Active { .. } => 0,
        }
    }

    fn activate(&mut self) -> &mut TopKWindow<'k, 'a> {
        if let Self::Fresh {
            keys,
            limit,
            skip_left,
        } = *self
        {
            let keep = limit.saturating_add(skip_left);
            *self = Self::Active {
                window: TopKWindow::new(keys, keep),
                skip_left,
            };
        }
        match self {
            Self::Active { window, .. } => window,
            Self::Fresh { .. } => unreachable!("Fresh transitioned to Active above"),
        }
    }

    fn land(&mut self, graph: &ExecGraph<'_>, row: Row) -> Result<()> {
        self.activate().push(graph, row)
    }

    fn land_keyed(
        &mut self,
        graph: &ExecGraph<'_>,
        fill: impl FnOnce(&mut Vec<Value>) -> Result<()>,
        build: impl FnOnce(Vec<Value>) -> Result<Row>,
    ) -> Result<()> {
        self.activate().push_keyed(graph, fill, build)
    }

    fn is_full(&self) -> bool {
        match self {
            Self::Fresh { .. } => false,
            Self::Active { window, .. } => window.is_full(),
        }
    }

    /// The entries the window will hold (`skip + limit`) while nothing has
    /// landed in it yet; `None` once a candidate has entered, when a
    /// candidate source can no longer be narrowed ahead of it.
    fn fresh_keep(&self) -> Option<std::num::NonZeroUsize> {
        match self {
            Self::Fresh {
                limit, skip_left, ..
            } => Some(limit.saturating_add(*skip_left)),
            Self::Active { .. } => None,
        }
    }

    fn finish(self) -> Vec<Row> {
        match self {
            Self::Fresh { .. } => Vec::new(),
            Self::Active { window, .. } => window.finish(),
        }
    }

    fn retained_bytes(&self) -> u64 {
        match self {
            Self::Fresh { .. } => 0,
            Self::Active { window, .. } => window.retained_bytes(),
        }
    }
}

impl<'k, 'a> OutputContainer<'k, 'a> {
    /// The bounded top-k window at `keep` entries — the typed constructor
    /// for a caller that has already resolved [`ProjectionClass::window_keep`],
    /// so no caller re-derives the window decision to check the variant it
    /// asked for.
    pub(crate) fn window(
        class: &'k ProjectionClass<'a>,
        keep: std::num::NonZeroUsize,
        skip: usize,
    ) -> Self {
        OutputContainer::Window {
            window: WindowState::new(&class.order_keys, keep, skip),
        }
    }

    /// The container for the clause's `bounds`: the bounded window when the
    /// ordered shape holds, the retaining rows otherwise. The window
    /// decision and the parked-key plan are the classification's own — read
    /// from it, never handed back as loose parameters.
    pub(crate) fn open(
        graph: &ExecGraph<'_>,
        class: &'k ProjectionClass<'a>,
        bounds: PageBounds,
    ) -> Result<Self>
    where
        'a: 'k,
    {
        Ok(match class.window_keep(bounds) {
            Some(keep) => Self::window(class, keep, bounds.skip),
            None => OutputContainer::Collected {
                rows: LandedRows::open(graph, class)?,
            },
        })
    }

    /// The pass-through page's container: the shared retaining rows, the
    /// page's own counters and the trailing filter, read from the
    /// classification and the clause's bounds exactly as [`Self::open`]
    /// reads the others.
    pub(crate) fn page(
        graph: &ExecGraph<'_>,
        class: &'k ProjectionClass<'a>,
        bounds: PageBounds,
    ) -> Result<Self>
    where
        'a: 'k,
    {
        Ok(OutputContainer::Page {
            page: PageState {
                rows: LandedRows::open(graph, class)?,
                predicate: class.plain_where(),
                page: PageCursor::new(bounds),
            },
        })
    }

    /// The feed funnel's container: the pass-through page for a produced
    /// feed whose clause filters, dedups or pages, the window or retaining
    /// rows otherwise. Held-ness and the page rule are stated here, once,
    /// where the container is chosen.
    pub(crate) fn feed_landing(
        graph: &ExecGraph<'_>,
        class: &'k ProjectionClass<'a>,
        bounds: PageBounds,
        held: bool,
    ) -> Result<Self>
    where
        'a: 'k,
    {
        if !held && class.takes_page_container(bounds) {
            Self::page(graph, class, bounds)
        } else {
            Self::open(graph, class, bounds)
        }
    }

    /// What this container already did, as the landing the seam carries —
    /// the one variant-to-tail mapping, so no funnel re-derives it.
    pub(crate) fn tail(&self) -> LandedTail {
        match self {
            OutputContainer::Window { window } => LandedTail::Window {
                remaining_skip: window.skip_left(),
            },
            OutputContainer::Page { .. } => LandedTail::Page,
            OutputContainer::Collected { rows } => LandedTail::Collected {
                distinct_ran: rows.distinct.is_some(),
            },
        }
    }

    /// Remaining `SKIP` slots eligible for a dense jump without mutating state.
    pub(crate) fn skip_budget(&self) -> usize {
        match self {
            OutputContainer::Window { window } => window.skip_budget(),
            OutputContainer::Page { page } => page.skip_budget(),
            OutputContainer::Collected { .. } => 0,
        }
    }

    /// Consume up to `available` leading `SKIP` slots in O(1) when an
    /// unfiltered, guaranteed-dense id-ordered producer can jump ahead of the
    /// stream. Returns the number of rows jumped (0 if the container cannot
    /// skip ahead, e.g. `DISTINCT` or already non-empty).
    pub(crate) fn jump_skip(&mut self, available: usize) -> usize {
        match self {
            OutputContainer::Window { window } => window.jump_skip(available),
            OutputContainer::Page { page } => page.jump_skip(available),
            OutputContainer::Collected { .. } => 0,
        }
    }

    /// One built output row lands in its container. `graph` and `params`
    /// are the row's evaluation environment — one input for every arm.
    /// [`Self::is_full`] answers the page-full stop afterwards, so no arm
    /// returns it beside the landing.
    pub(crate) fn land(
        &mut self,
        graph: &ExecGraph<'_>,
        params: &BTreeMap<String, Value>,
        row: Row,
    ) -> Result<()> {
        match self {
            // The selection sees every row: the trailing WHERE filters the
            // window's output, in the finish tail.
            OutputContainer::Window { window } => window.land(graph, row)?,
            OutputContainer::Collected { rows } => rows.land(graph, row)?,
            OutputContainer::Page { page } => page.land(graph, params, row)?,
        }
        Ok(())
    }

    /// Land a candidate by its keys, building its row only if it is kept:
    /// the window's keyed admission, or, for a container with no window,
    /// the row built and landed as [`Self::land`] does.
    pub(crate) fn land_keyed(
        &mut self,
        graph: &ExecGraph<'_>,
        params: &BTreeMap<String, Value>,
        fill: impl FnOnce(&mut Vec<Value>) -> Result<()>,
        build: impl FnOnce(Vec<Value>) -> Result<Row>,
    ) -> Result<()> {
        match self {
            OutputContainer::Window { window } => window.land_keyed(graph, fill, build),
            OutputContainer::Collected { .. } | OutputContainer::Page { .. } => {
                let mut keys = Vec::new();
                fill(&mut keys)?;
                let row = build(keys)?;
                self.land(graph, params, row)
            }
        }
    }

    /// Whether the container is a top-k window already holding its `keep`
    /// entries: with an order no later row can beat, the stream is done.
    pub(crate) fn window_is_full(&self) -> bool {
        match self {
            OutputContainer::Window { window } => window.is_full(),
            OutputContainer::Page { .. } | OutputContainer::Collected { .. } => false,
        }
    }

    /// The `skip + limit` entries an untouched top-k window will keep: the
    /// bound a nearest candidate source narrows its stream to (ADR-0853).
    pub(crate) fn window_keep(&self) -> Option<std::num::NonZeroUsize> {
        match self {
            OutputContainer::Window { window } => window.fresh_keep(),
            OutputContainer::Page { .. } | OutputContainer::Collected { .. } => None,
        }
    }

    /// Whether the container is the top-k window, the one shape whose
    /// candidates can be keyed before they are projected.
    pub(crate) fn is_window(&self) -> bool {
        matches!(self, OutputContainer::Window { .. })
    }

    /// Whether the page is satisfied — the fact the bounded sink reads to
    /// stop projecting rows it would not keep (the page's own state, never a
    /// latch beside it).
    pub(crate) fn is_full(&self) -> bool {
        match self {
            OutputContainer::Page { page } => page.is_full(),
            OutputContainer::Window { .. } | OutputContainer::Collected { .. } => false,
        }
    }

    /// Remaining rows needed before [`Self::is_full`] can become `true`, or
    /// `None` when the container has no early-stop page bound (a top-k window
    /// or collected container, or an unlimited pass-through page).
    pub(crate) fn page_bound(&self) -> Option<usize> {
        match self {
            OutputContainer::Page { page } => page.page.remaining_slots(),
            OutputContainer::Window { .. } | OutputContainer::Collected { .. } => None,
        }
    }

    /// The container's rows: the window's best-first `skip + limit`, or the
    /// retaining buffer's output. Neither arm can fail — the window's and
    /// the rows' charges are released with them, the buffer moves out.
    pub(crate) fn finish(self) -> Vec<Row> {
        match self {
            OutputContainer::Window { window } => window.finish(),
            OutputContainer::Collected { rows } => rows.finish(),
            OutputContainer::Page { page } => page.finish(),
        }
    }

    /// The live container's charged bytes — the terminal-retention figure
    /// the PROFILE tail reports for a sink terminal.
    pub(crate) fn retained_bytes(&self) -> u64 {
        match self {
            OutputContainer::Window { window } => window.retained_bytes(),
            OutputContainer::Collected { rows } => rows.retained_bytes(),
            OutputContainer::Page { page } => page.retained_bytes(),
        }
    }

    /// Take rows the caller already built as this container's contents —
    /// only a container [`Self::open`] just built is adoptable (a landed one
    /// would drop the rows it holds). The retaining shape adopts the vector
    /// itself (ADR-0555, no second buffer beside the input); the window
    /// folds every row into its heap. A page is never adopted: the sink that
    /// takes the page lands rows itself.
    fn adopt(self, graph: &ExecGraph<'_>, rows: Vec<Row>) -> Result<Vec<Row>> {
        match self {
            OutputContainer::Collected { rows: charged } => charged.adopt(graph, rows),
            OutputContainer::Window { mut window } => {
                for row in rows {
                    window.land(graph, row)?;
                }
                Ok(window.finish())
            }
            OutputContainer::Page { .. } => Err(relate_core::Error::internal(
                "the pass-through page was handed a built table to adopt",
            )),
        }
    }
}

/// The pass-through's landing — the one entry point that owns the container
/// choice for an input the caller already built: the rows fold into the
/// bounded window when the ordered shape holds, and are adopted as the
/// collected container otherwise. There the input vector *is* the output
/// vector, so it is charged in place through that container's own
/// reservation (ADR-0463) and returned without a second buffer beside it
/// (ADR-0555). The sibling of [`land_feed`], for the shape whose container
/// is its input.
pub(crate) fn adopt_rows(
    graph: &ExecGraph<'_>,
    class: &ProjectionClass<'_>,
    bounds: PageBounds,
    rows: Vec<Row>,
) -> Result<Landed> {
    let container = OutputContainer::open(graph, class, bounds)?;
    let tail = container.tail();
    Ok(tail.into_landed(container.adopt(graph, rows)?))
}

/// The one merge funnel the two feed-shaped row-assembly paths end in:
/// open the landing container from the classification and the clause's
/// bounds (ADR-0463's retaining `Vec`, the ordered window's bounded heap, or
/// the pass-through's output page), pull the input's batches through it, and
/// hand back the container's rows. The path supplies only its own row
/// assembly. `aggregate_rows` does not land through a container — its charge
/// lives in the aggregation's own emission loop — and the pass-through seeds
/// its container instead ([`OutputContainer::adopt`]).
pub(crate) fn land_feed(
    graph: &ExecGraph<'_>,
    params: &BTreeMap<String, Value>,
    class: &ProjectionClass<'_>,
    bounds: PageBounds,
    mut feed: RowStream<'_>,
    mut build: impl FnMut(Row) -> Result<Row>,
) -> Result<Landed> {
    let mut landing = OutputContainer::feed_landing(graph, class, bounds, feed.is_held())?;
    let mut land_row = |row: Row, landing: &mut OutputContainer<'_, '_>| -> Result<bool> {
        let mut row = build(row)?;
        park_order_keys(&class.order_keys, &mut row, |expr, scope| {
            eval(graph, scope, expr, params)
        })?;
        landing.land(graph, params, row)?;
        Ok(landing.is_full())
    };
    if matches!(landing.tail(), LandedTail::Page) {
        // A paged LIMIT consumer pulls one row at a time so an upstream
        // streaming filter stops as soon as the page is full instead of
        // filling a full 1024-row batch of passing rows first (REL8-2878).
        while let Some(row) = feed.next_row()? {
            if land_row(row, &mut landing)? {
                feed.stop()?;
                break;
            }
        }
    } else {
        'batches: while let Some(batch) = feed.next_batch()? {
            for row in batch {
                if land_row(row, &mut landing)? {
                    feed.stop()?;
                    break 'batches;
                }
            }
        }
    }
    let tail = landing.tail();
    Ok(tail.into_landed(landing.finish()))
}

#[cfg(test)]
#[path = "post_merge_tests.rs"]
mod tests;

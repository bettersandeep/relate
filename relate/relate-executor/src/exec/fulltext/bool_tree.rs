//! Fulltext boolean-tree compilation and per-document evaluation (ADR-0927):
//! compiles a parsed [`Group`] into an [`EvalGroup`] tree alongside its flat
//! leaf boost table and opened posting-list [`Cursor`]s, and evaluates Lucene
//! `BooleanQuery` admission and boosted group scoring over [`LeafScores`] with
//! zero per-document allocation.

use relate_core::Result;

use super::delta::CorpusDelta;
use super::query::{Group, Leaf, Node, Occur};
use super::scoring::{field_sources, resolve_leaf, Source};
use crate::fulltext_corpus::Corpus;
use crate::overlay::ExecGraph;

/// One source's stream beside the leaf and field it contributes to; its
/// current `(doc, addend)` head lives in [`super::merge`]'s frontier.
pub(super) struct Cursor<'a> {
    pub(super) leaf: usize,
    pub(super) field: usize,
    pub(super) stream: Source<'a>,
}

/// Per-document scratch holding each leaf's accumulated score for the
/// document currently at the merge frontier, clearing only touched slots
/// between documents so cost stays proportional to matched leaves.
pub(super) struct LeafScores {
    scores: Vec<Option<f64>>,
    touched: Vec<usize>,
}

impl LeafScores {
    pub(super) fn new(num_leaves: usize) -> Self {
        Self {
            scores: vec![None; num_leaves],
            touched: Vec::new(),
        }
    }

    /// Record one leaf's folded score for the current document. Each leaf is
    /// folded at most once per document (cursors arrive in ascending leaf
    /// order); the `is_none()` guard keeps `touched` structurally deduplicated.
    pub(super) fn record(&mut self, leaf: usize, score: f64) {
        if self.scores[leaf].is_none() {
            self.touched.push(leaf);
        }
        self.scores[leaf] = Some(score);
    }

    #[cfg(test)]
    pub(super) fn get(&self, leaf: usize) -> Option<f64> {
        self.scores[leaf]
    }

    pub(super) fn clear(&mut self) {
        for leaf in self.touched.drain(..) {
            self.scores[leaf] = None;
        }
    }
}

/// Compiled evaluation tree for one boolean [`Group`], with every leaf
/// addressed by its index into the flat [`LeafScores`] table.
pub(super) struct EvalGroup {
    clauses: Vec<EvalClause>,
    boost: f64,
}

struct EvalClause {
    occur: Occur,
    node: EvalNode,
}

enum EvalNode {
    Leaf(usize),
    Group(EvalGroup),
}

impl EvalNode {
    /// Whether this node can still admit a document given which leaves
    /// have a live stream: a leaf needs its stream, a group defers to
    /// [`EvalGroup::can_match`].
    fn can_match(&self, live: &impl Fn(usize) -> bool) -> bool {
        match self {
            Self::Leaf(leaf) => live(*leaf),
            Self::Group(group) => group.can_match(live),
        }
    }

    /// The live leaves a document could match this node through: a leaf's
    /// own, and a group's every `Must` or `Should` clause's, recursively (a
    /// `MustNot` clause only excludes, so it matches nothing). A superset of
    /// the node's match set, which is what a union unit needs.
    fn matching_leaves(&self, live: &impl Fn(usize) -> bool) -> Vec<usize> {
        match self {
            Self::Leaf(leaf) => {
                if live(*leaf) {
                    vec![*leaf]
                } else {
                    Vec::new()
                }
            }
            Self::Group(group) => {
                let mut leaves = Vec::new();
                for clause in group.clauses.iter().filter(|c| c.occur != Occur::MustNot) {
                    leaves.extend(clause.node.matching_leaves(live));
                }
                leaves
            }
        }
    }
}

impl EvalGroup {
    /// Whether some required clause of this group cannot match: the
    /// intersection is then empty whatever the other clauses hold, so the
    /// merge need not read further. Only a required clause can veto the
    /// whole query before the merge.
    pub(super) fn has_unsatisfiable_must(&self, live: &impl Fn(usize) -> bool) -> bool {
        self.clauses
            .iter()
            .any(|c| c.occur == Occur::Must && !c.node.can_match(live))
    }

    /// The required units of every admitted document, in query order: each
    /// unit a set of leaves whose union every admitted document carries, a
    /// single leaf being a unit of one. A `Must` leaf is a unit of its own,
    /// and a `Must` group contributes the units of its own `Must` clauses,
    /// recursively. A group with no `Must` of its own admits on any `Should`:
    /// one live alternative is necessary and contributes its units as they
    /// are, and two or more live alternatives require the union of their live
    /// leaves as one unit. A `Should` clause of a group with a `Must`, and
    /// any `MustNot` clause, requires nothing. A unit is contributed only when
    /// its leaves can `seek`, so a non-seekable alternative (a wildcard or
    /// phrase) is left off the spine, and the leapfrog the stated spine earns
    /// stays intact; a `Must` unit's own seekability is
    /// [`super::leapfrog`]'s whole-query eligibility decision.
    /// [`Self::has_unsatisfiable_must`] and [`Self::can_match`] walk the same
    /// spine for the narrower question of whether it can still be satisfied.
    pub(super) fn required_units(
        &self,
        live: &impl Fn(usize) -> bool,
        seek: &impl Fn(usize) -> bool,
    ) -> Vec<Vec<usize>> {
        let mut units = Vec::new();
        self.collect_required(&mut units, live, seek);
        units
    }

    fn collect_required(
        &self,
        units: &mut Vec<Vec<usize>>,
        live: &impl Fn(usize) -> bool,
        seek: &impl Fn(usize) -> bool,
    ) {
        if self.clauses.iter().any(|c| c.occur == Occur::Must) {
            for clause in self.clauses.iter().filter(|c| c.occur == Occur::Must) {
                match &clause.node {
                    EvalNode::Leaf(leaf) => units.push(vec![*leaf]),
                    EvalNode::Group(group) => group.collect_required(units, live, seek),
                }
            }
            return;
        }
        // No `Must` of its own: the group admits on any `Should` matching.
        let mut live_should = self.live_should(live).peekable();
        let Some(first) = live_should.next() else {
            return;
        };
        if live_should.peek().is_none() {
            // One live alternative: necessary, so its units join the spine.
            let mut alternative = Vec::new();
            match &first.node {
                EvalNode::Leaf(leaf) => alternative.push(vec![*leaf]),
                EvalNode::Group(group) => group.collect_required(&mut alternative, live, seek),
            }
            if alternative.iter().flatten().all(|&leaf| seek(leaf)) {
                units.extend(alternative);
            }
            return;
        }
        // Two or more live alternatives: every admitted document comes through
        // one of them, so the union of their live leaves is necessary.
        let mut union = first.node.matching_leaves(live);
        for clause in live_should {
            union.extend(clause.node.matching_leaves(live));
        }
        if !union.is_empty() && union.iter().all(|&leaf| seek(leaf)) {
            units.push(union);
        }
    }

    /// The `Should` clauses whose node can still match.
    fn live_should<'s>(
        &'s self,
        live: &'s impl Fn(usize) -> bool,
    ) -> impl Iterator<Item = &'s EvalClause> {
        self.clauses
            .iter()
            .filter(move |c| c.occur == Occur::Should && c.node.can_match(live))
    }

    /// The necessary condition [`Self::eval`]'s admission rule imposes:
    /// every `Must` can match, or - with no `Must` - some `Should` can. A
    /// live stream is necessary, not sufficient (two live streams need not
    /// share a document); a `MustNot` only ever excludes, so it is ignored.
    fn can_match(&self, live: &impl Fn(usize) -> bool) -> bool {
        if self.clauses.iter().any(|c| c.occur == Occur::Must) {
            !self.has_unsatisfiable_must(live)
        } else {
            self.live_should(live).next().is_some()
        }
    }

    /// Evaluate Lucene `BooleanQuery` semantics for this group on the current
    /// document: returns `None` when any `MustNot` child matched, any `Must`
    /// child missed, or no `Must`/`Should` child matched (which also rejects
    /// pure-`MustNot` groups); otherwise returns the sum of matching
    /// `Must`/`Should` child scores in query order multiplied by `self.boost`.
    pub(super) fn eval(&self, leaf_scores: &LeafScores) -> Option<f64> {
        let mut admitted = false;
        let mut score = 0.0;
        for clause in &self.clauses {
            let child_score = match &clause.node {
                EvalNode::Leaf(idx) => leaf_scores.scores[*idx],
                EvalNode::Group(group) => group.eval(leaf_scores),
            };
            match clause.occur {
                Occur::MustNot => {
                    if child_score.is_some() {
                        return None;
                    }
                }
                Occur::Must => {
                    score += child_score?;
                    admitted = true;
                }
                Occur::Should => {
                    if let Some(s) = child_score {
                        admitted = true;
                        score += s;
                    }
                }
            }
        }
        if !admitted {
            return None;
        }
        Some(score * self.boost)
    }
}

/// One compiled query ready for the k-way merge: the evaluation tree beside
/// the flat leaf boost table and opened posting-list cursors in query order.
pub(super) struct CompiledQuery<'a> {
    pub(super) eval: EvalGroup,
    pub(super) leaf_boosts: Vec<f64>,
    pub(super) cursors: Vec<Cursor<'a>>,
}

impl<'a> CompiledQuery<'a> {
    /// Narrow every cursor's stream to the `allowed` documents (ascending),
    /// keeping each cursor's leaf and field.
    pub(super) fn restrict_to(&mut self, allowed: &'a [u32]) {
        self.cursors = std::mem::take(&mut self.cursors)
            .into_iter()
            .map(|cursor| Cursor {
                stream: cursor.stream.restricted_to(allowed),
                ..cursor
            })
            .collect();
    }
}

/// Compile `root` against `corpus`, charging each opened cursor plus its
/// paired `extra_cursor_bytes` (the merge frontier's per-cursor footprint, or
/// the per-match record a single-document explanation retains)
/// against the expression allocation budget (ADR-0463).
pub(super) fn compile<'a>(
    graph: &'a ExecGraph<'_>,
    corpus: &'a Corpus,
    delta: Option<&'a CorpusDelta>,
    root: &Group,
    extra_cursor_bytes: u64,
) -> Result<CompiledQuery<'a>> {
    let mut compiler = QueryCompiler {
        graph,
        corpus,
        delta,
        per_cursor_bytes: (std::mem::size_of::<Cursor<'_>>() as u64)
            .saturating_add(extra_cursor_bytes),
        leaf_boosts: Vec::new(),
        cursors: Vec::new(),
    };
    let eval = compiler.compile_group(root)?;
    Ok(CompiledQuery {
        eval,
        leaf_boosts: compiler.leaf_boosts,
        cursors: compiler.cursors,
    })
}

/// Accumulates leaf boosts and posting-list cursors while recursively
/// compiling a parsed [`Group`] into an [`EvalGroup`].
struct QueryCompiler<'a, 'g> {
    graph: &'a ExecGraph<'g>,
    corpus: &'a Corpus,
    delta: Option<&'a CorpusDelta>,
    per_cursor_bytes: u64,
    leaf_boosts: Vec<f64>,
    cursors: Vec<Cursor<'a>>,
}

impl<'a, 'g> QueryCompiler<'a, 'g> {
    fn compile_group(&mut self, group: &Group) -> Result<EvalGroup> {
        // An empty group admits no document, including when nested under OR.
        if group.has_contradictory_terms() {
            return Ok(EvalGroup {
                clauses: Vec::new(),
                boost: group.boost,
            });
        }
        let mut clauses = Vec::with_capacity(group.clauses.len());
        for clause in &group.clauses {
            let node = match &clause.node {
                Node::Leaf(leaf) => EvalNode::Leaf(self.open_leaf(leaf)?),
                Node::Group(sub) => EvalNode::Group(self.compile_group(sub)?),
            };
            clauses.push(EvalClause {
                occur: clause.occur,
                node,
            });
        }
        Ok(EvalGroup {
            clauses,
            boost: group.boost,
        })
    }

    /// Assign one leaf its flat index and open its posting-list cursors into
    /// `self.cursors` under the expression allocation budget.
    fn open_leaf(&mut self, leaf: &Leaf) -> Result<usize> {
        let leaf_idx = self.leaf_boosts.len();
        self.leaf_boosts.push(leaf.boost);
        for (field, field_match) in resolve_leaf(leaf, self.corpus) {
            let sources = field_sources(
                self.graph,
                &field_match,
                &self.corpus.fields[field],
                self.delta.map(|delta| delta.field(field)),
            )?;
            self.graph.reserve_expression_vec(
                &mut self.cursors,
                sources.len(),
                self.per_cursor_bytes,
            )?;
            self.cursors
                .extend(sources.into_iter().map(|stream| Cursor {
                    leaf: leaf_idx,
                    field,
                    stream,
                }));
        }
        Ok(leaf_idx)
    }
}

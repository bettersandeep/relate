//! Live binding-kind tracking across a query part's clauses.

use std::collections::{BTreeMap, HashMap};

use relate_core::Value;
use relate_names::SmallName;

use crate::{Clause, Expr, PathPattern, PatternPayload, Projection, RelPattern, RelQuantification};

use super::{cannot_raise_in, path_pattern_cannot_raise, safe_operand, ParamPolicy, SafetyScope};

/// Proven live kind of one in-scope variable (mutually exclusive — a variable
/// binds at most one kind at any clause boundary).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BindingKind {
    /// Live single graph element (node or plain single-hop relationship).
    Element,
    /// Path value (`p = ...`).
    Path,
    /// Variable-length or quantified relationship list (list of live elements).
    ElementList,
}

/// Live binding kind of a relationship pattern: single-hop plain relationships
/// bind a single element; var-length or quantified relationships bind a list of
/// elements. Shared by [`BindingKinds::record_rel`] and QPP-local kind lookup.
pub(super) fn rel_binding_kind(rel: &RelPattern) -> BindingKind {
    match rel.quantification {
        RelQuantification::SingleFixed | RelQuantification::PostfixQuantified => {
            BindingKind::Element
        }
        RelQuantification::VarLength { .. } | RelQuantification::PostfixVarLength { .. } => {
            BindingKind::ElementList
        }
    }
}

/// The live binding kind `patterns` give every variable they introduce, one
/// `(name, kind)` pair at a time — the one place the recording rules live:
/// [`BindingKinds::record_patterns_filtered`] folds them into the tracker's
/// map, and [`pattern_binding_kind`] answers a lookup from them without
/// building one.
fn for_each_pattern_binding(patterns: &[PathPattern], mut f: impl FnMut(&SmallName, BindingKind)) {
    for pattern in patterns {
        for path_name in pattern.path_names() {
            f(path_name, BindingKind::Path);
        }
        for node in &pattern.nodes {
            if let Some(var) = &node.variable {
                f(var, BindingKind::Element);
            }
        }
        for rel in &pattern.rels {
            if let Some(var) = &rel.variable {
                f(var, rel_binding_kind(rel));
            }
        }
        for element in &pattern.elements {
            match PatternPayload::of(element) {
                PatternPayload::Node(node) => {
                    if let Some(var) = &node.variable {
                        f(var, BindingKind::Element);
                    }
                }
                PatternPayload::Relationship(rel) => {
                    if let Some(var) = &rel.variable {
                        f(var, rel_binding_kind(rel));
                    }
                }
                PatternPayload::Quantified(_) => {}
            }
        }
    }
}

/// The live binding kind `patterns` give `name`, answered on demand: the
/// zero-allocation spelling for a caller that proves one span once per
/// statement, where building [`BindingKinds`]' map would cost allocations the
/// statement never needed.
pub(super) fn pattern_binding_kind(
    patterns: &[PathPattern],
    name: &SmallName,
) -> Option<BindingKind> {
    let mut kind = None;
    for_each_pattern_binding(patterns, |var, bound| {
        if var == name {
            kind = Some(bound);
        }
    });
    kind
}

/// Tracked live binding kinds across a query part's clauses so planner passes
/// know which in-scope variables are guaranteed live nodes/single-hop
/// relationships, paths, or variable-length relationship lists (and never
/// deleted entities, scalars, or unknown outer bindings).
#[derive(Default, Clone, Debug)]
pub struct BindingKinds {
    bindings: HashMap<SmallName, BindingKind>,
}

impl BindingKinds {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record live element, path, and variable-length relationship-list
    /// variables introduced by `patterns`.
    pub fn record_patterns(&mut self, patterns: &[PathPattern]) {
        self.record_patterns_filtered(patterns, |_| true);
    }

    /// Create a new tracker populated with live element, path, and
    /// variable-length relationship-list variables introduced by `patterns`.
    pub fn from_patterns(patterns: &[PathPattern]) -> Self {
        let mut kinds = Self::new();
        kinds.record_patterns(patterns);
        kinds
    }

    fn record_patterns_filtered(&mut self, patterns: &[PathPattern], allow: impl Fn(&str) -> bool) {
        let bindings = &mut self.bindings;
        for_each_pattern_binding(patterns, |var, kind| {
            if var.with_str(&allow) {
                bindings.insert(var.clone(), kind);
            }
        });
    }

    /// Advance tracked live binding kinds past one clause.
    ///
    /// - Non-optional `MATCH`: every matched node/rel/path in `patterns` is
    ///   live on every surviving row (deleted entities never match).
    /// - `OPTIONAL MATCH`: only variables freshly introduced by the clause
    ///   (for which `is_prior_bound` returns `false`) are guaranteed
    ///   live-or-null; a pre-bound variable could remain deleted on an
    ///   unmatched optional row.
    /// - `WITH`: seeds from `self` when `*` is present, then applies every
    ///   explicit projection item using `item.output_name(index)` (clearing any
    ///   same-named `*` binding — including unaliased map projections such as
    ///   `WITH *, a {.x}` — before re-inserting carried variable kinds).
    /// - `DELETE` / `CALL` / `CALL { ... }` / `FOREACH` / `WHEN`: may delete
    ///   bound entities, so every tracked live kind is cleared.
    pub fn advance_clause(&mut self, clause: &Clause, is_prior_bound: impl Fn(&str) -> bool) {
        match clause {
            Clause::Match {
                optional: false,
                patterns,
                ..
            } => self.record_patterns(patterns),
            Clause::Match {
                optional: true,
                patterns,
                ..
            } => self.record_patterns_filtered(patterns, |name| !is_prior_bound(name)),
            Clause::With { items, .. } => {
                let mut next = if items.iter().any(|item| matches!(item.expr, Expr::Star)) {
                    self.clone()
                } else {
                    Self::new()
                };
                for (index, item) in items.iter().enumerate() {
                    if matches!(item.expr, Expr::Star) {
                        continue;
                    }
                    let dst = SmallName::from_name(&item.output_name(index));
                    next.bindings.remove(&dst);
                    if let Expr::Variable(src) = &item.expr {
                        if let Some(kind) = self.bindings.get(src).copied() {
                            next.bindings.insert(dst, kind);
                        }
                    }
                }
                *self = next;
            }
            Clause::Delete { .. }
            | Clause::Call { .. }
            | Clause::CallSubquery { .. }
            | Clause::Foreach { .. }
            | Clause::Conditional { .. } => self.bindings.clear(),
            Clause::Create { .. }
            | Clause::Merge { .. }
            | Clause::Set { .. }
            | Clause::Remove { .. }
            | Clause::Unwind { .. }
            | Clause::LoadCsv { .. }
            | Clause::Return { .. }
            | Clause::Finish
            | Clause::Use { .. }
            | Clause::Catalog(_)
            | Clause::CreateIndex { .. }
            | Clause::DropIndex { .. }
            | Clause::ShowIndexes => {}
        }
    }

    fn with_scope<R>(&self, params: ParamPolicy<'_>, f: impl FnOnce(&SafetyScope<'_>) -> R) -> R {
        let kind = |name: &SmallName| self.bindings.get(name).copied();
        f(&SafetyScope {
            kind: &kind,
            params,
        })
    }

    /// Whether `expr` is a predicate proven never to raise under these live
    /// binding kinds.
    pub fn cannot_raise(&self, expr: &Expr) -> bool {
        self.with_scope(ParamPolicy::ValidatedAtOpen, |scope| {
            cannot_raise_in(expr, scope)
        })
    }

    fn match_parts_cannot_raise_under(
        &self,
        patterns: &[PathPattern],
        where_clause: Option<&Expr>,
        policy: ParamPolicy<'_>,
    ) -> bool {
        self.with_scope(policy, |scope| {
            where_clause.is_none_or(|w| cannot_raise_in(w, scope))
                && patterns.iter().all(|p| path_pattern_cannot_raise(p, scope))
        })
    }

    /// Whether every predicate, property map, and label/type expression across
    /// a `MATCH` clause's `patterns` and `where_clause` is proven never to
    /// raise under these live binding kinds (typically after advancing `self`
    /// past that `MATCH` clause).
    pub fn match_parts_cannot_raise(
        &self,
        patterns: &[PathPattern],
        where_clause: Option<&Expr>,
    ) -> bool {
        self.match_parts_cannot_raise_under(patterns, where_clause, ParamPolicy::ValidatedAtOpen)
    }

    /// Whether every predicate, property map, and label/type expression across
    /// `patterns` is proven never to raise under these live binding kinds with
    /// concrete `params`.
    pub fn patterns_cannot_raise_with_params(
        &self,
        patterns: &[PathPattern],
        params: &BTreeMap<String, Value>,
    ) -> bool {
        self.match_parts_cannot_raise_with_params(patterns, None, params)
    }

    /// [`Self::match_parts_cannot_raise`] with concrete `params`: a parameter
    /// leaf is raise-free only when `params` carries it.
    pub fn match_parts_cannot_raise_with_params(
        &self,
        patterns: &[PathPattern],
        where_clause: Option<&Expr>,
        params: &BTreeMap<String, Value>,
    ) -> bool {
        self.match_parts_cannot_raise_under(patterns, where_clause, ParamPolicy::BoundIn(params))
    }

    /// Whether every expression in `items` cannot raise when evaluated over
    /// these live binding kinds and statement parameters.
    pub fn projection_cannot_raise(
        &self,
        items: &[Projection],
        params: &BTreeMap<String, Value>,
    ) -> bool {
        self.with_scope(ParamPolicy::BoundIn(params), |scope| {
            items.iter().all(|item| safe_operand(&item.expr, scope))
        })
    }

    /// Return the projection expressions in `items` that may raise when
    /// evaluated over these live binding kinds and statement parameters.
    /// `Expr::Star` is treated as raise-free because it expands to row lookups.
    pub fn projection_items_that_can_raise<'a>(
        &self,
        items: &'a [Projection],
        params: &BTreeMap<String, Value>,
    ) -> Vec<&'a Expr> {
        self.with_scope(ParamPolicy::BoundIn(params), |scope| {
            items
                .iter()
                .filter(|item| !matches!(item.expr, Expr::Star) && !safe_operand(&item.expr, scope))
                .map(|item| &item.expr)
                .collect()
        })
    }

    /// Convenience wrapper over [`Self::match_parts_cannot_raise`] for a
    /// `Clause::Match` (returns `false` for non-`MATCH` clauses).
    pub fn match_clause_cannot_raise(&self, clause: &Clause) -> bool {
        let Clause::Match {
            patterns,
            where_clause,
            ..
        } = clause
        else {
            return false;
        };
        self.match_parts_cannot_raise(patterns, where_clause.as_ref())
    }
}

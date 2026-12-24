//! Clause-shape notification detectors (ADR-0363 decisions 3/5): the
//! deprecated forms whose facts live in the statement's clause tree rather
//! than in a catalog lookup or a plan operator.
//!
//! The projection-subclause deprecations (ambiguous and complex references
//! in `ORDER BY`/`WHERE`), the `CREATE` self-reference, the repeated
//! relationship variable, the unsatisfiable relationship type expression,
//! the subquery and `SEARCH` shadowing facts, and the exhaustive
//! shortest-path predicate are all raised here. [`super::Facts`] owns the
//! accumulator and calls into this module; each detector appends to the
//! notification list it is handed.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use relate_ir::{
    expr_vars, is_agg_call, is_agg_expr, walk_pattern_payloads, CallScope, DynamicLabelQuantifier,
    Expr, LabelExpr, OrderItem, PathPattern, PatternPayload, Projection, QuantifierKind,
};
use relate_model::wire::{Notification, NotificationKind, PlanWarning};
use relate_names::SmallName;

use super::collect_label_names;

/// The statement-shape checks' work budget, in pair comparisons.
///
/// Three detector families cost the product of two attacker-widenable
/// dimensions: the type-expression satisfiability check (names x expression
/// nodes), the complex-reference check (nodes x projection items), and the
/// scans over created names, shadowing aliases and subquery name sets. The
/// parser caps nesting depth, not width, and these tight loops never
/// observe the per-query cancellation token, so a crafted `EXPLAIN`
/// statement within the transport's statement cap would otherwise spin for
/// hours.
///
/// The policy, stated once: every detector here raises an advisory
/// deprecation hint only, never a correctness notification, so silence is
/// the conservative direction. A detector that cannot afford its scan
/// declines it and emits nothing. The bound sits above realistic statements
/// (a 2000-item projection ordered by a 2000-element list is ~8M) and well
/// below the pathological widths the statement cap admits (~10^12).
const SHAPE_CHECK_WORK_BUDGET: u64 = 16 * 1024 * 1024;

/// The one work meter of a statement's shape pass. It is threaded through
/// every detector that scans a product of two statement dimensions, so the
/// bound is a property of the pass: the budget is shared across detectors
/// and a new detector must take the meter to scan at all.
#[derive(Clone, Copy)]
pub(super) struct WorkMeter {
    remaining: u64,
}

impl Default for WorkMeter {
    fn default() -> Self {
        Self {
            remaining: SHAPE_CHECK_WORK_BUDGET,
        }
    }
}

impl WorkMeter {
    /// Spend `units` pair comparisons, or return `false` (spending
    /// nothing) when the pass cannot afford them and the detector must
    /// decline its scan silently.
    fn charge(&mut self, units: u64) -> bool {
        if units > self.remaining {
            return false;
        }
        self.remaining -= units;
        true
    }

    /// [`Self::charge`] for the product of two statement dimensions, the
    /// one shape every detector spends in.
    pub(super) fn charge_pairs(&mut self, a: usize, b: usize) -> bool {
        let widen = |n: usize| u64::try_from(n).unwrap_or(u64::MAX);
        self.charge(widen(a).saturating_mul(widen(b)))
    }
}

/// The one context of a statement's shape pass: the notification sink the
/// detectors append to and the [`WorkMeter`] that bounds their scans. Every
/// entry detector takes both together, so a new detector cannot be handed
/// the sink without the budget.
pub(super) struct ShapeCtx<'a> {
    pub(super) notifications: &'a mut Vec<Notification>,
    pub(super) meter: &'a mut WorkMeter,
}

impl<'a> ShapeCtx<'a> {
    pub(super) fn new(notifications: &'a mut Vec<Notification>, meter: &'a mut WorkMeter) -> Self {
        Self {
            notifications,
            meter,
        }
    }
}

/// The `MATCH`-shape notifications: a nested multi-pattern cartesian (the
/// top-level form is the operator-scoped warning), the per-relationship
/// facts, and the exhaustive-shortest-path predicate — one named detector
/// each, in the order their notifications are raised.
pub(super) fn observe_match(
    ctx: &mut ShapeCtx<'_>,
    patterns: &[PathPattern],
    where_clause: Option<&Expr>,
    nested: bool,
) {
    if nested {
        observe_nested_cartesian(ctx, patterns);
    }
    observe_relationship_facts(ctx, patterns);
    if let Some(where_clause) = where_clause {
        observe_exhaustive_shortest_path(ctx, patterns, where_clause);
    }
}

/// A nested multi-pattern `MATCH` whose patterns are not one join-connected
/// whole.
fn observe_nested_cartesian(ctx: &mut ShapeCtx<'_>, patterns: &[PathPattern]) {
    if !relate_ir::patterns_share_an_anchor(patterns) {
        // The kind's one description lives on the typed plan warning.
        ctx.notifications.push(Notification::new(
            NotificationKind::CartesianProduct,
            PlanWarning::CartesianProduct.message(),
        ));
    }
}

/// The facts one walk of the relationship payloads yields: the deprecated
/// `|:` type separator and the unsatisfiable type expression per
/// relationship, then one notification per repeated relationship variable.
fn observe_relationship_facts(ctx: &mut ShapeCtx<'_>, patterns: &[PathPattern]) {
    let (notifications, meter) = (&mut *ctx.notifications, &mut *ctx.meter);
    let mut repeated: BTreeMap<String, usize> = BTreeMap::new();
    for pattern in patterns {
        walk_pattern_payloads(pattern, &mut |payload| {
            let PatternPayload::Relationship(rel) = payload else {
                return;
            };
            if let Some(variable) = &rel.variable {
                // Text render: the repeated-rel counter is the String
                // notification domain.
                *repeated.entry(variable.to_string()).or_default() += 1;
            }
            if rel.legacy_type_separator {
                notifications.extend(legacy_separator_notification(rel));
            }
            if let Some(expression) = &rel.type_expr {
                if type_expression_unsatisfiable(expression, meter) {
                    notifications.push(Notification::new(
                        NotificationKind::UnsatisfiableRelationshipTypeExpression,
                        "The relationship type expression cannot be satisfied because \
                         relationships have exactly one type.",
                    ));
                }
            }
        });
    }
    for (variable, count) in repeated {
        if count > 1 {
            notifications.push(Notification::new(
                NotificationKind::RepeatedRelationshipVariable,
                format!(
                    "The relationship variable `{variable}` is repeated in the same \
                     MATCH, which leads to no results."
                ),
            ));
        }
    }
}

/// A `shortestPath` pattern whose `WHERE` holds an existential predicate:
/// one walk of the predicate, then a constant-time check per pattern (the
/// detector used to re-walk the whole `WHERE` for every shortest-path
/// pattern in the MATCH).
fn observe_exhaustive_shortest_path(
    ctx: &mut ShapeCtx<'_>,
    patterns: &[PathPattern],
    where_clause: &Expr,
) {
    let forcing = ExhaustivePredicateVars::collect(where_clause);
    if patterns.iter().any(|pattern| forcing.matches(pattern)) {
        ctx.notifications.push(Notification::new(
            NotificationKind::ExhaustiveShortestPath,
            "The query runs with exhaustive shortest path due to an existential predicate.",
        ));
    }
}

/// The deprecation for a `[:R|:T]` type list: the written spelling and its
/// plain-bar replacement, both rendered from the lowered type names. A
/// type expression that is not a plain list (`[:A&B|:C]`) lowers no type
/// names, so there is no spelling to name and no notification.
fn legacy_separator_notification(rel: &relate_ir::RelPattern) -> Option<Notification> {
    let names: Vec<String> = rel.type_names().map(ToString::to_string).collect();
    if names.is_empty() {
        return None;
    }
    Some(Notification::new(
        NotificationKind::DeprecatedRelationshipTypeSeparator,
        format!(
            "':{}' is deprecated. It is replaced by ':{}'.",
            names.join("|:"),
            names.join("|")
        ),
    ))
}

/// The variables a `WHERE` clause names in the positions that force an
/// exhaustive shortest-path evaluation: the list of a quantifier over the
/// relationship variable (`quantifier_lists`), and the path variable
/// (`path_vars`) read as the first argument of a `length(…)` call or as the
/// path argument of `nodes(…)`/`relationships(…)` serving as the list of an
/// `ANY`/`SINGLE` quantifier (an existential predicate over the path's
/// elements; `NONE`/`ALL` push into the algorithm). Collected in one walk so
/// each pattern's check is a pair of set lookups rather than a re-walk of
/// the predicate.
#[derive(Default)]
struct ExhaustivePredicateVars {
    quantifier_lists: HashSet<SmallName>,
    path_vars: HashSet<SmallName>,
}

/// The variable a call reads as its first argument, when `expr` is a call
/// to one of `names` over a plain variable — the one recognition both the
/// `length(p)` position and the `nodes(p)`/`relationships(p)` list use.
fn path_variable_call<'a>(expr: &'a Expr, names: &[&str]) -> Option<&'a SmallName> {
    let Expr::Function { name, args, .. } = expr else {
        return None;
    };
    match args.first() {
        Some(Expr::Variable(path))
            if name.with_str(|n| names.iter().any(|want| n.eq_ignore_ascii_case(want))) =>
        {
            Some(path)
        }
        _ => None,
    }
}

impl ExhaustivePredicateVars {
    fn collect(expr: &Expr) -> Self {
        let mut facts = Self::default();
        expr.visit(&mut |node| match node {
            Expr::Quantifier { kind, list, .. } => match list.as_ref() {
                // Every kind over the relationship variable forces the
                // evaluation: the harness pins `ALL(r IN rs WHERE
                // type(rs[0]) = type(r))` (a predicate reading the whole
                // list, which no algorithm answers) as 03N92.
                Expr::Variable(variable) => {
                    facts.quantifier_lists.insert(variable.clone());
                }
                // Over a path's element list only the existential kinds
                // force it; `NONE`/`ALL` there are element-local and push
                // into the algorithm (pinned silent in `shape_tests.rs`).
                list if matches!(kind, QuantifierKind::Any | QuantifierKind::Single) => {
                    if let Some(path) = path_variable_call(list, &["nodes", "relationships"]) {
                        facts.path_vars.insert(path.clone());
                    }
                }
                _ => {}
            },
            call => {
                if let Some(path) = path_variable_call(call, &["length"]) {
                    facts.path_vars.insert(path.clone());
                }
            }
        });
        facts
    }

    /// Whether this pattern's predicates force the exhaustive evaluation: a
    /// quantifier over its relationship variable, or one of the path-variable
    /// positions over one of its path names. Only a `shortestPath` pattern
    /// can be forced.
    fn matches(&self, pattern: &PathPattern) -> bool {
        pattern.is_shortest_path_function
            && (pattern
                .relationship_variables()
                .any(|rel| self.quantifier_lists.contains(rel))
                || pattern
                    .path_names()
                    .any(|path| self.path_vars.contains(path)))
    }
}

/// The `CREATE` self-reference (Create.feature): a property definition of
/// any entity created in this clause reading another (or the same) entity
/// created in the same clause. One notification per (referencing property
/// expression, referenced entity) pair.
pub(super) fn observe_create(ctx: &mut ShapeCtx<'_>, patterns: &[PathPattern]) {
    let (notifications, meter) = (&mut *ctx.notifications, &mut *ctx.meter);
    // One post-rewrite walk collects both facts the scan needs: the created
    // names and the property maps that may read them.
    let mut created: BTreeSet<String> = BTreeSet::new();
    let mut property_maps: Vec<&[(_, Expr)]> = Vec::new();
    for pattern in patterns {
        walk_pattern_payloads(pattern, &mut |payload| {
            let (variable, properties) = match payload {
                PatternPayload::Node(node) => (&node.variable, &node.properties),
                PatternPayload::Relationship(rel) => (&rel.variable, &rel.properties),
                PatternPayload::Quantified(_) => return,
            };
            // Text render: the created-name set is the String sink the
            // property expressions' variable reads probe.
            if let Some(variable) = variable {
                created.insert(variable.to_string());
            }
            if let Some(Expr::Map(items)) = properties {
                property_maps.push(items);
            }
        });
    }
    if created.is_empty() {
        return;
    }
    // The (property value, created name) pairs the scan below tests: declined
    // past the shared budget, like the sibling detectors, so a crafted `CREATE`
    // with a wide property map and many created entities cannot pin a core
    // before execution.
    let values: usize = property_maps.iter().map(|items| items.len()).sum();
    if !meter.charge_pairs(values, created.len()) {
        return;
    }
    for items in property_maps {
        for (_, value) in items {
            let mut vars = HashSet::new();
            expr_vars(value, &mut vars);
            for name in &created {
                if vars.contains(name) {
                    notifications.push(Notification::new(
                        NotificationKind::CreateSelfReference,
                        format!(
                            "Creating an entity (`{name}`) and referencing that entity \
                             in a property definition in the same CREATE is deprecated."
                        ),
                    ));
                }
            }
        }
    }
}

/// Projection clause slices shared by the ambiguous-reference and
/// complex-reference projection-subclause detectors.
struct ProjectionSlice<'a> {
    distinct: bool,
    items: &'a [Projection],
    order: &'a [OrderItem],
    where_clause: Option<&'a Expr>,
}

impl<'a> ProjectionSlice<'a> {
    fn subclause_exprs(&self) -> Vec<&'a Expr> {
        self.order
            .iter()
            .map(|item| &item.expr)
            .chain(self.where_clause)
            .collect()
    }
}

fn projection_slice(clause: &relate_ir::Clause) -> Option<ProjectionSlice<'_>> {
    match clause {
        relate_ir::Clause::With {
            distinct,
            items,
            order,
            where_clause,
            ..
        } => Some(ProjectionSlice {
            distinct: *distinct,
            items: items.as_slice(),
            order: order.as_slice(),
            where_clause: where_clause.as_ref(),
        }),
        relate_ir::Clause::Return {
            distinct,
            items,
            order,
            ..
        } => Some(ProjectionSlice {
            distinct: *distinct,
            items: items.as_slice(),
            order: order.as_slice(),
            where_clause: None,
        }),
        _ => None,
    }
}

/// The projection-subclause ambiguous-reference deprecation
/// (ProjectionSubclauseAcceptance, GroupByAcceptance): an `ORDER BY`/`WHERE`
/// expression referencing a variable that a projection alias re-binds is an
/// *ambiguous* reference (01N01). A bare variable naming a projection alias is
/// the alias itself, not an ambiguous reference.
pub(super) fn observe_projection(ctx: &mut ShapeCtx<'_>, clause: &relate_ir::Clause) {
    let Some(slice) = projection_slice(clause) else {
        return;
    };
    if slice.items.is_empty() {
        return;
    }
    let subclause = slice.subclause_exprs();
    if subclause.is_empty() {
        return;
    }
    observe_ambiguous_references(ctx, slice.items, &subclause);
}

/// The projection-subclause complex-reference deprecation
/// (ProjectionSubclauseAcceptance, GroupByAcceptance): an `ORDER BY`/`WHERE`
/// expression containing a complex projection item expression as a proper
/// sub-expression is a *complex* reference (01N01). An aggregation is a
/// recognized sort key, not a complex projection item. Only applies under
/// implicit grouping or `DISTINCT`, where the subclause cannot see the
/// pre-projection scope.
fn observe_complex_projection(ctx: &mut ShapeCtx<'_>, slice: &ProjectionSlice<'_>) {
    if slice.items.is_empty() {
        return;
    }
    let subclause = slice.subclause_exprs();
    if subclause.is_empty() {
        return;
    }
    if slice.distinct || slice.items.iter().any(|item| is_agg_expr(&item.expr)) {
        observe_complex_references(ctx, slice.items, &subclause);
    }
}

/// Pre-rewrite statement scan: collect `01N01` complex projection-subclause
/// reference notifications from the un-rewritten `Query` before planner
/// restated-projection substitution replaces them with aliases, charging the
/// statement's shared [`WorkMeter`].
pub(super) fn collect_complex_subclause_refs(
    query: &relate_ir::Query,
    meter: &mut WorkMeter,
) -> Vec<Notification> {
    let mut notifications = Vec::new();
    relate_ir::walk_query(
        query,
        &mut |clause| {
            let Some(slice) = projection_slice(clause) else {
                return;
            };
            let mut ctx = ShapeCtx::new(&mut notifications, meter);
            observe_complex_projection(&mut ctx, &slice);
        },
        &mut |_| {},
        &mut |_| {},
    );
    notifications
}

/// The ambiguous-reference family: a subclause expression reading a
/// variable a projection item shadows (`WITH a.x AS a ORDER BY a.y`).
fn observe_ambiguous_references(ctx: &mut ShapeCtx<'_>, items: &[Projection], subclause: &[&Expr]) {
    let mut item_vars = HashSet::new();
    for item in items {
        expr_vars(&item.expr, &mut item_vars);
    }
    // The alias sets render once (the String sink the expr_vars probes
    // read); a bare alias reference compares by text.
    let aliases: HashSet<String> = items
        .iter()
        .filter_map(|item| item.alias.as_ref().map(|a| a.to_string()))
        .collect();
    let shadowing: BTreeSet<String> = items
        .iter()
        .filter_map(|item| {
            let alias = item.alias.as_ref()?;
            let alias_text = alias.to_string();
            if matches!(&item.expr, Expr::Variable(variable) if variable == alias) {
                return None;
            }
            item_vars
                .contains(alias_text.as_str())
                .then_some(alias_text)
        })
        .collect();
    // The (subclause expression, shadowing name) pairs the scan tests: the
    // family is declined past the shared budget, decided once here, while
    // the complex-reference family keeps its own guard. One wide dimension
    // therefore never silences the other family.
    if !ctx.meter.charge_pairs(subclause.len(), shadowing.len()) {
        return;
    }
    for expr in subclause {
        let bare_alias = matches!(expr, Expr::Variable(variable)
                if variable.with_str(|text| aliases.contains(text)));
        if bare_alias {
            continue;
        }
        let mut vars = HashSet::new();
        expr_vars(expr, &mut vars);
        for name in &shadowing {
            if vars.contains(name.as_str()) {
                ctx.notifications.push(Notification::new(
                    NotificationKind::AmbiguousSubclauseReference,
                    format!(
                        "The subclause expression contains an ambiguous reference to \
                         variable `{name}`; reference the projection item by an alias \
                         or use the GROUP BY clause."
                    ),
                ));
            }
        }
    }
}

/// The complex-reference family: a subclause expression reading a complex
/// projection item's expression instead of its alias.
fn observe_complex_references(ctx: &mut ShapeCtx<'_>, items: &[Projection], subclause: &[&Expr]) {
    // The complex projection items, selected once. A per-pair loop would
    // re-run the shape test for every (subclause expression, item) pair, so
    // a large projection would pay for the same answer once per pair.
    let complex: Vec<(usize, &Projection)> = items
        .iter()
        .enumerate()
        .filter(|(_, item)| is_complex_projection_item(&item.expr))
        .collect();
    if complex.is_empty() {
        return;
    }
    for expr in subclause {
        for (index, item) in complex_references(ctx.meter, expr, &complex) {
            let text = item
                .source_text
                .clone()
                .unwrap_or_else(|| item.output_name(index));
            ctx.notifications.push(Notification::new(
                NotificationKind::ComplexSubclauseReference,
                format!(
                    "The subclause expression contains a reference to the complex \
                     projection item expression `{text}`; reference it by an alias."
                ),
            ));
        }
    }
}

/// The deprecated `MERGE` self-reference (`MERGE (a {prop: a.prop})`):
/// the pattern's property map reads the entity it merges.
pub(super) fn observe_merge(ctx: &mut ShapeCtx<'_>, pattern: &PathPattern) {
    if let Some(name) = merge_self_reference(pattern) {
        ctx.notifications.push(Notification::new(
            NotificationKind::MergeSelfReference,
            format!(
                "Merging an entity (`{name}`) and referencing that entity in a \
                 property definition in the same MERGE is deprecated."
            ),
        ));
    }
}

/// The variable a MERGE pattern reads from its own property map
/// (`MERGE (a {prop: a.prop})`), if any. MERGE patterns are simple,
/// non-quantified paths, so the compact node/relationship views hold
/// every payload exactly once.
fn merge_self_reference(pattern: &PathPattern) -> Option<String> {
    let elements = pattern
        .nodes
        .iter()
        .map(|node| (node.variable.as_ref(), node.properties.as_ref()))
        .chain(
            pattern
                .rels
                .iter()
                .map(|rel| (rel.variable.as_ref(), rel.properties.as_ref())),
        );
    for (variable, properties) in elements {
        let (Some(variable), Some(properties)) = (variable, properties) else {
            continue;
        };
        let mut vars = HashSet::new();
        expr_vars(properties, &mut vars);
        if variable.with_str(|text| vars.contains(text)) {
            return Some(variable.to_string());
        }
    }
    None
}

/// The scope-less `CALL { … }` subquery deprecation.
pub(super) fn observe_call_subquery(ctx: &mut ShapeCtx<'_>, scope: &CallScope) {
    if !scope.has_scope_clause() {
        ctx.notifications.push(Notification::new(
            NotificationKind::CallSubqueryWithoutScope,
            "The `CALL { … }` subquery has no variable scope clause.",
        ));
    }
}

/// Whether a projection item is a *complex* expression — one the ORDER
/// BY/WHERE deprecation asks to be aliased. A bare variable, a literal and
/// a parameter are simple; an aggregate is a recognized sort key.
fn is_complex_projection_item(expr: &Expr) -> bool {
    !is_agg_call(expr)
        && !matches!(
            expr,
            Expr::RuntimeValue(_)
                | Expr::Null
                | Expr::Bool(_)
                | Expr::Int(_)
                | Expr::Float(_)
                | Expr::String(_)
                | Expr::Parameter(_)
                | Expr::Variable(_)
                | Expr::Star
                | Expr::CountStar
        )
}

/// The complex projection items `expr` contains as a *proper* sub-expression,
/// in projection order.
///
/// One pre-order walk of the expression's children: every visited node is
/// tested against the still-unmatched candidates, and a match drops its
/// candidate so the walk never re-tests a pair. Nothing is materialized, so
/// the walk answers every candidate per expression rather than once per
/// (expression, item) pair.
///
/// The walk's cost is nodes × items, so it declines once that product passes
/// [`WorkMeter`]: a wide projection ordered by a wide
/// expression would otherwise pin a core, and a partial answer (some
/// references reported) would be no more truthful than none.
///
/// The root is skipped by walking `expr.children()`: an expression equal to
/// the whole subclause expression is the projection item itself, a
/// recognized sort key rather than a reference. Identity would be a cheaper
/// key than the structural comparison, but it is not available here: `visit`
/// hands the callback borrows that cannot escape the closure, and lowering
/// builds `ORDER BY` expressions from a separately parsed syntax tree, so
/// the same expression reaches this check as a structural copy rather than a
/// shared node.
fn complex_references<'a>(
    meter: &mut WorkMeter,
    expr: &Expr,
    candidates: &[(usize, &'a Projection)],
) -> Vec<(usize, &'a Projection)> {
    if candidates.is_empty() {
        return Vec::new();
    }
    // Count the visited nodes first — a comparison-free walk — so a
    // pathological nodes × items pair declines before any of the pair work
    // rather than partway through it.
    let mut nodes = 0usize;
    for child in expr.children() {
        child.visit(&mut |_| nodes += 1);
    }
    if !meter.charge_pairs(nodes, candidates.len()) {
        return Vec::new();
    }
    let mut matched = vec![false; candidates.len()];
    for child in expr.children() {
        child.visit(&mut |node| {
            for (position, (_, item)) in candidates.iter().enumerate() {
                if !matched[position] && node == &item.expr {
                    matched[position] = true;
                }
            }
        });
    }
    candidates
        .iter()
        .zip(matched)
        .filter_map(|(candidate, matched)| matched.then_some(*candidate))
        .collect()
}

/// Whether a relationship type expression admits no single type: the
/// exactly-one-type universe is the expression's own names plus one fresh
/// name no literal mentions. A dynamic part makes the answer undecidable
/// here, so it declines (returns `false`).
///
/// The check tries every candidate type against the whole expression, so its
/// cost is candidates × expression nodes. Every candidate can fail — that is
/// what an unsatisfiable expression is — so nothing short-circuits. Past
/// [`WorkMeter`] the check declines (returns `false`, emitting
/// no notification): a wide crafted conjunction must not pin a core.
fn type_expression_unsatisfiable(expr: &LabelExpr, meter: &mut WorkMeter) -> bool {
    // A dynamic `all`/default quantifier over a literal list of two or
    // more distinct types is the same unsatisfiable intersection the
    // static `&` spelling is (TCK DynamicTypesAcceptance): relationships
    // have exactly one type, so no single type satisfies both members.
    if dynamic_all_types_unsatisfiable(expr) {
        return true;
    }
    let mut names = BTreeSet::new();
    collect_label_names(expr, &mut names);
    let candidate_count = names.len() + 1;
    if !meter.charge_pairs(candidate_count, label_expression_size(expr)) {
        return false;
    }
    let mut candidates: Vec<Option<&str>> = names.iter().map(|name| Some(name.as_str())).collect();
    candidates.push(None);
    // The first candidate's evaluation visits every node, so a dynamic
    // member anywhere makes the first call `None` and declines the check.
    let mut satisfiable = false;
    for candidate in candidates {
        match label_expression_satisfied(expr, candidate) {
            Some(true) => satisfiable = true,
            Some(false) => {}
            None => return false,
        }
    }
    !satisfiable
}

/// Whether a relationship type expression is a dynamic `all`/default
/// quantifier over a literal list naming two or more distinct types — the
/// runtime spelling of the unsatisfiable intersection the static `&` form
/// spells. A non-literal (or non-string) member, a single distinct name,
/// or an `any` quantifier stays undecidable here; an unsatisfiable `And`
/// member makes the whole conjunction unsatisfiable, while an `Or` member
/// does not (the other side may hold).
fn dynamic_all_types_unsatisfiable(expr: &LabelExpr) -> bool {
    match expr {
        LabelExpr::Dynamic { expr, quantifier } => {
            matches!(
                quantifier,
                DynamicLabelQuantifier::All | DynamicLabelQuantifier::Default
            ) && literal_type_names(expr).is_some_and(|names| names.len() > 1)
        }
        LabelExpr::And(items) => items.iter().any(dynamic_all_types_unsatisfiable),
        LabelExpr::Label(_) | LabelExpr::Wildcard | LabelExpr::Not(_) | LabelExpr::Or(_) => false,
    }
}

/// The distinct names a literal list names, or `None` when the expression
/// is not a list of string literals (a parameter, a variable, a mixed
/// list — the runtime fact the caller declines on).
fn literal_type_names(expr: &Expr) -> Option<BTreeSet<String>> {
    let Expr::List(items) = expr else {
        return None;
    };
    items
        .iter()
        .map(|item| match item {
            Expr::String(name) => Some(name.clone()),
            _ => None,
        })
        .collect()
}

/// The expression's node count — the per-candidate cost of
/// [`label_expression_satisfied`].
fn label_expression_size(expr: &LabelExpr) -> usize {
    match expr {
        LabelExpr::Label(_) | LabelExpr::Wildcard | LabelExpr::Dynamic { .. } => 1,
        LabelExpr::Not(inner) => 1 + label_expression_size(inner),
        LabelExpr::And(items) | LabelExpr::Or(items) => {
            1 + items.iter().map(label_expression_size).sum::<usize>()
        }
    }
}

/// The expression's truth under a relationship whose single type is
/// `candidate`; `None` is a type the expression does not name. The result
/// is `None` when the expression holds a dynamic label (its truth is a
/// runtime fact), so the undecidable case is the callee's typed answer, not
/// a caller-side guard. Every node is visited (no short-circuit), so the
/// `None` surfaces whatever the candidate.
fn label_expression_satisfied(expr: &LabelExpr, candidate: Option<&str>) -> Option<bool> {
    Some(match expr {
        LabelExpr::Label(name) => name.with_str(|text| candidate == Some(text)),
        LabelExpr::Wildcard => true,
        LabelExpr::Not(inner) => !label_expression_satisfied(inner, candidate)?,
        LabelExpr::And(items) => {
            let mut all = true;
            for item in items {
                all &= label_expression_satisfied(item, candidate)?;
            }
            all
        }
        LabelExpr::Or(items) => {
            let mut any = false;
            for item in items {
                any |= label_expression_satisfied(item, candidate)?;
            }
            any
        }
        LabelExpr::Dynamic { .. } => return None,
    })
}

#[cfg(test)]
#[path = "shape_tests.rs"]
mod tests;

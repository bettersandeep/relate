//! A statement-volatile key in a `MATCH` evaluates once per entering row
//! (ADR-0851).
//!
//! `MATCH (p:Person {id: toInteger(rand() * 1000) + 1})` reads its key in
//! more than one place — the index lookup that finds the candidates, the
//! per-candidate property check, a residual `WHERE` — and each read of a
//! volatile call answers a fresh value, so the lookup's key and the
//! check's key disagree and the clause matches nothing. This pass hoists
//! each maximal volatile, variable-free subexpression of a `MATCH`'s
//! patterns and `WHERE` into a `WITH` placed ahead of the clause, and the
//! clause reads the bound name instead: one value per entering row,
//! whatever plan serves the clause.
//!
//! Declines (the clause keeps today's behavior) when:
//! - a `*` projection follows in the part — the hidden name would be
//!   carried into `RETURN *` / `WITH *`;
//! - rows enter the part and the clause leads it — a leading `WITH` would
//!   read as an importing `WITH`.
//!
//! A path pattern that holds a quantified path pattern is left whole: its
//! interior predicates evaluate once per iteration. A `MATCH` carrying a
//! `SEARCH` clause is left whole. The pass runs on each stage's top-level
//! parts only: a `MATCH` inside a nested body (`CALL { … }`, an
//! `EXISTS`/`COUNT`/`COLLECT` subquery, `FOREACH`, a `WHEN` branch) keeps
//! today's behavior.
//!
//! A map literal keeps its shape: its entry values hoist, never the map.
//! Only subexpressions that read no variable are hoisted, and the descent
//! never enters a per-element body (a comprehension, quantifier or
//! `reduce` body evaluates once per element, so its volatile calls must
//! not collapse to one value). A call that mixes with a row variable keeps
//! the mix in place and only its variable-free volatile parts hoist
//! (`p.x + rand()` becomes `p.x + <hoisted>`).

use std::collections::HashSet;
use std::convert::Infallible;

use relate_core::is_statement_volatile;
use relate_ir::{
    clause_patterns, map_projection_shorthand_names, mentions_any_variable,
    pattern_anchor_variables, try_map_scope_children, walk_clauses, ChildScope, Clause, Expr,
    PatternElement, Projection, WithOrigin,
};
use relate_names::SmallName;

use crate::rewrite_exprs::{rewrite_opt_expr, rewrite_pattern_exprs};

/// Mints the hidden names of one part: a counter, skipping every name the
/// part already reads or binds through a pattern (a backtick identifier can
/// spell any name, so no spelling is unwritable — only a skipped collision
/// is safe). A name a `WITH` or `UNWIND` alias binds and nothing reads is
/// harmless to shadow, so aliases are not collected.
struct Namer {
    next: usize,
    taken: HashSet<String>,
}

impl Namer {
    /// A namer that avoids every name `clauses` read, or bind through a
    /// pattern.
    fn of_part(clauses: &[Clause]) -> Self {
        let mut taken = HashSet::new();
        let mut pattern_bound = Vec::new();
        walk_clauses(
            clauses,
            &mut |clause| {
                for pattern in clause_patterns(clause) {
                    pattern_bound.extend(
                        pattern_anchor_variables(pattern)
                            .iter()
                            .map(|n| n.to_string()),
                    );
                }
            },
            &mut |expr| match expr {
                // `walk_clauses` already descends into every expression and
                // nested subquery; reading only the current leaf keeps name
                // collection linear instead of re-walking every subtree.
                Expr::Variable(v) => {
                    taken.insert(v.to_string());
                }
                Expr::MapProjection { items, .. } => {
                    for name in map_projection_shorthand_names(items) {
                        taken.insert(name.to_string());
                    }
                }
                _ => {}
            },
            &mut |_| {},
        );
        taken.extend(pattern_bound);
        Namer { next: 0, taken }
    }

    fn fresh(&mut self) -> SmallName {
        loop {
            let candidate = format!(" vol{}", self.next);
            self.next += 1;
            if self.taken.insert(candidate.clone()) {
                return SmallName::from_name(&candidate);
            }
        }
    }
}

/// Whether a call is a statement-volatile builtin.
pub(crate) fn is_volatile_call(expr: &Expr) -> bool {
    matches!(expr, Expr::Function { name, .. } if name.with_str(is_statement_volatile))
}

/// A subexpression this pass may hoist whole: it contains a volatile
/// call, reads no variable, binds no scope of its own, and is not a map
/// literal (whose shape a pattern needs to keep).
fn hoistable(expr: &Expr) -> bool {
    !matches!(expr, Expr::Map(_))
        && expr.any(&mut is_volatile_call)
        && !mentions_any_variable(expr)
        && !expr.any(&mut |e| e.is_scope_bearing())
}

/// Replace each maximal hoistable subexpression of `expr` with a reference
/// to a fresh hidden name, appending the replaced expression to `out`.
fn hoist(expr: &mut Expr, namer: &mut Namer, out: &mut Vec<Projection>) {
    if hoistable(expr) {
        let name = namer.fresh();
        let taken = std::mem::replace(expr, Expr::Variable(name.clone()));
        out.push(Projection {
            expr: taken,
            alias: Some(name),
            source_text: None,
        });
        return;
    }
    if expr.is_scope_bearing() {
        return;
    }
    let Ok(rebuilt) = try_map_scope_children::<Infallible>(expr, &mut |child, scope| {
        let mut child = child.clone();
        // a per-element body evaluates once per element: leave it whole
        if matches!(scope, ChildScope::Enclosing) {
            hoist(&mut child, namer, out);
        }
        Ok(child)
    });
    *expr = rebuilt;
}

/// Hoist the volatile keys of every eligible `MATCH` in `clauses` into a
/// `WITH` ahead of it. `entering_rows` is whether rows enter the part from
/// outside (a `NEXT` stage, a subquery import).
pub(crate) fn hoist_volatile_match_keys(clauses: &mut Vec<Clause>, entering_rows: bool) {
    // A clause is eligible when no `*` projection follows it, and — with
    // rows entering — when it does not lead the part.
    let after_last_star = clauses
        .iter()
        .rposition(carries_star)
        .map_or(0, |index| index + 1);
    let first_eligible = after_last_star.max(usize::from(entering_rows));
    if !clauses[first_eligible..]
        .iter()
        .any(|c| matches!(c, Clause::Match { search: None, .. }))
    {
        return;
    }
    let mut namer = Namer::of_part(clauses);
    let mut i = first_eligible;
    while i < clauses.len() {
        let mut hoisted = Vec::new();
        hoist_match(&mut clauses[i], &mut namer, &mut hoisted);
        if !hoisted.is_empty() {
            if i > 0 {
                hoisted.insert(
                    0,
                    Projection {
                        expr: Expr::Star,
                        alias: None,
                        source_text: None,
                    },
                );
            }
            clauses.insert(
                i,
                Clause::With {
                    distinct: false,
                    group_by: None,
                    items: hoisted,
                    order: Vec::new(),
                    skip: None,
                    limit: None,
                    where_clause: None,
                    origin: WithOrigin::Explicit,
                },
            );
            i += 1;
        }
        i += 1;
    }
}

/// Hoist one clause's keys when it is a plain `MATCH`, appending the
/// projections the `WITH` ahead of it must bind to `out`.
fn hoist_match(clause: &mut Clause, namer: &mut Namer, out: &mut Vec<Projection>) {
    let Clause::Match {
        patterns,
        where_clause,
        search: None,
        ..
    } = clause
    else {
        return;
    };
    // The visitor protocol's `bool` is a decline signal; hoisting never
    // declines, so both traversals share this one statement of that.
    let mut visit = |e: &mut Expr| {
        hoist(e, namer, out);
        true
    };
    for pattern in patterns
        .iter_mut()
        .filter(|p| !p.elements.iter().any(is_quantified))
    {
        assert!(
            rewrite_pattern_exprs(pattern, &mut visit),
            "the hoisting visitor never declines"
        );
    }
    assert!(
        rewrite_opt_expr(where_clause, &mut visit),
        "the hoisting visitor never declines"
    );
}

/// Whether a pattern element is a quantified path pattern.
fn is_quantified(element: &PatternElement) -> bool {
    matches!(element, PatternElement::Quantified(_))
}

/// Whether a projecting clause carries a `*` — the hidden name would leak
/// through it.
fn carries_star(clause: &Clause) -> bool {
    match clause {
        Clause::With { items, .. } | Clause::Return { items, .. } => {
            items.iter().any(|item| matches!(item.expr, Expr::Star))
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn var(name: &str) -> Expr {
        Expr::Variable(SmallName::from_name(name))
    }

    fn call(name: &str, args: Vec<Expr>) -> Expr {
        Expr::Function {
            name: name.into(),
            distinct: false,
            args,
        }
    }

    fn namer() -> Namer {
        Namer {
            next: 0,
            taken: HashSet::new(),
        }
    }

    #[test]
    fn a_variable_free_volatile_call_hoists_whole() {
        let mut e = call("toInteger", vec![call("rand", vec![])]);
        let mut out = Vec::new();
        hoist(&mut e, &mut namer(), &mut out);
        assert_eq!(e, var(" vol0"));
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn a_volatile_call_beside_a_variable_stays_in_place() {
        let mut e = call("coalesce", vec![var("x"), call("rand", vec![])]);
        let mut out = Vec::new();
        hoist(&mut e, &mut namer(), &mut out);
        // the variable blocks the whole; the bare `rand()` argument hoists
        assert_eq!(out.len(), 1);
        assert_eq!(e, call("coalesce", vec![var("x"), var(" vol0")]));
    }

    #[test]
    fn a_map_literal_keeps_its_shape_and_hoists_its_values() {
        let mut e = Expr::Map(vec![("id".to_string(), call("rand", vec![]))]);
        let mut out = Vec::new();
        hoist(&mut e, &mut namer(), &mut out);
        assert_eq!(e, Expr::Map(vec![("id".to_string(), var(" vol0"))]));
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn a_deterministic_expression_is_untouched() {
        let mut e = call("abs", vec![Expr::Int(3)]);
        let before = e.clone();
        let mut out = Vec::new();
        hoist(&mut e, &mut namer(), &mut out);
        assert_eq!(e, before);
        assert!(out.is_empty());
    }

    /// The hoisted aliases of a planned single-part statement.
    fn hoisted_aliases(query: &str) -> Vec<String> {
        let plan = crate::plan_of(query);
        let [part] = plan.parts.as_slice() else {
            panic!("expected one part");
        };
        part.clauses
            .iter()
            .flat_map(|c| match c {
                Clause::With { items, .. } => items.as_slice(),
                _ => &[],
            })
            .filter_map(|p| p.alias.as_ref())
            .map(|alias| alias.to_string())
            .collect()
    }

    #[test]
    fn two_volatile_matches_in_one_part_mint_distinct_names() {
        assert_eq!(
            hoisted_aliases("MATCH (a:P {id: rand()}) MATCH (b:P {id: rand()}) RETURN a, b"),
            [" vol0", " vol1"]
        );
    }

    #[test]
    fn a_user_variable_spelled_like_the_hidden_name_is_never_shadowed() {
        assert_eq!(
            hoisted_aliases("MATCH (` vol0`:P) MATCH (b:P {id: rand()}) RETURN b"),
            [" vol1"]
        );
    }

    #[test]
    fn a_volatile_call_inside_a_per_element_body_is_not_hoisted() {
        // the comprehension mentions `p`, so it is not hoistable whole; its
        // body's `rand()` evaluates once per element and must stay there
        assert!(hoisted_aliases(
            "MATCH (p:P) WHERE size([x IN range(1, 10) WHERE rand() < 0.5 AND x < p.id | x]) > 0 \
             RETURN p"
        )
        .is_empty());
    }

    #[test]
    fn one_match_with_several_volatile_keys_hoists_each_under_its_own_name() {
        assert_eq!(
            hoisted_aliases("MATCH (a:P {id: rand(), k: rand()}) RETURN a"),
            [" vol0", " vol1"]
        );
    }

    #[test]
    fn a_quantified_path_pattern_is_left_whole() {
        assert!(hoisted_aliases(
            "MATCH (a:P) ((x)-[:R]->(y) WHERE y.v = rand()){1,2} (b) RETURN a"
        )
        .is_empty());
    }
}

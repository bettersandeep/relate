//! How a `COUNT`/`EXISTS` body part is spelled so that answering it never
//! holds the rows it is only counted by (ADR-0555): the part's conclusion is
//! replaced by an aggregate the clause engine folds as rows arrive, or, for
//! an existence that provably cannot hide an error, by a one-row page the
//! walk halts on.

use std::collections::BTreeMap;

use relate_core::{Error, Result, Value};
use relate_ir::{part_concluding_clause, BindingKinds, Clause, Expr, GroupBy, Projection};

use super::match_cap::return_with_suffix;
use super::QueryResult;

/// What the body's caller reads off a part's rows.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PartAnswer {
    /// Whether there are any (`EXISTS`).
    Existence,
    /// How many there are (`COUNT`).
    Cardinality,
}

/// A part respelled by [`fold_part`]: the clauses to run in its place, and
/// how their answer reads as the part's row count.
pub(super) enum FoldedPart {
    /// Concludes in a keyless `RETURN count(*), …`.
    Counted(Vec<Clause>),
    /// Concludes in `RETURN 1 LIMIT 1`: at most one row, present exactly
    /// when the part has any.
    FirstRow(Vec<Clause>),
}

impl FoldedPart {
    fn first_row(source: &[Clause]) -> Self {
        let mut folded = Vec::with_capacity(source.len() + 1);
        folded.extend_from_slice(source);
        folded.push(Clause::Return {
            distinct: false,
            group_by: GroupBy::Infer,
            items: vec![projected("folded", Expr::Int(1))],
            order: Vec::new(),
            skip: None,
            limit: Some(Expr::Int(1)),
        });
        Self::FirstRow(folded)
    }

    fn counted(source: &[Clause], fallible: &[&Expr]) -> Self {
        let mut items = Vec::with_capacity(1 + fallible.len());
        items.push(projected("folded", Expr::CountStar));
        // Named by position: two items may spell the same expression, and an
        // output row holds one value per name.
        items.extend(fallible.iter().enumerate().map(|(index, expr)| {
            let count = Expr::Function {
                name: "count".into(),
                distinct: false,
                args: vec![(*expr).clone()],
            };
            projected(&format!("folded{index}"), count)
        }));
        let mut folded = Vec::with_capacity(source.len() + 1);
        folded.extend_from_slice(source);
        folded.push(Clause::Return {
            distinct: false,
            group_by: GroupBy::Infer,
            items,
            order: Vec::new(),
            skip: None,
            limit: None,
        });
        Self::Counted(folded)
    }

    pub(super) fn clauses(&self) -> &[Clause] {
        match self {
            FoldedPart::Counted(clauses) | FoldedPart::FirstRow(clauses) => clauses,
        }
    }

    /// Decode `result` according to the requested `answer`; a `FirstRow` page
    /// can only answer [`PartAnswer::Existence`].
    pub(super) fn rows(&self, answer: PartAnswer, result: QueryResult) -> Result<usize> {
        match (self, answer) {
            (FoldedPart::FirstRow(_), PartAnswer::Existence) => Ok(result.rows.len()),
            (FoldedPart::FirstRow(_), PartAnswer::Cardinality) => Err(Error::Internal(
                "FirstRow folded part cannot answer Cardinality".to_string(),
            )),
            (FoldedPart::Counted(_), _) => match result.rows.as_slice() {
                [row] => match row.first() {
                    Some(Value::Int(n)) => usize::try_from(*n).map_err(|_| {
                        Error::Internal("folded count(*) returned a negative integer".to_string())
                    }),
                    _ => Err(Error::Internal(
                        "folded count(*) row was not led by an integer".to_string(),
                    )),
                },
                _ => Err(Error::Internal(
                    "keyless RETURN count(*) did not answer a single row".to_string(),
                )),
            },
        }
    }
}

/// The part's row source and the expressions its conclusion evaluates per
/// row, when the conclusion yields one row per source row.
struct Conclusion<'a> {
    source: &'a [Clause],
    items: &'a [Projection],
}

/// Decodes a part whose row count is its source's: one concluding in a
/// `MATCH`, or in a `RETURN` over a `MATCH`, `UNWIND` or `WITH` that neither
/// groups, aggregates, orders nor pages. `DISTINCT` changes how many rows
/// there are, never whether there are any, so it is admitted for
/// [`PartAnswer::Existence`] alone. A hand-built `MATCH` with no pattern
/// passes its driving rows through, which the clause engine's count of
/// matched rows does not see, so it declines.
fn conclusion(clauses: &[Clause], answer: PartAnswer) -> Option<Conclusion<'_>> {
    let (source, items) = match part_concluding_clause(clauses) {
        Clause::Match { .. } => (clauses, &[][..]),
        ret @ Clause::Return { .. } => {
            let ret = return_with_suffix(ret)?;
            if !ret.row_preserving() || (ret.distinct && answer == PartAnswer::Cardinality) {
                return None;
            }
            (&clauses[..clauses.len() - 1], ret.items)
        }
        _ => return None,
    };
    match source.last()? {
        Clause::Match { patterns, .. } if patterns.is_empty() => None,
        Clause::Match { .. } | Clause::Unwind { .. } | Clause::With { .. } => {
            Some(Conclusion { source, items })
        }
        _ => None,
    }
}

/// Whether [`fold_part`] respells a part concluding like `clauses`.
pub(super) fn folds(clauses: &[Clause], answer: PartAnswer) -> bool {
    conclusion(clauses, answer).is_some()
}

/// What a part's conclusion must still do to surface every error.
struct Safety<'a> {
    /// The items that could raise, evaluated for every row.
    fallible: Vec<&'a Expr>,
    /// Whether the part may stop at its first row.
    first_row: bool,
}

impl<'a> Safety<'a> {
    /// The verdict under `kinds`, the live bindings after `source`. Kinds
    /// only ever prove more: a name `kinds` lacks keeps its reader fallible.
    fn of(
        source: &[Clause],
        items: &'a [Projection],
        params: &BTreeMap<String, Value>,
        answer: PartAnswer,
        kinds: &BindingKinds,
    ) -> Self {
        let fallible = kinds.projection_items_that_can_raise(items, params);
        let first_row = answer == PartAnswer::Existence
            && fallible.is_empty()
            && source.iter().all(|clause| {
                clause.plain_match_with_where().is_some_and(|plain| {
                    kinds.match_parts_cannot_raise_with_params(
                        plain.patterns,
                        plain.where_clause,
                        params,
                    )
                })
            });
        Self {
            fallible,
            first_row,
        }
    }
}

/// Respell a part so its rows are folded as they are produced instead of
/// collected for the caller to measure. `None` runs the part as written.
///
/// No error is hidden (ADR-0809 §4). A projection item that could raise is
/// still evaluated for every row, as the argument of a `count` beside the
/// `count(*)`; only items proven raise-free are dropped. An existence stops
/// at its first row only when every source clause is a plain `MATCH` and
/// nothing the part evaluates can raise.
pub(super) fn fold_part(
    clauses: &[Clause],
    params: &BTreeMap<String, Value>,
    answer: PartAnswer,
) -> Option<FoldedPart> {
    let Conclusion { source, items } = conclusion(clauses, answer)?;
    // The body runs once per outer row, so the kinds' map is built only for
    // a part that names a binding it must prove live: under no kinds at all,
    // literals, bare variables and predicate-free patterns are raise-free.
    let bare = Safety::of(source, items, params, answer, &BindingKinds::new());
    let Safety {
        fallible,
        first_row,
    } = if bare.first_row || (answer == PartAnswer::Cardinality && bare.fallible.is_empty()) {
        bare
    } else {
        let mut kinds = BindingKinds::new();
        for clause in source {
            // Every name counts as bound before an `OPTIONAL MATCH`: the
            // conservative answer, which only keeps more items evaluated.
            kinds.advance_clause(clause, |_| true);
        }
        Safety::of(source, items, params, answer, &kinds)
    };
    Some(if first_row {
        FoldedPart::first_row(source)
    } else {
        FoldedPart::counted(source, &fallible)
    })
}

fn projected(name: &str, expr: Expr) -> Projection {
    Projection {
        expr,
        alias: Some(name.into()),
        source_text: None,
    }
}

#[cfg(test)]
mod tests {
    use relate_front::parse_and_lower;

    use super::*;

    /// How a body folds: `-` as written, `1` first row, `n` the number of
    /// items kept beside `count(*)`.
    fn shape(body: &str, answer: PartAnswer) -> String {
        let query = parse_and_lower(body).unwrap_or_else(|e| panic!("{body}: {e}"));
        let clauses = &query.parts[0].clauses;
        let folded = fold_part(clauses, &BTreeMap::new(), answer);
        assert_eq!(folded.is_some(), folds(clauses, answer), "{body}");
        match folded {
            None => "-".to_string(),
            Some(FoldedPart::FirstRow(_)) => "first".to_string(),
            Some(FoldedPart::Counted(clauses)) => {
                let Some(Clause::Return { items, .. }) = clauses.last() else {
                    panic!("{body}: a folded part concludes in a RETURN");
                };
                format!("count+{}", items.len() - 1)
            }
        }
    }

    #[test]
    fn each_conclusion_folds_as_its_answer_allows() {
        for (body, count, exists) in [
            ("MATCH (a)-[:R]->(c) RETURN c", "count+0", "first"),
            ("MATCH (a)-[:R]->(c) RETURN *", "count+0", "first"),
            (
                "MATCH (a)-[:R]->(c) RETURN c.id AS i, 1 AS o",
                "count+0",
                "first",
            ),
            (
                "MATCH (a)-[:R]->(b) MATCH (b)-[:R]->(c) RETURN a.id AS i",
                "count+0",
                "first",
            ),
            (
                "MATCH (a)-[:R]->(b) MATCH (b)-[:R]->(c) WHERE a.id = 1 RETURN c",
                "count+0",
                "first",
            ),
            // An expression that can raise is kept, one count per item.
            (
                "MATCH (a)-[:R]->(c) RETURN 1/c.id AS x",
                "count+1",
                "count+1",
            ),
            (
                "MATCH (a)-[:R]->(c) RETURN 1/c.id AS x, c, 1/c.id AS y",
                "count+2",
                "count+2",
            ),
            // A source that can raise never stops early.
            (
                "MATCH (a)-[:R]->(c) WHERE 1/c.id = 1 RETURN c",
                "count+0",
                "count+0",
            ),
            (
                "MATCH (a)-[:R]->(c WHERE 1/c.id = 1) RETURN c",
                "count+0",
                "count+0",
            ),
            (
                "MATCH (a) WHERE 1/a.id = 1 MATCH (a)-[:R]->(c) RETURN c",
                "count+0",
                "count+0",
            ),
            // Neither does one that is not all plain MATCH.
            (
                "OPTIONAL MATCH (a)-[:R]->(c) RETURN c",
                "count+0",
                "count+0",
            ),
            ("MATCH (a)-[:R]->(c) WITH c RETURN c", "count+0", "count+0"),
            ("UNWIND [1, 0] AS x RETURN x", "count+0", "count+0"),
            ("UNWIND [1, 0] AS x RETURN 1/x AS y", "count+1", "count+1"),
            // DISTINCT decides how many, not whether any.
            ("MATCH (a)-[:R]->(c) RETURN DISTINCT c", "-", "first"),
            // Shapes whose row count is not the source's.
            ("MATCH (a)-[:R]->(c) RETURN count(c) AS n", "-", "-"),
            ("MATCH (a)-[:R]->(c) RETURN c LIMIT 3", "-", "-"),
            ("MATCH (a)-[:R]->(c) RETURN c SKIP 3", "-", "-"),
            ("MATCH (a)-[:R]->(c) RETURN c ORDER BY c.id", "-", "-"),
            ("RETURN 1 AS x", "-", "-"),
        ] {
            assert_eq!(shape(body, PartAnswer::Cardinality), count, "COUNT {body}");
            assert_eq!(shape(body, PartAnswer::Existence), exists, "EXISTS {body}");
        }
    }
}

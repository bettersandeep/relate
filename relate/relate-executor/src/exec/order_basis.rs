//! The order a clause's candidate stream already arrives in, so a full
//! `ORDER BY … LIMIT` window can stop the stream (ADR-0853).

use std::collections::HashSet;

use relate_ir::{
    cannot_fail_over_node, collect_safe_element_vars, id_call_variable, var_prop, Expr, OrderItem,
    Projection,
};
use relate_names::SmallName;

use super::scope::{names_output, reads_incoming_only};
use crate::graph::Extremum;

/// What a start-node or relationship candidate stream is ordered by — the first
/// sort key of a window the walk may stop once it is full.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum OrderBasis {
    /// `id(var)` ascending (`Min`) or descending (`Max`): the order an
    /// id-ordered node or relationship scan delivers. A full window stops the
    /// scan at once — no later id enters it. `extra_vars` names any other
    /// variables projected by safe element expressions (e.g. `a`, `b` in
    /// `MATCH (a)-[r]->(b) RETURN id(r), id(a), id(b) ORDER BY id(r)`).
    Id {
        var: SmallName,
        direction: Extremum,
        extra_vars: Vec<SmallName>,
    },
    /// `var.key` from its smallest (`Min`) or largest (`Max`) end: the order a range index walk
    /// delivers its buckets in. A full window stops the walk at a bucket
    /// boundary, where every later candidate is strictly worse on the first
    /// key.
    Property {
        var: SmallName,
        key: SmallName,
        direction: Extremum,
    },
    /// `point.distance(var.key, origin)` ascending, `origin` a row-invariant
    /// expression: the order a nearest walk over a POINT index delivers its
    /// tie groups in (REL8-3564). A full window stops the walk after a
    /// group, where every later candidate is strictly farther.
    Nearest {
        var: SmallName,
        key: SmallName,
        origin: Box<Expr>,
    },
}

impl OrderBasis {
    /// The node variable the basis orders.
    pub(crate) fn var(&self) -> &SmallName {
        match self {
            OrderBasis::Id { var, .. }
            | OrderBasis::Property { var, .. }
            | OrderBasis::Nearest { var, .. } => var,
        }
    }
}

/// The basis a clause's `ORDER BY` names, when a candidate stream of that
/// order exists and stopping it cannot change what the clause raises.
///
/// Every sort key must resolve to an expression over the incoming node alone —
/// either directly (referencing no variable in `shadowed`), or by resolving
/// bare variable keys that unambiguously name a projected alias (e.g.
/// `RETURN n.k AS val ORDER BY val` or `RETURN id(n) AS nid ORDER BY nid`)
/// while declining compound expressions over shadowed names or ambiguous
/// aliases. Every projected item and every resolved key must be an expression
/// over the one node that cannot fail: the stream stops reading rows past the
/// page, so an expression that could raise on one of them keeps the full scan.
/// A first key `id(var)` ascending or descending is an id basis (further keys
/// are not tolerated: ties on an id do not exist, so none appear); a first key
/// `var.key` either way is a property basis, and later keys break ties inside
/// a bucket.
pub(crate) fn order_basis_of(
    order: &[OrderItem],
    items: &[Projection],
    shadowed: &HashSet<String>,
) -> Option<OrderBasis> {
    let first = order.first()?;
    let direction = if first.ascending {
        Extremum::Min
    } else {
        Extremum::Max
    };
    let resolved: Vec<&Expr> = order
        .iter()
        .map(|k| resolve_projected_order_expr(&k.expr, items, shadowed))
        .collect::<Option<Vec<_>>>()?;
    let first_expr = *resolved.first()?;
    if let Some(basis) = nearest_basis_of(first_expr, direction, items, &resolved) {
        return Some(basis);
    }
    if let Some(var) = id_call_variable(first_expr) {
        return id_basis_of(var, direction, items, &resolved);
    }
    let (var, key) = var_prop(first_expr)?;
    property_basis_of(var, key, direction, items, &resolved)
}

/// Resolve one `ORDER BY` key expression against the clause's projected items
/// and precomputed `shadowed` name set:
/// - A bare variable that unambiguously matches one item's explicit alias
///   (or, unaliased, its output column name) resolves to that item's
///   incoming expression (e.g. `n.k AS val` → `n.k`, `id(n) AS nid` → `id(n)`).
/// - A bare variable matching multiple aliases is ambiguous and returns `None`.
/// - Any other expression is accepted only if none of its referenced variables
///   are in `shadowed` (so it reads the incoming row directly).
fn resolve_projected_order_expr<'a>(
    expr: &'a Expr,
    items: &'a [Projection],
    shadowed: &HashSet<String>,
) -> Option<&'a Expr> {
    if let Expr::Variable(name) = expr {
        // A name two items answer to is ambiguous.
        let named = name.with_str(|text| {
            let mut named = items
                .iter()
                .enumerate()
                .filter(|(index, item)| names_output(item, *index, text))
                .map(|(_, item)| item);
            (named.next(), named.next())
        });
        match named {
            (Some(item), None) => return Some(&item.expr),
            (None, None) => {}
            _ => return None,
        }
    }
    reads_incoming_only(expr, shadowed).then_some(expr)
}

fn id_basis_of(
    var: &SmallName,
    direction: Extremum,
    items: &[Projection],
    order: &[&Expr],
) -> Option<OrderBasis> {
    if order.len() != 1 {
        return None;
    }
    let mut extra_vars = Vec::new();
    for item in items {
        if !collect_safe_element_vars(&item.expr, var, &mut extra_vars) {
            return None;
        }
    }
    Some(OrderBasis::Id {
        var: var.clone(),
        direction,
        extra_vars,
    })
}

fn property_basis_of(
    var: &SmallName,
    key: &SmallName,
    direction: Extremum,
    items: &[Projection],
    order: &[&Expr],
) -> Option<OrderBasis> {
    let safe = |expr: &Expr| cannot_fail_over_node(expr, var);
    (items.iter().all(|item| safe(&item.expr)) && order.iter().all(|k| safe(k))).then(|| {
        OrderBasis::Property {
            var: var.clone(),
            key: key.clone(),
            direction,
        }
    })
}

/// `ORDER BY point.distance(var.key, origin) [, …]` ascending with a
/// row-invariant `origin` (either argument order). Every projected item and
/// every other key must be raise-free over the node, or the very distance
/// call (its failure modes are ruled out by the arm's servability proof:
/// every node of the label posts one Cartesian-2D point).
fn nearest_basis_of(
    first: &Expr,
    direction: Extremum,
    items: &[Projection],
    order: &[&Expr],
) -> Option<OrderBasis> {
    if direction != Extremum::Min {
        return None;
    }
    let args = crate::eval::named_call(first, "point.distance", 2)?;
    let (var, key, origin) = match (var_prop(&args[0]), var_prop(&args[1])) {
        (Some((var, key)), None) => (var, key, &args[1]),
        (None, Some((var, key))) => (var, key, &args[0]),
        _ => return None,
    };
    if !crate::eval::bound_is_row_invariant(origin) {
        return None;
    }
    let safe = |expr: &Expr| cannot_fail_over_node(expr, var) || expr == first;
    (items.iter().all(|item| safe(&item.expr)) && order.iter().all(|k| safe(k))).then(|| {
        OrderBasis::Nearest {
            var: var.clone(),
            key: key.clone(),
            origin: Box::new(origin.clone()),
        }
    })
}

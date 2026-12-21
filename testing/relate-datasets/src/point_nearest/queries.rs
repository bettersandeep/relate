//! The query matrix (plan section B): the nearest query shape and its
//! syntactic perturbations, each with the full-scan reference text the
//! oracle runs.

use std::collections::BTreeMap;

use relate_core::{PointValue, Value};

use super::generate::{DatasetSpec, GenPoint, Origins, Srid};

/// What a nearest strategy is expected to do with a shape. The scan
/// strategy serves none of them; the field tells later strategies which
/// shapes must stay on the normal path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Expect {
    /// A strategy should serve this shape.
    Serve,
    /// A strategy must decline to the normal path (and stay correct).
    Decline,
    /// Either is acceptable; the answer must be correct.
    Either,
}

/// Where the origin is, relative to the data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OriginAt {
    Dense,
    Sparse,
    Outside,
}

impl OriginAt {
    fn name(self) -> &'static str {
        match self {
            OriginAt::Dense => "dense",
            OriginAt::Sparse => "sparse",
            OriginAt::Outside => "outside",
        }
    }
}

/// One measured query.
#[derive(Debug, Clone)]
pub struct QuerySpec {
    pub name: String,
    pub group: &'static str,
    pub k: u32,
    pub expect: Expect,
    /// The shape under test.
    pub text: String,
    /// The same answer through a plan no nearest strategy recognizes: the
    /// order key is `distance * 1.0`, never the bare alias.
    pub reference: String,
    pub params: BTreeMap<String, Value>,
}

/// The k values of the default matrix.
pub const DEFAULT_KS: [u32; 3] = [1, 10, 1000];

/// The `k` the filter/perturbation rows run at.
const SHAPE_K: u32 = 10;

fn origin_value(srid: Srid, p: &GenPoint) -> Value {
    Value::point(PointValue {
        srid: srid.code(),
        x: p.x,
        y: p.y,
        z: p.z,
    })
}

fn origin_literal(srid: Srid, p: &GenPoint) -> String {
    // `{:?}` is the shortest round-trip spelling and always carries a
    // decimal point or exponent, so it is a Cypher float literal.
    match (srid.is_geographic(), p.z) {
        (true, None) => format!("point({{longitude: {:?}, latitude: {:?}}})", p.x, p.y),
        (true, Some(z)) => format!(
            "point({{longitude: {:?}, latitude: {:?}, height: {:?}}})",
            p.x, p.y, z
        ),
        (false, None) => format!("point({{x: {:?}, y: {:?}}})", p.x, p.y),
        (false, Some(z)) => format!("point({{x: {:?}, y: {:?}, z: {:?}}})", p.x, p.y, z),
    }
}

/// How one shape spells itself; `render(true)` is the reference form.
#[derive(Clone)]
struct Shape {
    /// The MATCH pattern, e.g. `(p:Place)`.
    pattern: String,
    /// A clause `WHERE` body.
    where_clause: Option<String>,
    /// `point.distance(..)` call text, origin included.
    dist: String,
    /// The order key of the shape under test (`d` unless perturbed).
    key: String,
    /// Sort direction suffix and tie-break, e.g. ` DESC` or `, id`.
    order_tail: String,
    /// `SKIP n ` prefix of the paging tail, possibly empty.
    skip: String,
    k: u32,
}

impl Shape {
    fn render(&self, reference: bool) -> String {
        let key = if reference {
            format!("{} * 1.0", self.dist)
        } else {
            self.key.clone()
        };
        let wher = self
            .where_clause
            .as_ref()
            .map_or(String::new(), |w| format!(" WHERE {w}"));
        format!(
            "MATCH {}{wher} RETURN p.i AS id, {} AS d ORDER BY {key}{} {}LIMIT {}",
            self.pattern, self.dist, self.order_tail, self.skip, self.k
        )
    }
}

struct Builder {
    ks: Vec<u32>,
    out: Vec<QuerySpec>,
}

impl Builder {
    fn push(
        &mut self,
        name: String,
        group: &'static str,
        expect: Expect,
        shape: &Shape,
        params: BTreeMap<String, Value>,
    ) {
        self.out.push(QuerySpec {
            name,
            group,
            k: shape.k,
            expect,
            text: shape.render(false),
            reference: shape.render(true),
            params,
        });
    }
}

fn base(origin: &str, k: u32) -> Shape {
    let dist = format!("point.distance(p.p, {origin})");
    Shape {
        pattern: "(p:Place)".into(),
        where_clause: None,
        key: "d".into(),
        dist,
        order_tail: ", id".into(),
        skip: String::new(),
        k,
    }
}

/// The metres radius of the bounded-window row.
const BOUND_RADIUS: f64 = 50_000.0;

/// Build the matrix for one dataset. `only`, when set, keeps the queries
/// whose name contains it.
pub fn matrix(spec: &DatasetSpec, ks: &[u32], only: Option<&str>) -> Vec<QuerySpec> {
    let origins = Origins::of(spec);
    let srid = spec.srid;
    let mut b = Builder {
        ks: ks.to_vec(),
        out: Vec::new(),
    };
    let positions = [
        (OriginAt::Dense, origins.dense),
        (OriginAt::Sparse, origins.sparse),
        (OriginAt::Outside, origins.outside),
    ];
    // Core: k x literal-or-param x origin position, no filter.
    for k in b.ks.clone() {
        for (at, p) in positions {
            let lit = origin_literal(srid, &p);
            b.push(
                format!("core/k{k}/literal/{}", at.name()),
                "core",
                Expect::Serve,
                &base(&lit, k),
                BTreeMap::new(),
            );
            b.push(
                format!("core/k{k}/param/{}", at.name()),
                "core",
                Expect::Serve,
                &base("$o", k),
                BTreeMap::from([("o".to_string(), origin_value(srid, &p))]),
            );
        }
    }
    // Shapes and perturbations: dense origin, literal, one k.
    let k = SHAPE_K;
    let lit = origin_literal(srid, &origins.dense);
    let dense_param = BTreeMap::from([("o".to_string(), origin_value(srid, &origins.dense))]);
    let none = BTreeMap::new;
    let shaped = |f: &dyn Fn(&mut Shape)| {
        let mut s = base(&lit, k);
        f(&mut s);
        s
    };
    // Extra filters: selective / unselective, clause vs inline WHERE.
    for (tag, pred) in [("selective", "p.i % 1000 = 0"), ("unselective", "p.i >= 0")] {
        b.push(
            format!("filter/{tag}/clause"),
            "filter",
            Expect::Either,
            &shaped(&|s| s.where_clause = Some(pred.into())),
            none(),
        );
        b.push(
            format!("filter/{tag}/inline"),
            "filter",
            Expect::Either,
            &shaped(&|s| s.pattern = format!("(p:Place WHERE {pred})")),
            none(),
        );
    }
    b.push(
        "filter/bounded-radius".into(),
        "filter",
        Expect::Either,
        &shaped(&|s| {
            s.where_clause = Some(format!("{} < {:?}", s.dist, BOUND_RADIUS));
        }),
        none(),
    );
    // Perturbations that keep the recognised shape.
    b.push(
        "perturb/mirrored-args".into(),
        "perturb",
        Expect::Serve,
        &shaped(&|s| s.dist = format!("point.distance({lit}, p.p)")),
        none(),
    );
    b.push(
        "perturb/no-id-tiebreak".into(),
        "perturb",
        Expect::Serve,
        &shaped(&|s| s.order_tail = String::new()),
        none(),
    );
    b.push(
        "perturb/skip-limit".into(),
        "perturb",
        Expect::Serve,
        &shaped(&|s| s.skip = "SKIP 5 ".into()),
        none(),
    );
    // The same shape through `$param` with the dense origin.
    b.push(
        "perturb/param-mirrored".into(),
        "perturb",
        Expect::Serve,
        &{
            let mut s = base("$o", k);
            s.dist = "point.distance($o, p.p)".into();
            s
        },
        dense_param,
    );
    // Perturbations that must decline to the normal path.
    b.push(
        "decline/order-desc".into(),
        "decline",
        Expect::Decline,
        &shaped(&|s| s.order_tail = " DESC, id".into()),
        none(),
    );
    b.push(
        "decline/expression-key".into(),
        "decline",
        Expect::Decline,
        &shaped(&|s| s.key = format!("{} + 0", s.dist)),
        none(),
    );
    // 1-hop pattern with the window on p.
    b.push(
        "decline/one-hop".into(),
        "decline",
        Expect::Either,
        &shaped(&|s| s.pattern = "(p:Place)-[:NEAR]->(:Hub)".into()),
        none(),
    );
    b.out
        .into_iter()
        .filter(|q| only.is_none_or(|needle| q.name.contains(needle)))
        .collect()
}

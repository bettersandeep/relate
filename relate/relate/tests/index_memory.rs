//! Index memory gate (ADR-1062): what an index holds is bounded, flat under
//! churn, and returned when the index is dropped or the database closes.
//!
//! Measured with the workspace's counting allocator
//! (`relate_test_support::counting_alloc`), never RSS, so a run is
//! deterministic. Own binary because it installs a `#[global_allocator]`
//! (`docs/testing/test-binaries.md`); one `#[test]`, serial, because the
//! counters are process-global.
//!
//! Four checks over every index kind (range on a node and on a
//! relationship, text, fulltext, point, vector, unique-constraint backing;
//! the lookup indexes are built in and cannot be dropped, so they are not a case), on generated data at two sizes:
//! 1. cost per entry: live bytes an index holds per indexed entity, the
//!    slope between two sizes, against the committed `BASELINE` (a rise
//!    fails; a fall also fails until the baseline is lowered);
//! 2. churn flatness: rewriting every indexed value repeatedly does not
//!    grow the live bytes;
//! 3. drop/create flatness: repeating DROP INDEX / CREATE INDEX does not;
//! 4. reopen flatness: opening and closing a database holding the index
//!    does not.
//!
//! Fulltext and vector indexes build on their first query, so every case
//! forces the build with one query and asserts that it ran.
//!
//! Run: `cargo test -p relate --test index_memory -- --nocapture`.

use relate::{Connection, Database, Value};
use relate_test_support::counting_alloc::{live, Counting};

#[global_allocator]
static ALLOC: Counting = Counting;

const SMALL: usize = 2_000;
const LARGE: usize = 8_000;
/// Warm-up rounds before a flatness series is read: one-time caches, plan
/// cache, interned names, and the uniqueness table's first growth, which
/// completes by round 5 in every process measured (40 processes). The same
/// table also grows once, by 64 KiB, at a round that follows the process's
/// hash seed (8 to 59 in 40 processes, never twice within 8 rounds); a single
/// such step lifts one half of a series only and is not read as a leak.
const WARM: usize = 8;
const ROUNDS: usize = 8;
/// Drop/create cycles are cheap and a leak there grows by doubling steps, so
/// that series runs longer.
const DROP_CREATE_ROUNDS: usize = 64;
/// Largest net growth, in bytes, a flatness series may show over its
/// measured rounds.
const FLAT_BUDGET: i64 = 8 * 1024;
/// A per-entry cost may exceed its baseline by this share before it fails,
/// and may fall below it by this share before the baseline must be lowered.
const BAND_PCT: f64 = 3.0;
/// Absolute slack beside the band: baselines are rounded to half a byte, so
/// a zero baseline admits no more than half a byte per entry.
const SLACK_B: f64 = 0.5;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    RangeNode,
    /// A range index on a relationship property. No query plan reads one
    /// today (a relationship filter plans as `Expand` with a filter), so the
    /// engine keeps no structure for it beyond its catalog entry: the case
    /// pins that cost at zero, and a consumer that starts to materialize one
    /// fails the cost check until its real cost is judged.
    RangeRel,
    Text,
    Fulltext,
    Point,
    Vector,
    UniqueConstraint,
}

use Kind::*;

impl Kind {
    const ALL: [Kind; 7] = [
        RangeNode,
        RangeRel,
        Text,
        Fulltext,
        Point,
        Vector,
        UniqueConstraint,
    ];

    /// Committed bytes per indexed entity, rounded to the nearest 0.5,
    /// measured on the slope between `SMALL` and `LARGE` entities. Only goes
    /// down.
    fn baseline(self) -> f64 {
        match self {
            RangeNode => 162.5,
            RangeRel => 0.0,
            Text => 222.5,
            Fulltext => 251.0,
            Point => 162.0,
            Vector => 67.5,
            UniqueConstraint => 350.5,
        }
    }

    fn on_rel(self) -> bool {
        match self {
            RangeRel => true,
            RangeNode | Text | Fulltext | Point | Vector | UniqueConstraint => false,
        }
    }

    fn load(self, n: usize) -> String {
        let value = match self {
            RangeNode | RangeRel | UniqueConstraint => "i".to_string(),
            Text => "'val-' + toString(i)".to_string(),
            Fulltext => "'word' + toString(i % 97) + ' lorem ipsum ' + toString(i)".to_string(),
            Point => "point({x: toFloat(i % 1000), y: toFloat(i / 1000)})".to_string(),
            Vector => "vector([toFloat(i % 7), toFloat(i % 11), toFloat(i % 13), toFloat(i % 17)], 4, FLOAT32)".to_string(),
        };
        if self.on_rel() {
            format!(
                "UNWIND range(0, {}) AS i CREATE (:A)-[:R {{p: {value}}}]->(:B)",
                n - 1
            )
        } else {
            format!("UNWIND range(0, {}) AS i CREATE (:L {{p: {value}}})", n - 1)
        }
    }

    /// The statement that rewrites every indexed value to a new one.
    fn rewrite(self, round: usize) -> String {
        // `v` is the bound variable: the entity is a relationship or a node.
        let v = if self.on_rel() { "r" } else { "n" };
        let value = match self {
            RangeNode | RangeRel => format!("{} + {v}.p", round + 1),
            UniqueConstraint => format!("{} + {v}.p", 1_000_000 * (round + 1)),
            Text => format!("'r{round}-' + toString(id({v}))"),
            Fulltext => format!("'round{round} lorem ' + toString(id({v}) % 89)"),
            Point => format!("point({{x: toFloat(id({v}) % 900) + {round}, y: 1.0}})"),
            Vector => format!("vector([toFloat(id({v}) % 5), {round}.0, 1.0, 2.0], 4, FLOAT32)"),
        };
        if self.on_rel() {
            format!("MATCH ()-[r:R]->() SET r.p = {value}")
        } else {
            format!("MATCH (n:L) SET n.p = {value}")
        }
    }

    fn create(self) -> &'static str {
        match self {
            RangeNode => "CREATE INDEX ix FOR (n:L) ON (n.p)",
            RangeRel => "CREATE INDEX ix FOR ()-[r:R]-() ON (r.p)",
            Text => "CREATE TEXT INDEX ix FOR (n:L) ON (n.p)",
            Fulltext => "CREATE FULLTEXT INDEX ix FOR (n:L) ON EACH [n.p]",
            Point => "CREATE POINT INDEX ix FOR (n:L) ON (n.p)",
            Vector => "CREATE VECTOR INDEX ix FOR (n:L) ON (n.p) OPTIONS {indexConfig: {`vector.dimensions`: 4, `vector.similarity_function`: 'cosine'}}",
            UniqueConstraint => "CREATE CONSTRAINT ix FOR (n:L) REQUIRE n.p IS UNIQUE",
        }
    }

    fn drop(self) -> &'static str {
        match self {
            UniqueConstraint => "DROP CONSTRAINT ix",
            RangeNode | RangeRel | Text | Fulltext | Point | Vector => "DROP INDEX ix",
        }
    }

    /// One query that builds a lazily built index and proves it answers: its
    /// one count must be above zero.
    fn force_build(self) -> Option<&'static str> {
        match self {
            Fulltext => Some(
                "CALL db.index.fulltext.queryNodes('ix', 'lorem') YIELD node RETURN count(node)",
            ),
            Vector => Some(
                "CALL db.index.vector.queryNodes('ix', 3, [1.0, 2.0, 3.0, 4.0]) YIELD node RETURN count(node)",
            ),
            RangeNode | RangeRel | Text | Point | UniqueConstraint => None,
        }
    }
}

fn run(c: &mut Connection, q: &str) {
    c.query(q).unwrap_or_else(|e| panic!("`{q}` failed: {e}"));
}

/// Build a lazily built index with one query and assert the query found an
/// entry, so the index exists and answers; a kind built at creation has
/// nothing to force.
fn force_build(kind: Kind, c: &mut Connection) {
    if let Some(q) = kind.force_build() {
        let rows = c
            .query(q)
            .unwrap_or_else(|e| panic!("`{q}` failed: {e}"))
            .rows;
        assert!(
            matches!(rows.first().and_then(|r| r.first()), Some(Value::Int(n)) if *n > 0),
            "{kind:?}: the forcing query found no entry, so the index was not built: {rows:?}"
        );
    }
}

/// Create the index and build it.
fn make_index(kind: Kind, c: &mut Connection) {
    run(c, kind.create());
    force_build(kind, c);
}

/// Run `step` for every warm-up and measured round and return the live
/// bytes after each round from the last warm-up round on: the one place the
/// sampling policy lives.
fn sample(rounds: usize, mut step: impl FnMut(usize)) -> Vec<i64> {
    let mut series = Vec::with_capacity(rounds + 2);
    for round in 0..WARM + rounds {
        step(round);
        if round + 1 >= WARM {
            series.push(live());
        }
    }
    series
}

/// Growth of the floor of a series of live-byte readings.
fn growth(series: &[i64]) -> i64 {
    assert!(
        series.len() >= 2,
        "a flatness series needs at least two readings, got {}",
        series.len()
    );
    // The floor of two readings at the start, the middle and the end. A leak
    // lifts the floor in both halves; a table that grows once (a hash table
    // doubling, tombstones cleared on a seeded schedule) lifts it in one
    // half only, and a two-phase rhythm lifts neither. The smaller of the
    // two lifts is the growth.
    let floor = |w: &[i64]| *w.iter().min().expect("a series has readings");
    let n = series.len();
    let (first, mid, last) = (
        floor(&series[..2]),
        floor(&series[n / 2 - 1..n / 2 + 1]),
        floor(&series[n - 2..]),
    );
    (mid - first).min(last - mid)
}

/// The one verdict for a flatness series: green when the net growth fits
/// the budget.
fn flat(series: &[i64], budget: i64) -> Result<(), String> {
    let g = growth(series);
    if g <= budget {
        Ok(())
    } else {
        Err(format!(
            "grew {g} B over {} rounds (budget {budget} B): {series:?}",
            series.len() - 1
        ))
    }
}

/// The one verdict for a per-entry cost against its baseline.
fn judge_cost(measured: f64, baseline: f64) -> Result<(), String> {
    let up = baseline * (1.0 + BAND_PCT / 100.0) + SLACK_B;
    let down = baseline * (1.0 - BAND_PCT / 100.0) - SLACK_B;
    if measured > up {
        Err(format!(
            "{measured:.1} B per entry is above the baseline {baseline:.1} B"
        ))
    } else if measured < down {
        Err(format!(
            "{measured:.1} B per entry is below the baseline {baseline:.1} B: lower BASELINE (it only goes down)"
        ))
    } else {
        Ok(())
    }
}

fn cost_per_entry(kind: Kind) -> f64 {
    let mut held = [0i64; 2];
    for (slot, n) in [SMALL, LARGE].into_iter().enumerate() {
        let db = Database::open(":memory:").unwrap();
        let mut c = db.connect().unwrap();
        run(&mut c, "RETURN 1");
        run(&mut c, &kind.load(n));
        // One unmeasured build-and-drop settles one-time state.
        make_index(kind, &mut c);
        run(&mut c, kind.drop());
        let before = live();
        make_index(kind, &mut c);
        held[slot] = live() - before;
    }
    (held[1] - held[0]) as f64 / (LARGE - SMALL) as f64
}

fn churn_series(kind: Kind) -> Vec<i64> {
    let db = Database::open(":memory:").unwrap();
    let mut c = db.connect().unwrap();
    run(&mut c, &kind.load(SMALL));
    make_index(kind, &mut c);
    sample(ROUNDS, |round| {
        run(&mut c, &kind.rewrite(round));
        force_build(kind, &mut c);
    })
}

fn drop_create_series(kind: Kind) -> Vec<i64> {
    let db = Database::open(":memory:").unwrap();
    let mut c = db.connect().unwrap();
    run(&mut c, &kind.load(SMALL));
    sample(DROP_CREATE_ROUNDS, |_| {
        make_index(kind, &mut c);
        run(&mut c, kind.drop());
    })
}

fn reopen_series(kind: Kind) -> Vec<i64> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let uri = relate_test_support::uri(&path).to_string();
    {
        let db = Database::open(&uri).unwrap();
        let mut c = db.connect().unwrap();
        run(&mut c, &kind.load(SMALL));
        make_index(kind, &mut c);
        db.checkpoint().unwrap();
    }
    sample(ROUNDS, |_| {
        let db = Database::open(&uri).unwrap();
        let mut c = db.connect().unwrap();
        force_build(kind, &mut c);
        run(&mut c, "MATCH (n) RETURN count(n)");
    })
}

/// Kinds whose drop/create series is known to keep memory every cycle (a
/// relationship range index and a vector index each keep a little per cycle,
/// ticketed as REL8-4486). The list only shrinks: a listed kind that reads flat fails the
/// run until it is removed here, and an unlisted kind that grows fails it.
const KNOWN_DROP_CREATE_LEAK: [Kind; 2] = [RangeRel, Vector];

const FIX: &str = "Fix: find what the index keeps after DROP INDEX, a rewrite or a close (an entry map, a cache, a handle) and release it; a real per-entry saving lowers `Kind::baseline` in index_memory.rs in the same change. Escalate to the human driver before raising a budget or a baseline: it only goes down (ADR-1062).";

#[test]
fn indexes_stay_bounded_and_flat() {
    the_judges_read_red_on_a_seeded_leak();
    let mut failures = Vec::new();
    let mut table = Vec::new();
    for kind in Kind::ALL {
        let cost = cost_per_entry(kind);
        let baseline = kind.baseline();
        if let Err(e) = judge_cost(cost, baseline) {
            failures.push(format!("{kind:?} cost: {e}"));
        }
        for (name, series, may_leak) in [
            ("churn", churn_series(kind), false),
            (
                "drop/create",
                drop_create_series(kind),
                KNOWN_DROP_CREATE_LEAK.contains(&kind),
            ),
            ("reopen", reopen_series(kind), false),
        ] {
            let known = may_leak;
            match (flat(&series, FLAT_BUDGET), known) {
                (Err(e), false) => failures.push(format!("{kind:?} {name}: {e}")),
                (Ok(()), true) => failures.push(format!(
                    "{kind:?} {name} no longer leaks: remove it from KNOWN_DROP_CREATE_LEAK"
                )),
                (Ok(()), false) | (Err(_), true) => {}
            }
            table.push(format!("{kind:?} {name}: growth {} B", growth(&series)));
        }
        table.push(format!("{kind:?} cost: {cost:.1} B per entry"));
    }
    for line in &table {
        eprintln!("{line}");
    }
    assert!(
        failures.is_empty(),
        "index memory gate failed:\n{}\n{FIX}",
        failures.join("\n")
    );
}

/// The judges read red on a series built to fail them.
fn the_judges_read_red_on_a_seeded_leak() {
    // Runs in this binary's single process but never inside a measurement:
    // pure arithmetic over synthetic series.
    assert!(flat(&[100, 100, 100], FLAT_BUDGET).is_ok());
    assert!(flat(&[100, 100, 20_000, 20_000, 40_000, 40_000], FLAT_BUDGET).is_err());
    // A table that grows once is not a leak: the lift is in one half only.
    assert!(flat(&[100, 100, 100, 100, 90_000, 90_000], FLAT_BUDGET).is_ok());
    // A two-phase rhythm is not a leak either.
    assert!(flat(&[100, 9_000, 100, 9_000, 100, 9_000], FLAT_BUDGET).is_ok());
    assert!(judge_cost(100.0, 100.0).is_ok());
    assert!(judge_cost(110.0, 100.0).is_err());
    assert!(judge_cost(80.0, 100.0).is_err());
    // A real leak through the real allocator and the same series reader:
    // 4 KiB kept per round reads red.
    let mut series = Vec::with_capacity(ROUNDS + 2);
    for _ in 0..ROUNDS + 2 {
        std::mem::forget(vec![0u8; 4096]);
        series.push(live());
    }
    assert!(
        flat(&series, FLAT_BUDGET).is_err(),
        "a leak of 4 KiB per round must read red: {series:?}"
    );
}

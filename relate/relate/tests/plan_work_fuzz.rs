//! The planning-work fuzzer: a statement's front-end work (parse, lower,
//! bind, plan; `EXPLAIN` runs no execution) is bounded by an allocation count
//! linear in its text, whatever the nesting. A statement a few hundred bytes
//! long that costs millions of allocations is a defect even when its plan is
//! small and the nesting cap admits it.
//!
//! Layout: `plan_work_fuzz/generator.rs` (a seeded, budgeted, structure-aware
//! statement generator, a pure function of seed and index),
//! `plan_work_fuzz/oracle.rs` (the allocation bound and its canary),
//! `plan_work_fuzz/corpus.rs` (replay rows from past findings, with the
//! expected-failure handoff), `plan_work_fuzz/minimise.rs` (a finding shrunk
//! to a paste-ready replay row), `plan_work_fuzz/smoke.rs` (the drivers).
//!
//! Own binary because it installs a `#[global_allocator]`
//! (`docs/testing/test-binaries.md`), and its counters are process-global: the
//! one non-ignored `#[test]` owns them, running the oracle canary, the corpus
//! replay and the fixed-seed smoke in turn, so no sibling thread allocates
//! inside a measurement window and the printed digest repeats exactly. Run
//! with one query thread (`RELATE_QUERY_THREADS=1`) so the counts are exact.
//!
//! Per-PR smoke: `cargo test -p relate --test plan_work_fuzz -- --nocapture`
//! runs 4 fixed seeds, `RELATE_PLAN_FUZZ_INPUTS` inputs each (default 5000), and prints
//! `plan-work-fuzz digest: inputs=N allocs=S verdicts=H`. `N` and `H` (a hash
//! of every input's outcome and verdict) repeat exactly between runs; `S`
//! repeats to within a few allocations, because about one input in three
//! hundred plans with a count that differs by two or four between runs of one
//! build (measured: 11 of 4,003). The bound sits an order of magnitude above
//! the busiest generated input, so a verdict never depends on that jitter.
//!
//! Seeded nightly: the `#[ignore]`d `plan_work_fuzz_tck_nightly` draws its
//! statements from the `When executing query:` doc strings of the `.feature`
//! files under `RELATE_PLAN_FUZZ_TCK_DIR` (not vendored here; the spec
//! harness holds them), each wrapped in `CALL`/`EXISTS`/`COUNT` nesting to a
//! seeded depth (`plan_work_fuzz/tck_seed.rs`). Same seed and time-box knobs
//! as the generated nightly.
//!
//! Nightly: the `#[ignore]`d `plan_work_fuzz_nightly` reads
//! `RELATE_PLAN_FUZZ_SEED` (default 1) and `RELATE_PLAN_FUZZ_SECONDS`
//! (default 1200), runs until the deadline or the first finding, and prints
//! the seed, the input index and the failing input text.

#[path = "plan_work_fuzz/corpus.rs"]
mod corpus;
#[path = "plan_work_fuzz/generator.rs"]
mod generator;
#[path = "plan_work_fuzz/minimise.rs"]
mod minimise;
#[path = "plan_work_fuzz/oracle.rs"]
mod oracle;
#[path = "plan_work_fuzz/smoke.rs"]
mod smoke;
#[path = "plan_work_fuzz/tck_seed.rs"]
mod tck_seed;

use relate_test_support::counting_alloc::Counting;
use std::time::Duration;

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// A positive integer from the environment, or `default` when unset. A
/// value that does not parse is a misconfigured run, not a default.
fn env_u64(name: &str, default: u64) -> u64 {
    match std::env::var(name) {
        Ok(value) => value
            .parse()
            .unwrap_or_else(|_| panic!("{name}={value:?} is not a non-negative integer")),
        Err(std::env::VarError::NotPresent) => default,
        Err(e) => panic!("{name} is unreadable: {e}"),
    }
}

#[test]
fn plan_work_fuzz() {
    relate_test_support::run_with_big_stack(|| {
        oracle::canary();
        relate_test_support::remediation::assert_block(&smoke::remediation());
        tck_seed::self_check();
        minimise::self_check();
        assert_eq!(generator::input(5, 9), generator::input(5, 9));

        let (_db, mut conn) = oracle::warm_connection();
        let mut tally = smoke::Tally::new();
        minimise::self_check_against_the_oracle(&mut conn);
        minimise::self_check_a_real_finding(&mut conn);
        #[cfg(feature = "fuzz-counters")]
        walk_counter_sees_nesting(&mut conn);

        let replay = corpus::replay(&mut conn);
        for (row, measurement) in corpus::ROWS.iter().zip(&replay.measurements) {
            println!(
                "plan-work-fuzz replay {}: len={} allocs={} bound={} visits={} walk-bound={}",
                row.name,
                measurement.len,
                measurement.allocs,
                oracle::bound(measurement.len),
                measurement.walk,
                oracle::walk_bound(measurement.len)
            );
            tally.add(measurement);
        }
        assert!(replay.failures.is_empty(), "{}", replay.failures.join("\n"));

        let per_seed = env_u64("RELATE_PLAN_FUZZ_INPUTS", smoke::DEFAULT_INPUTS_PER_SEED);
        let finding = smoke::smoke(&mut conn, per_seed, &mut tally);
        println!("{}", tally.digest());
        if let Some(finding) = finding {
            panic!(
                "{}{}",
                finding.report_minimised(&mut conn),
                smoke::remediation()
            );
        }
    });
}

#[test]
#[ignore = "time-boxed nightly run; RELATE_PLAN_FUZZ_SEED, RELATE_PLAN_FUZZ_SECONDS"]
fn plan_work_fuzz_nightly() {
    relate_test_support::run_with_big_stack(|| {
        let seed = env_u64("RELATE_PLAN_FUZZ_SEED", 1);
        let seconds = env_u64("RELATE_PLAN_FUZZ_SECONDS", 1200);
        let (_db, mut conn) = oracle::warm_connection();
        let mut tally = smoke::Tally::new();
        let finding = smoke::until(&mut conn, seed, Duration::from_secs(seconds), &mut tally);
        println!("plan-work-fuzz nightly: seed={seed} seconds={seconds}");
        println!("{}", tally.digest());
        match finding {
            Some(finding) => panic!(
                "{}{}",
                finding.report_minimised(&mut conn),
                smoke::remediation()
            ),
            None => println!("plan-work-fuzz nightly: no finding"),
        }
    });
}

/// The input with the highest walk-visit ratio seen so far.
#[cfg(feature = "fuzz-counters")]
struct Worst {
    ratio: f64,
    visits: u64,
    len: usize,
    seed: u64,
    index: u64,
}

/// Calibration aid for `oracle::WALK` (not a gate): the walk visits per byte
/// of statement text over the fixed seeds, as percentiles and the worst input.
#[cfg(feature = "fuzz-counters")]
#[test]
#[ignore = "calibration report; run with --features fuzz-counters"]
fn plan_work_fuzz_walk_calibration() {
    relate_test_support::run_with_big_stack(|| {
        let (_db, mut conn) = oracle::warm_connection();
        let per_seed = env_u64("RELATE_PLAN_FUZZ_INPUTS", smoke::DEFAULT_INPUTS_PER_SEED);
        let mut ratios = Vec::new();
        let mut worst: Option<Worst> = None;
        for &seed in smoke::SEEDS {
            for index in 0..per_seed {
                let text = generator::input(seed, index);
                let m = oracle::measure(&mut conn, &text);
                let visits = m.walk.visits();
                let ratio = visits as f64 / m.len.max(1) as f64;
                if worst.as_ref().is_none_or(|w| ratio > w.ratio) {
                    worst = Some(Worst {
                        ratio,
                        visits,
                        len: m.len,
                        seed,
                        index,
                    });
                }
                ratios.push(ratio);
            }
        }
        let at = |p: f64| relate_test_support::percentile(&ratios, p);
        println!(
            "walk visits per byte: p50={:.2} p99={:.2} p99.9={:.2} max={:.2}",
            at(0.5),
            at(0.99),
            at(0.999),
            at(1.0)
        );
        let Worst {
            visits,
            len,
            seed,
            index,
            ..
        } = worst.expect("at least one input");
        println!("worst: visits={visits} len={len} seed={seed} index={index}");
    });
}

/// The counter sees nesting: bare nested existence subqueries (they mention
/// no variable, so they allocate almost nothing per level) cost visits that
/// grow linearly with depth (`second <= 2 * first + 8`, REL8-3990), so any
/// quadratic or exponential re-walk goes red immediately.
///
/// Called from `plan_work_fuzz`: the counters are process-global, so no
/// second test may run beside it.
#[cfg(feature = "fuzz-counters")]
fn walk_counter_sees_nesting(conn: &mut relate::Connection) {
    let mut visits = |depth: usize| {
        let mut statement = String::from("RETURN 1");
        for _ in 0..depth {
            statement = format!("RETURN EXISTS {{ {statement} }}");
        }
        let m = oracle::measure(conn, &statement);
        assert_eq!(m.outcome, oracle::Outcome::Planned, "{statement}");
        m.walk.visits()
    };
    let v8 = visits(8);
    let v16 = visits(16);
    let v32 = visits(32);
    assert!(v8 > 0, "the counter saw no visits");
    let (first, second) = (v16 - v8, v32 - v16);
    assert!(
        second <= 2 * first + 8,
        "visits {v8}, {v16}, {v32}: growth beyond linear in nesting depth"
    );
}

/// The seeded nightly: statements from feature files wrapped in the nesting
/// productions. `RELATE_PLAN_FUZZ_TCK_DIR` names the directory (required: an
/// unset directory is a misconfigured run, not a skipped one);
/// `RELATE_PLAN_FUZZ_SEED` and `RELATE_PLAN_FUZZ_SECONDS` as for the
/// generated nightly.
#[test]
#[ignore = "time-boxed nightly run; RELATE_PLAN_FUZZ_TCK_DIR, RELATE_PLAN_FUZZ_SEED, RELATE_PLAN_FUZZ_SECONDS"]
fn plan_work_fuzz_tck_nightly() {
    relate_test_support::run_with_big_stack(|| {
        let dir = std::env::var("RELATE_PLAN_FUZZ_TCK_DIR")
            .expect("RELATE_PLAN_FUZZ_TCK_DIR names the directory of .feature files");
        let seeds = tck_seed::load(std::path::Path::new(&dir));
        assert!(!seeds.is_empty(), "no queries found under {dir}");
        let seed = env_u64("RELATE_PLAN_FUZZ_SEED", 1);
        let seconds = env_u64("RELATE_PLAN_FUZZ_SECONDS", 1200);
        let (_db, mut conn) = oracle::warm_connection();
        let mut tally = smoke::Tally::new();
        let finding = smoke::until_inputs(
            &mut conn,
            seed,
            Duration::from_secs(seconds),
            &mut tally,
            |seed, index| tck_seed::input(&seeds, seed, index),
        );
        println!(
            "plan-work-fuzz tck nightly: seed={seed} seconds={seconds} seeds={}",
            seeds.len()
        );
        println!("{}", tally.digest());
        match finding {
            Some(finding) => panic!("{}{}", finding.report(), smoke::remediation()),
            None => println!("plan-work-fuzz tck nightly: no finding"),
        }
    });
}

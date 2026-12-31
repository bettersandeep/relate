//! Process-wide assumption: this binary holds exactly ONE test, because it
//! asserts the process high-water RSS (`process_peak_rss_bytes`); a sibling
//! test on another thread of the same process would add its own peak to the
//! measurement. Do not add tests here; give another RSS gate its own file.
//! The RSS property is allocator-retention specific (mimalloc's purge delay),
//! so it is isolated, not replaced by a counting-allocator proxy.
//!
//! NIGHTLY ONLY (`#[ignore]`, run by the `open-peak-rss` lane of
//! `background-cadences.yml` with `-- --ignored`): a process-wide RSS reading
//! is not a per-PR check. The allocator-independent open budget stays per PR
//! in `integration/open_peak_rss.rs`.
//!
//! Multi-store open peak RSS gate (ADR-0664, ADR-1088): many stores opened and
//! closed on four threads under the mimalloc allocator keep the process
//! high-water RSS within `BOUND` times the steady-state memory they hold.
//!
//! Under mimalloc's default purge delay (10 ms, wall clock) the peak is a race
//! between the allocator returning freed pages and the next open reusing
//! them, so it is not reproducible (1.67..2.08x on Linux x86_64 CI), and the
//! gate cannot judge it. The test therefore re-executes itself twice, each
//! child a fresh process with its own high-water mark:
//!
//! - **pinned** (`MIMALLOC_PURGE_DELAY=0`): the gate. The child asserts the
//!   variable really is `0`, so the pin cannot silently drop. On Linux x86_64
//!   the ratio is held to `BOUND` (1.6); every other host is judged at the
//!   unchanged `OTHER_HOST_BOUND` (2.0).
//! - **default** (variable removed): report only. It prints its ratio and
//!   never fails on it, so the host exposure stays visible.
//!
//! The test installs mimalloc to reproduce a host that embeds mimalloc as its
//! global allocator (Relate's release binaries do not bundle it), because the
//! system allocator hides the open's transient memory behind its own
//! retention. Churning opens while the other stores stay held open is the
//! shape of a host that re-opens tenant stores while the rest stay resident.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use relate::test_opts::writable;
use relate::{Database, OpenOptions, Value};
use relate_test_support::rss_gate::peak_rss_verdict;
use relate_test_support::sampling::process_peak_rss_bytes;
use relate_test_support::{copy_dir_all, uri};

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// The pinned run's bound on peak RSS over the held state (ADR-1088). It only
/// goes down: never raise it to pass.
const CI_BOUND: f64 = 1.6;
/// The bound on every other host, unchanged from before the pin (ADR-1088):
/// macOS arm64 pinned runs read 1.57..1.82x, under it.
const OTHER_HOST_BOUND: f64 = 2.0;
/// The bound judged here: 1.6 on Linux x86_64 (the CI host the pinned runs
/// were measured on), 2.0 elsewhere. Neither is ever raised.
const BOUND: f64 = if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
    CI_BOUND
} else {
    OTHER_HOST_BOUND
};
/// Where the bound was measured (the ADR carries the runs).
const CALIBRATION: &str = "Linux x86_64 CI under purge delay 0: 1.32..1.43x, bound 1.6; other hosts keep 2.0 (macOS arm64 pinned 1.57..1.82x), ADR-1088";
/// The mimalloc purge-delay variable the pinned child runs under.
const PURGE_DELAY_ENV: &str = "MIMALLOC_PURGE_DELAY";
/// Set by the parent on each child; absent in the parent.
const MODE_ENV: &str = "RELATE_RSS_CHURN_MODE";
const TEST_NAME: &str = "concurrent_open_churn_keeps_peak_rss_within_the_held_state_bound";

/// Which of the two re-executed runs this process is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Purge delay pinned to 0: the ratio is held to `BOUND`.
    Pinned,
    /// mimalloc's default purge delay: the ratio is reported, never judged.
    Default,
}

impl Mode {
    const ALL: [Mode; 2] = [Mode::Pinned, Mode::Default];

    fn name(self) -> &'static str {
        match self {
            Mode::Pinned => "pinned",
            Mode::Default => "default",
        }
    }

    /// The purge delay this mode runs under; `None` is mimalloc's default.
    /// The one spelling of the policy: the parent sets the child's
    /// environment from it and the child asserts against it.
    fn purge_delay(self) -> Option<&'static str> {
        match self {
            Mode::Pinned => Some("0"),
            Mode::Default => None,
        }
    }

    fn from_env() -> Option<Mode> {
        let value = match std::env::var(MODE_ENV) {
            Ok(value) => value,
            Err(std::env::VarError::NotPresent) => return None,
            Err(std::env::VarError::NotUnicode(raw)) => {
                panic!("{MODE_ENV} is not valid Unicode: {raw:?}")
            }
        };
        let mode = Mode::ALL.into_iter().find(|mode| mode.name() == value);
        Some(mode.unwrap_or_else(|| panic!("{MODE_ENV}={value:?} names no mode")))
    }
}

/// Run this test binary again as a child in `mode`, in a fresh process so its
/// high-water mark is its own, and `Err` unless the child passed and reported.
fn run_child(mode: Mode) -> Result<(), String> {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--ignored",
            "--exact",
            TEST_NAME,
            "--nocapture",
            "--test-threads=1",
        ])
        .env(MODE_ENV, mode.name());
    match mode.purge_delay() {
        Some(delay) => command.env(PURGE_DELAY_ENV, delay),
        None => command.env_remove(PURGE_DELAY_ENV),
    };
    let output = command.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    eprintln!("{stdout}{stderr}");
    if !output.status.success() {
        return Err(format!(
            "the {} child run failed: {}",
            mode.name(),
            output.status
        ));
    }
    // `--exact` with a stale name runs no test and exits 0: demand proof that
    // the child ran its one test and measured.
    if !(stdout.contains("1 passed")
        && stderr.contains(&format!("mode={} peak_rss_bytes=", mode.name())))
    {
        return Err(format!(
            "the {} child did not run and report its measurement (a stale TEST_NAME?)",
            mode.name()
        ));
    }
    Ok(())
}

const STORES: usize = 12;
const THREADS: usize = 4;
const ROUNDS: usize = 1;
const LOAD_THREADS: usize = 4;
/// The held steady state the gate is measured against.
const MIN_HELD_BYTES: u64 = 64 << 20;
const ITEMS: usize = 24_000;
const TAIL: i64 = 5;

fn open(path: &Path) -> Database {
    Database::open_with(
        uri(path),
        OpenOptions {
            load_threads: Some(LOAD_THREADS),
            ..writable()
        },
    )
    .unwrap()
}

/// A checkpointed Parquet store whose nodes span several row groups, plus a
/// short WAL of commits made after the checkpoint.
fn build_template(dir: &Path) {
    let db = Database::open_with(uri(dir), writable()).unwrap();
    let mut conn = db.connect().unwrap();
    conn.execute(&format!(
        "UNWIND range(1, {ITEMS}) AS i \
         CREATE (:Item {{id: i, text: 'item-' + toString(i) + '-{}'}})-[:NEXT]->(:Leaf {{id: i}})",
        "x".repeat(96)
    ))
    .unwrap();
    db.checkpoint().unwrap();
    for i in 0..TAIL {
        conn.execute(&format!("CREATE (:Tail {{id: {i}}})"))
            .unwrap();
    }
}

/// Query the opened store, and check its open's transient peak is positive
/// yet below what the store holds once open.
fn check(db: &Database) -> u64 {
    let rows = db
        .connect()
        .unwrap()
        .query("MATCH (n:Item) RETURN count(n)")
        .unwrap()
        .rows;
    assert_eq!(rows[0][0], Value::Int(ITEMS as i64));
    let (used, _) = db.memory_usage().unwrap();
    let peak = db.open_peak_transient_bytes();
    assert!(
        0 < peak && peak < used,
        "open peak {peak} vs steady state {used}"
    );
    used
}

#[test]
#[ignore = "nightly only: a process-wide RSS reading; see the module docs"]
fn concurrent_open_churn_keeps_peak_rss_within_the_held_state_bound() {
    match Mode::from_env() {
        None => {
            // Both children report before a red one fails the test.
            let failures: Vec<String> = Mode::ALL
                .into_iter()
                .filter_map(|mode| run_child(mode).err())
                .collect();
            assert!(failures.is_empty(), "{}", failures.join("\n"));
        }
        Some(mode) => churn(mode),
    }
}

fn churn(mode: Mode) {
    let found = std::env::var(PURGE_DELAY_ENV).ok();
    assert_eq!(
        found.as_deref(),
        mode.purge_delay(),
        "the {} run must run with {PURGE_DELAY_ENV} = {:?}: the pin dropped",
        mode.name(),
        mode.purge_delay()
    );
    let root = tempfile::tempdir().unwrap();
    let template = root.path().join("template");
    build_template(&template);
    let paths: Vec<PathBuf> = (0..STORES)
        .map(|i| {
            let path = root.path().join(format!("store-{i}"));
            copy_dir_all(&template, &path);
            path
        })
        .collect();

    let slots: Vec<Mutex<Option<Database>>> = paths
        .iter()
        .map(|path| {
            let db = open(path);
            Mutex::new(Some(db))
        })
        .collect();
    let held: u64 = slots
        .iter()
        .map(|slot| check(slot.lock().unwrap().as_ref().unwrap()))
        .sum();
    assert!(
        held >= MIN_HELD_BYTES,
        "held {held} bytes, below the {MIN_HELD_BYTES} the gate needs"
    );

    std::thread::scope(|scope| {
        for thread in 0..THREADS {
            let (paths, slots) = (&paths, &slots);
            scope.spawn(move || {
                for _ in 0..ROUNDS {
                    for i in (thread..STORES).step_by(THREADS) {
                        drop(slots[i].lock().unwrap().take());
                        let db = open(&paths[i]);
                        check(&db);
                        *slots[i].lock().unwrap() = Some(db);
                    }
                }
            });
        }
    });

    let peak = process_peak_rss_bytes().expect("no process RSS sampler on this platform");
    eprintln!(
        "mode={} peak_rss_bytes={peak} held_steady_state_bytes={held} ratio={:.3}",
        mode.name(),
        peak as f64 / held as f64
    );
    if mode == Mode::Default {
        return;
    }
    if let Err(message) = peak_rss_verdict(peak, held, BOUND, CALIBRATION) {
        panic!(
            "{message}\nRule: the pinned open-churn run keeps peak RSS within {BOUND}x the held state \
             (ADR-1088). Fix: find what the open or close path retains; the pinned run varies little \
             (0.10x over ten runs), so ignore the 'rerun once' advice above: a red here is a real change. Escalation: never raise the bound and never drop \
             the purge-delay pin: take it to the human driver."
        );
    }
}

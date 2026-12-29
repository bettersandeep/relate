//! `NativeVfs` OS-fault conformance table (gate "NativeVfs OS faults").
//!
//! Every [`Vfs`] entry point of the native filesystem, crossed with the six
//! faults the OS can put under a path, each cell asserting the one typed
//! outcome the contract allows. The contract: **only a real absence reads as
//! absent** (`NotFound`, or `NotADirectory` under a `.rl` bundle file —
//! `benign_absence`); every other fault surfaces as a typed error, never as
//! "absent", "empty" or success. A probe that folds a denied stat into
//! `Ok(false)` (the shape of the REL8 B169 defect) turns its cell red.
//!
//! No cell skips. The `EACCES` fault needs a process the mode bits bind: when
//! this test runs as root, the `EACCES` column runs in a re-executed copy of
//! this binary under uid 65534 (`eacces_cells_run_as_an_unprivileged_user`),
//! and a fault that is not actually in force fails the cell instead of
//! passing it. The cell count is asserted, so a dropped cell is red too.
#![cfg(unix)]
use std::os::unix::process::CommandExt as _;

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

use relate_core::{Error, Result};
use relate_storage::{NativeVfs, Vfs, VfsEntryKind, VfsOpen};

/// The faults; the declaration order is the table's column order.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fault {
    Enoent,
    Enotdir,
    Eisdir,
    Eacces,
    Dangling,
    /// A regular file at the path itself (not among its parents).
    RegularFile,
}

impl Fault {
    const ALL: [Fault; 6] = [
        Fault::Enoent,
        Fault::Enotdir,
        Fault::Eisdir,
        Fault::Eacces,
        Fault::Dangling,
        Fault::RegularFile,
    ];

    fn name(self) -> &'static str {
        match self {
            Fault::Enoent => "ENOENT",
            Fault::Enotdir => "ENOTDIR",
            Fault::Eisdir => "EISDIR",
            Fault::Eacces => "EACCES",
            Fault::Dangling => "dangling",
            Fault::RegularFile => "regular file",
        }
    }

    /// The path under the fixture root that carries the fault.
    fn path(self) -> &'static str {
        match self {
            Fault::Enoent => "d/missing",
            Fault::Enotdir => "f/child",
            Fault::Eisdir => "d",
            Fault::Eacces => "locked/file",
            Fault::Dangling => "dangling",
            Fault::RegularFile => "f",
        }
    }
}

type Probe = fn(&NativeVfs, &str) -> String;

/// `ok` renders a success, an error renders as its variant: the typed outcome.
fn cell<T>(r: Result<T>, ok: impl FnOnce(T) -> String) -> String {
    match r {
        Ok(v) => ok(v),
        Err(Error::Io(_)) => "Io".into(),
        Err(Error::Storage(_)) => "Storage".into(),
        Err(other) => format!("other:{other:?}"),
    }
}

fn unit(_: ()) -> String {
    "ok".into()
}

fn opened(_: Box<dyn relate_storage::VfsFile>) -> String {
    "opened".into()
}

fn open_with(v: &NativeVfs, p: &str, o: VfsOpen) -> String {
    cell(v.open(p, o), opened)
}

/// One row per entry point: its probe and the expected outcome per fault
/// (ENOENT, ENOTDIR, EISDIR, EACCES, dangling).
fn table() -> Vec<(&'static str, Probe, [&'static str; 6])> {
    vec![
        (
            "exists",
            |v, p| cell(v.exists(p), |b| b.to_string()),
            ["false", "false", "true", "Io", "false", "true"],
        ),
        (
            "metadata",
            |v, p| {
                cell(v.metadata(p), |m| match m.kind {
                    VfsEntryKind::Dir => "dir".into(),
                    VfsEntryKind::Symlink => "symlink".into(),
                    other => format!("{other:?}"),
                })
            },
            ["Io", "Io", "dir", "Io", "symlink", "File"],
        ),
        (
            "list_dir",
            |v, p| {
                cell(v.list_dir(p), |n| {
                    (if n.is_empty() { "[]" } else { "[names]" }).to_string()
                })
            },
            ["[]", "[]", "[]", "Io", "[]", "Io"],
        ),
        (
            "open read_only",
            |v, p| open_with(v, p, VfsOpen::read_only()),
            ["Io", "Io", "Storage", "Io", "Storage", "opened"],
        ),
        (
            "open read_write",
            |v, p| open_with(v, p, VfsOpen::read_write()),
            ["Io", "Io", "Storage", "Io", "Storage", "opened"],
        ),
        (
            "open append_create",
            |v, p| open_with(v, p, VfsOpen::append_create()),
            ["opened", "Io", "Storage", "Io", "Storage", "opened"],
        ),
        (
            "open create_truncate",
            |v, p| open_with(v, p, VfsOpen::create_truncate()),
            ["opened", "Io", "Storage", "Io", "Storage", "opened"],
        ),
        (
            "open create_new",
            |v, p| open_with(v, p, VfsOpen::create_new()),
            ["opened", "Io", "Io", "Io", "Io", "Io"],
        ),
        (
            "open_exclusive",
            |v, p| {
                cell(v.open_exclusive(p), |f| {
                    if f.is_some() { "some" } else { "none" }.into()
                })
            },
            ["some", "Io", "none", "Io", "none", "none"],
        ),
        (
            "remove_file",
            |v, p| cell(v.remove_file(p), unit),
            ["ok", "Io", "Io", "Io", "ok", "ok"],
        ),
        (
            "remove_dir_all",
            |v, p| cell(v.remove_dir_all(p), unit),
            ["ok", "Io", "ok", "Io", "ok", "ok"],
        ),
        (
            "rename (source)",
            |v, p| cell(v.rename(p, "dest"), unit),
            ["Io", "Io", "ok", "Io", "Io", "ok"],
        ),
        (
            "sync_dir",
            |v, p| cell(v.sync_dir(p), unit),
            ["Io", "Io", "ok", "Io", "Io", "ok"],
        ),
        (
            "create_dir_all",
            |v, p| cell(v.create_dir_all(p), unit),
            ["ok", "Storage", "ok", "Io", "Io", "Io"],
        ),
        (
            "create_dir_all_for_atomic",
            |v, p| cell(v.create_dir_all_for_atomic(p), unit),
            ["ok", "Storage", "ok", "Io", "Io", "Io"],
        ),
    ]
}

/// A fresh tree holding one instance of every fault.
fn fixture(root: &Path) {
    std::fs::create_dir(root.join("d")).unwrap();
    std::fs::write(root.join("f"), b"x").unwrap();
    std::fs::create_dir(root.join("locked")).unwrap();
    std::fs::write(root.join("locked/file"), b"x").unwrap();
    std::os::unix::fs::symlink(root.join("nowhere"), root.join("dangling")).unwrap();
    std::fs::set_permissions(root.join("locked"), std::fs::Permissions::from_mode(0o000)).unwrap();
}

/// Whether the current process is root (the mode bits do not bind it).
fn is_root(scratch: &Path) -> bool {
    let probe = scratch.join(".owner-probe");
    std::fs::write(&probe, b"").unwrap();
    let uid = std::fs::metadata(&probe).unwrap().uid();
    std::fs::remove_file(&probe).unwrap();
    uid == 0
}

/// The fault is really in force on the host filesystem, or the cell is red:
/// a fault that is not there would let a swallowing probe pass.
fn assert_fault_in_force(root: &Path, fault: Fault) {
    use std::io::ErrorKind;
    let p = root.join(fault.path());
    match fault {
        Fault::Enoent => assert_eq!(
            std::fs::symlink_metadata(&p).unwrap_err().kind(),
            ErrorKind::NotFound
        ),
        Fault::Enotdir => assert_eq!(
            std::fs::symlink_metadata(&p).unwrap_err().kind(),
            ErrorKind::NotADirectory
        ),
        Fault::Eisdir => assert!(std::fs::symlink_metadata(&p).unwrap().is_dir()),
        Fault::Eacces => assert_eq!(
            std::fs::metadata(&p).unwrap_err().kind(),
            ErrorKind::PermissionDenied,
            "EACCES is not in force: the process is not bound by the mode bits"
        ),
        Fault::RegularFile => assert!(std::fs::symlink_metadata(&p).unwrap().is_file()),
        Fault::Dangling => {
            assert!(std::fs::symlink_metadata(&p)
                .unwrap()
                .file_type()
                .is_symlink());
            assert_eq!(
                std::fs::metadata(&p).unwrap_err().kind(),
                ErrorKind::NotFound
            );
        }
    }
}

/// Restores the fixture's locked directory on drop, so a panicking cell
/// still leaves a tree its `TempDir` can remove. Best effort by design:
/// a drop must not panic, and the mode was set by `fixture` itself.
struct Unlock<'a>(&'a Path);

impl Drop for Unlock<'_> {
    fn drop(&mut self) {
        let _ = std::fs::set_permissions(
            self.0.join("locked"),
            std::fs::Permissions::from_mode(0o755),
        );
    }
}

/// The table's size, pinned: a row or a fault dropped from the code shrinks
/// the gate, so the number is written down here and changing it is a
/// reviewed edit (`the_table_is_not_shrunk`).
const ROWS: usize = 15;
const CELLS: usize = ROWS * 6;

type Row = (&'static str, Probe, [&'static str; 6]);

/// Runs each of `rows` against each of `faults` under `scratch`: the number
/// of cells run, and a line per cell whose outcome differs from the row.
fn differing_cells(scratch: &Path, faults: &[Fault], rows: Vec<Row>) -> (usize, Vec<String>) {
    let mut ran = 0;
    let mut wrong = Vec::new();
    for (op, probe, expected) in rows {
        for &f in faults {
            let dir = tempfile::tempdir_in(scratch).unwrap();
            let _unlock = Unlock(dir.path());
            fixture(dir.path());
            assert_fault_in_force(dir.path(), f);
            let got = probe(&NativeVfs::new(dir.path()), f.path());
            ran += 1;
            if got != expected[f as usize] {
                wrong.push(format!(
                    "  {op} x {}: expected {}, got {got}",
                    f.name(),
                    expected[f as usize]
                ));
            }
        }
    }
    (ran, wrong)
}

/// Runs every table row against each of `faults` under `scratch`; the cells
/// run are counted against the pinned size, mismatches are listed.
fn run_cells(scratch: &Path, faults: &[Fault]) {
    let (ran, wrong) = differing_cells(scratch, faults, table());
    assert_eq!(
        ran,
        ROWS * faults.len(),
        "cells run: a dropped cell is a red gate"
    );
    assert!(
        wrong.is_empty(),
        "{} cell(s) differ from the contract:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

fn remediation() -> String {
    relate_test_support::remediation::block(
        "NativeVfs OS faults",
        "only a real absence (NotFound, or NotADirectory under a bundle file) may read as absent; a denied stat, a wrong-kind entry or any other OS fault folded into Ok(false)/Ok(empty) hides a damaged store as a missing one (the B169 defect class)",
        "make the probe match benign_absence and return the error otherwise (relate-storage/src/vfs/native.rs, vfs/mod.rs benign_absence); if the new outcome is the intended contract, change its cell in table() with a reason in the PR",
        "the cell is a platform difference you cannot express as one typed outcome: ask before loosening a cell to accept two outcomes",
    )
}

#[test]
fn the_non_permission_faults_surface_typed_outcomes() {
    let _fix = relate_test_support::remediation::print_on_panic(remediation());
    let scratch = tempfile::tempdir().unwrap();
    let faults: Vec<Fault> = Fault::ALL
        .into_iter()
        .filter(|f| *f != Fault::Eacces)
        .collect();
    run_cells(scratch.path(), &faults);
}

/// The `EACCES` column. As an ordinary user it runs in-process; as root it
/// re-executes this binary as uid 65534, where the mode bits bind. Either way
/// the column runs and its fault is verified in force: never a skip.
#[test]
fn eacces_cells_run_as_an_unprivileged_user() {
    let _fix = relate_test_support::remediation::print_on_panic(remediation());
    let scratch = tempfile::tempdir().unwrap();
    if !is_root(scratch.path()) {
        run_cells(scratch.path(), &[Fault::Eacces]);
        return;
    }
    // Root: hand a world-writable scratch and a copy of this binary to nobody.
    std::fs::set_permissions(scratch.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
    let exe = scratch.path().join("native_os_faults_child");
    std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    let out = std::process::Command::new(&exe)
        .args([
            "--ignored",
            "--exact",
            "eacces_column_in_the_unprivileged_child",
            "--nocapture",
        ])
        .env("NATIVE_OS_FAULTS_SCRATCH", scratch.path())
        .uid(65534)
        .output()
        .expect("spawn the unprivileged child");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.status.success(),
        "unprivileged EACCES child failed:\n{text}"
    );
    assert!(
        text.contains(&format!("EACCES-CELLS-RAN {}", table().len())),
        "the child did not report its cells:\n{text}"
    );
}

/// Target of the root path above; not a skip: it is run by name, with
/// `--ignored`, by [`eacces_cells_run_as_an_unprivileged_user`].
#[test]
#[ignore = "re-execution target of eacces_cells_run_as_an_unprivileged_user; runs as uid 65534"]
fn eacces_column_in_the_unprivileged_child() {
    let _fix = relate_test_support::remediation::print_on_panic(remediation());
    let scratch = std::env::var("NATIVE_OS_FAULTS_SCRATCH").expect("set by the parent test");
    let scratch = Path::new(&scratch);
    assert!(!is_root(scratch), "the child must not be root");
    run_cells(scratch, &[Fault::Eacces]);
    println!("EACCES-CELLS-RAN {}", table().len());
}

#[test]
fn the_table_is_not_shrunk() {
    let _fix = relate_test_support::remediation::print_on_panic(remediation());
    assert_eq!(table().len(), ROWS, "a row was dropped or added");
    assert_eq!(
        Fault::ALL.len() * table().len(),
        CELLS,
        "a fault was dropped or added"
    );
    for (op, _, expected) in table() {
        assert_eq!(
            expected.len(),
            Fault::ALL.len(),
            "{op}: one outcome per fault"
        );
    }
}

/// The table can fail: a `list_dir` that folds an error into an empty
/// listing (the shape of the defect the contract names) turns the cell of a
/// path that is a regular file red, and only that cell.
#[test]
fn a_vfs_that_folds_a_fault_into_an_empty_listing_turns_its_cell_red() {
    let scratch = tempfile::tempdir().unwrap();
    let faults: Vec<Fault> = Fault::ALL
        .into_iter()
        .filter(|f| *f != Fault::Eacces)
        .collect();
    let mutant: Probe = |v, p| {
        cell(v.list_dir(p).or_else(|_| Ok(Vec::new())), |n| {
            (if n.is_empty() { "[]" } else { "[names]" }).to_string()
        })
    };
    let rows: Vec<Row> = table()
        .into_iter()
        .map(|(op, probe, expected)| {
            if op == "list_dir" {
                (op, mutant, expected)
            } else {
                (op, probe, expected)
            }
        })
        .collect();
    let (ran, wrong) = differing_cells(scratch.path(), &faults, rows);
    assert_eq!(ran, ROWS * faults.len(), "every cell ran");
    assert_eq!(
        wrong,
        ["  list_dir x regular file: expected Io, got []".to_string()],
        "exactly the folded cell is red"
    );
}

#[test]
fn the_remediation_block_is_complete() {
    relate_test_support::remediation::assert_block(&remediation());
}

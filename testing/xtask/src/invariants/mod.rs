//! `cargo xtask check-invariants` (ADR-0983): the use rules of the
//! switchable invariant macros, and `--inventory`, which lists the
//! assertion sites a later conversion slice classifies.
//!
//! Rules, each a violation line `<file>:<line>: <reason>`:
//!
//! 1. a call stays inside the allowed crates and outside the denied modules
//!    (a policy entry no tracked file matches is stale and fails);
//! 2. no call in a `const` context, in or around `unsafe`;
//! 3. a condition has no side effect: no assignment, `&mut`, or call of a
//!    mutating method; a false positive takes a `let`, never an exception;
//! 4. the message carries no cap or budget word;
//! 5. the cfg names appear only in the allowed files (prose is exempt).
//!
//! `--artifact <file>...` is the release check instead: it fails when a
//! built artifact carries the release witness (see [`witness`]).

mod inventory;
mod rules;
#[cfg(test)]
mod rustc_tests;
mod scan;
#[cfg(test)]
mod tests;
mod witness;
#[cfg(test)]
mod witness_tests;

#[cfg(test)]
pub(crate) use witness::MARKER;
pub(crate) use witness::{refuse_switch_in_env, scan_files};

use std::fs;
use std::path::Path;
use std::process::ExitCode;

use crate::ratchet::{git_paths, Source};
use crate::source_mask::mask;
use crate::{report, usage_error, workspace_root, Verdict};

/// One policy entry: a file, or every file under a directory.
#[derive(Debug, Clone, Copy)]
enum Entry {
    File(&'static str),
    Dir(&'static str),
}

impl Entry {
    fn path(self) -> &'static str {
        match self {
            Entry::File(path) | Entry::Dir(path) => path,
        }
    }

    fn matches(self, path: &str) -> bool {
        match self {
            Entry::File(file) => path == file,
            Entry::Dir(dir) => path.starts_with(dir),
        }
    }
}

fn matches_any(entries: &[Entry], path: &str) -> bool {
    entries.iter().any(|entry| entry.matches(path))
}

/// Where the macros may be used and where the cfg names may appear.
struct Policy {
    /// Where sites are allowed.
    allow: &'static [Entry],
    /// Carved out of `allow` (an entry outside every `allow` entry fails);
    /// the table below is the only statement of what is denied.
    deny: &'static [Entry],
    /// The only files that may name the cfgs besides prose.
    cfg_files: &'static [Entry],
}

const POLICY: Policy = Policy {
    allow: &[
        Entry::Dir("relate/relate-core/src/"),
        Entry::Dir("relate/relate-executor/src/"),
        Entry::Dir("relate/relate-storage/src/"),
        Entry::Dir("relate/relate-write-local/src/"),
        Entry::Dir("relate/relate/src/"),
    ],
    deny: &[
        Entry::File("relate/relate-core/src/tokens.rs"),
        Entry::File("relate/relate-core/src/tokens_tests.rs"),
        Entry::File("relate/relate-core/src/value/depth.rs"),
        Entry::File("relate/relate-core/src/value/depth_tests.rs"),
        Entry::Dir("relate/relate-storage/src/vfs/"),
        Entry::File("relate/relate-storage/src/wal.rs"),
        Entry::Dir("relate/relate-storage/src/wal/"),
        Entry::Dir("relate/relate-storage/src/codec/"),
        Entry::File("relate/relate-storage/src/snapshot.rs"),
        Entry::Dir("relate/relate-storage/src/snapshot/"),
        Entry::File("relate/relate-executor/src/graph/vortex_store.rs"),
        Entry::Dir("relate/relate-executor/src/graph/vortex_store/"),
    ],
    cfg_files: &[
        Entry::File("Cargo.toml"),
        Entry::File("relate/relate-core/src/invariant.rs"),
        Entry::File("relate/relate-core/src/invariant_tests.rs"),
        Entry::File("scripts/check-package.sh"),
        Entry::File("scripts/tests/test_check_package_env.sh"),
        Entry::File("scripts/unchecked-invariants-lane.sh"),
        Entry::Dir("testing/xtask/src/invariants/"),
    ],
};

/// The switch cfg's name. The acknowledgement cfg's name
/// (`relate_unchecked_invariants_acknowledged`) contains it, so one
/// substring test covers both; a test pins that.
const SWITCH_CFG: &str = "relate_unchecked_invariants";

/// The switched macros: the one table of their names and arities.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MacroKind {
    Invariant,
    InvariantEq,
    DebugInvariant,
    DebugInvariantEq,
}

impl MacroKind {
    const ALL: [MacroKind; 4] = [
        MacroKind::Invariant,
        MacroKind::InvariantEq,
        MacroKind::DebugInvariant,
        MacroKind::DebugInvariantEq,
    ];

    fn name(self) -> &'static str {
        match self {
            MacroKind::Invariant => "invariant",
            MacroKind::InvariantEq => "invariant_eq",
            MacroKind::DebugInvariant => "debug_invariant",
            MacroKind::DebugInvariantEq => "debug_invariant_eq",
        }
    }

    /// How many leading comma-separated expressions are the condition.
    fn conditions(self) -> usize {
        match self {
            MacroKind::Invariant | MacroKind::DebugInvariant => 1,
            MacroKind::InvariantEq | MacroKind::DebugInvariantEq => 2,
        }
    }

    fn from_name(name: &str) -> Option<MacroKind> {
        MacroKind::ALL.into_iter().find(|kind| kind.name() == name)
    }
}

/// The macro names a call site is matched on.
fn macro_names() -> Vec<&'static str> {
    MacroKind::ALL.iter().map(|kind| kind.name()).collect()
}

const HELP: &str = "\
Check the switchable-invariant use rules (ADR-0983): `invariant!`-family
calls only in allowed crates and outside denied modules, never in or around
`unsafe` or a `const` context, with a side-effect-free condition and no cap
or budget word in the message, and the cfg names only in the allowed files.
A policy entry no tracked file matches is stale and fails.

Usage: cargo xtask check-invariants [--inventory | --artifact FILE...]

Options:
  --inventory  Print every production assert site as
               `<crate> <file>:<line> <macro> <release|debug> <fn> <unsafe-nearby|->`,
               the input of a conversion slice's classification; never fails
  --artifact FILE...
               Instead of the tree check, search each built artifact for the
               32-byte witness the switch cfg embeds; a file that carries it
               fails, an unreadable or missing file is an error. Unpack a
               wheel or .tgz first: the search is over the bytes given
  -h, --help   Print help

Exit status:
  0  no violations (or --inventory)
  1  one or more violations, each printed as `<file>:<line>: <reason>`
     (`--artifact`: `<file>: <reason>`)
  2  usage error, or `git ls-files`, a source or a parse failed
";

pub(crate) fn run(args: &[String]) -> ExitCode {
    match args.get(1).map(String::as_str) {
        None => check_tree(),
        Some("--inventory") if args.len() == 2 => inventory::print(&workspace_root()),
        Some("--artifact") => match &args[2..] {
            [] => usage_error("--artifact needs at least one file"),
            files => check_artifacts(files),
        },
        Some("-h" | "--help") => {
            print!("{HELP}");
            ExitCode::SUCCESS
        }
        Some(other) => usage_error(&format!("unexpected argument '{other}'")),
    }
}

/// `--artifact`: the witness search over the named files. The exit code is
/// the contract the unchecked-invariants lane and the release gate read:
/// 0 clean, 1 a file carries a marker, 2 the search could not run.
fn check_artifacts(files: &[String]) -> ExitCode {
    let paths: Vec<_> = files.iter().map(std::path::PathBuf::from).collect();
    let outcome = artifact_outcome(&paths);
    if matches!(outcome, crate::Outcome::Findings) {
        eprint!("{}", artifact_remediation());
    }
    outcome.exit_code()
}

/// The verdict of the witness search over the named files; the findings are
/// printed by `report`, the remediation block by the caller.
fn artifact_outcome(paths: &[std::path::PathBuf]) -> crate::Outcome {
    let verdict = witness::scan_files(paths).map(|violations| Verdict {
        opening: format!("check-invariants --artifact: {} files", paths.len()),
        violations,
    });
    report(verdict)
}

/// The block under an `--artifact` finding, the same shape the tree check
/// gets from `check-guards` (`guards::remediation`): the release check runs
/// outside `check-guards`, so it prints its own.
fn artifact_remediation() -> String {
    "\n---- check-invariants --artifact failed ----\n\
     Why it is a rule: ADR-0983: a release artifact must never carry the unchecked-invariants witness; a build with its internal invariant checks switched off is for test runs only.\n\
     How to fix: rebuild the artifact without `--cfg relate_unchecked_invariants` (and without its acknowledgement cfg) in RUSTFLAGS or `.cargo/config.toml`, then run the check again on the new build.\n\
     Escalate when: the switch is needed in a release build: it is not allowed; ask the human driver.\n\
     All gates: docs/testing/verification-gates.md\n"
        .to_string()
}

fn check_tree() -> ExitCode {
    let root = workspace_root();
    let verdict = tracked_sources(&root).and_then(|files| {
        check(&files, &POLICY).map(|outcome| Verdict {
            opening: format!(
                "check-invariants: {} files, {} sites",
                files.len(),
                outcome.sites
            ),
            violations: outcome.violations,
        })
    });
    report(verdict).exit_code()
}

/// What a check found over a source set.
struct Outcome {
    sites: usize,
    violations: Vec<String>,
}

/// The extensions, and the names, whose files can carry the cfg names or a
/// call: code, manifests, workflows and scripts. Prose is exempt.
const TEXT_EXTENSIONS: &[&str] = &["rs", "toml", "yml", "yaml", "sh", "py", "mk"];

fn is_text_source(path: &str) -> bool {
    let name = path.rsplit_once('/').map_or(path, |(_, name)| name);
    path.starts_with(".cargo/")
        || name.starts_with("Dockerfile")
        || name.ends_with(".Dockerfile")
        || name == "Makefile"
        || name
            .rsplit_once('.')
            .is_some_and(|(_, ext)| TEXT_EXTENSIONS.contains(&ext))
}

/// Every code/config file git knows: tracked, or new and not ignored, so a
/// file is checked before its first `git add`.
fn tracked_sources(root: &Path) -> Result<Vec<Source>, String> {
    let mut paths = git_paths(
        root,
        &[
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ],
    )?;
    paths.sort_unstable();
    paths.dedup();
    let mut files = Vec::new();
    for path in paths {
        let full = root.join(&path);
        // A tracked file deleted in the working tree is not a source.
        if !is_text_source(&path) || !full.is_file() {
            continue;
        }
        let text = fs::read_to_string(&full).map_err(|e| format!("{path}: {e}"))?;
        files.push(Source { path, text });
    }
    Ok(files)
}

/// Whether the masked source calls one of the macros: a name, then `!`.
fn calls_macro(masked: &str) -> bool {
    let bytes = masked.as_bytes();
    macro_names().iter().any(|name| {
        masked.match_indices(name).any(|(at, _)| {
            let before = at.checked_sub(1).map(|i| bytes[i]);
            let after = &masked[at + name.len()..];
            !before.is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_')
                && after.trim_start().starts_with('!')
                && !after.trim_start().starts_with("!=")
        })
    })
}

/// Every rule over `files` under `policy`.
fn check(files: &[Source], policy: &Policy) -> Result<Outcome, String> {
    let mut violations = Vec::new();
    rules::policy_entries(files, policy, &mut violations);
    let mut sites = 0;
    for file in files {
        rules::cfg_names(file, policy, &mut violations);
        if file.path.ends_with(".rs") && calls_macro(&mask(&file.text)) {
            let parsed = syn::parse_file(&file.text)
                .map_err(|e| format!("{}: does not parse: {e}", file.path))?;
            let found = scan::find(&parsed, &macro_names(), false)
                .map_err(|e| format!("{}: {e}", file.path))?;
            sites += found.sites.len();
            rules::apply(file, policy, &found, &mut violations);
        }
    }
    Ok(Outcome { sites, violations })
}

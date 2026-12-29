//! Materialize the corpus (ADR-0995 decisions 2 and 4): a throwaway worktree
//! at a main commit, the runtime module installed, and every switch bug
//! applied by the port ladder's first tiers. The tree is never pushed or
//! merged. Tier 3 (function re-anchoring) and the model-drafted tier 4 are
//! later slices: a bug that tiers 1-2 cannot place is reported `unplaced`
//! and left out, never silently skipped.

use std::path::{Path, PathBuf};
use std::process::Command;

use super::manifest::{self, Kind, Manifest};
use super::runtime;

/// One bug directory: `<corpus>/bugs/<id>/`.
#[derive(Debug)]
pub(crate) struct Bug {
    pub(crate) manifest: Manifest,
    pub(crate) dir: PathBuf,
}

impl Bug {
    pub(crate) fn inject_patch(&self) -> PathBuf {
        self.dir.join("inject.patch")
    }
}

/// Every bug under `<corpus>/bugs/`, sorted by id; a malformed manifest is
/// an error naming its file.
pub(crate) fn load_bugs(corpus: &Path) -> Result<Vec<Bug>, String> {
    let bugs_dir = corpus.join("bugs");
    let mut bugs = Vec::new();
    for entry in std::fs::read_dir(&bugs_dir).map_err(|e| format!("{}: {e}", bugs_dir.display()))? {
        let dir = entry.map_err(|e| e.to_string())?.path();
        if !dir.is_dir() {
            continue;
        }
        let file = dir.join("bug.toml");
        let text =
            std::fs::read_to_string(&file).map_err(|e| format!("{}: {e}", file.display()))?;
        let manifest = manifest::parse(&text).map_err(|e| format!("{}: {e}", file.display()))?;
        let dirname = dir.file_name().map(|n| n.to_string_lossy().into_owned());
        if dirname.as_deref() != Some(manifest.id.as_str()) {
            return Err(format!(
                "{}: the directory name must be the id `{}`",
                dir.display(),
                manifest.id
            ));
        }
        bugs.push(Bug { manifest, dir });
    }
    bugs.sort_by(|a, b| a.manifest.id.cmp(&b.manifest.id));
    Ok(bugs)
}

/// Run `git` in `dir`, returning stdout, or the failure naming the command.
pub(crate) fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .map_err(|e| format!("git {}: {e}", args.join(" ")))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// Which ladder tier placed a bug.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Placed {
    Exact,
    ThreeWay,
}

/// Apply one bug's patch in `tree`: exact first, then three-way.
pub(crate) fn place(tree: &Path, patch: &Path) -> Result<Placed, String> {
    let patch = patch.to_str().ok_or("non-UTF-8 patch path")?;
    if git(tree, &["apply", "--index", patch]).is_ok() {
        return Ok(Placed::Exact);
    }
    // A three-way apply that conflicts leaves conflict markers in the tree and
    // unmerged index entries, which would break every later bug's build:
    // restore the tree to what it held before this patch.
    let before = git(tree, &["write-tree"])?;
    match git(tree, &["apply", "--index", "-3", patch]) {
        Ok(_) => Ok(Placed::ThreeWay),
        Err(e) => {
            git(tree, &["read-tree", "--reset", "-u", before.trim()])?;
            Err(e)
        }
    }
}

/// What materializing one bug concluded.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Placed(Placed),
    /// A static-lane bug: no switch patch to apply.
    Static,
    Unplaced(String),
}

/// Create a detached worktree of `repo` at `main_sha` in `tree`, install the
/// runtime module and apply every switch bug in id order.
pub(crate) fn materialize(
    repo: &Path,
    corpus: &Path,
    main_sha: &str,
    tree: &Path,
) -> Result<Vec<(String, Outcome)>, String> {
    let bugs = load_bugs(corpus)?;
    let tree_str = tree.to_str().ok_or("non-UTF-8 tree path")?;
    git(repo, &["worktree", "add", "--detach", tree_str, main_sha])?;
    runtime::install(tree)?;
    git(
        tree,
        &["add", runtime::MODULE_PATH, "relate/relate-core/src/lib.rs"],
    )?;
    let mut results = Vec::new();
    for bug in &bugs {
        let outcome = match bug.manifest.kind {
            Kind::Static => Outcome::Static,
            Kind::Switch => match place(tree, &bug.inject_patch()) {
                Ok(placed) => Outcome::Placed(placed),
                Err(e) => Outcome::Unplaced(e),
            },
        };
        results.push((bug.manifest.id.clone(), outcome));
    }
    Ok(results)
}

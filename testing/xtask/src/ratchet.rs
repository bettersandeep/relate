//! The merge-base plumbing the ratchet gates share: running git, reading
//! the tracked sources, and reading a committed file as it stood at the
//! merge base with a ref. A gate whose exception list may only shrink
//! compares its working copy against [`base_file`].

use std::fs;
use std::path::Path;
use std::process::Command;

/// The ref the ratchet compares against when `--base` is not given.
pub(crate) const DEFAULT_BASE: &str = "origin/main";

/// A tracked source file: workspace-relative `/` path and contents.
pub(crate) struct Source {
    pub(crate) path: String,
    pub(crate) text: String,
}

pub(crate) enum Base {
    /// The file as committed at the merge base.
    Text(String),
    /// The merge base predates the file: this change seeds it.
    Seeding,
}

pub(crate) fn git(root: &Path, args: &[&str]) -> Result<String, String> {
    let invocation = format!("git {}", args.join(" "));
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .map_err(|e| format!("{invocation}: {e}"))?;
    crate::workspace::expect_success(&out, &invocation)?;
    String::from_utf8(out.stdout).map_err(|e| format!("{invocation}: output is not UTF-8: {e}"))
}

/// A NUL-delimited git listing (`-z`) as its entries.
pub(crate) fn git_paths(root: &Path, args: &[&str]) -> Result<Vec<String>, String> {
    Ok(git(root, args)?
        .split('\0')
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect())
}

/// `path` at `merge-base(HEAD, base_ref)`. An unresolvable ref is
/// an error (the ratchet never fails open); a merge base whose tree lacks
/// the file is the seeding change.
pub(crate) fn base_file(root: &Path, base_ref: &str, path: &str) -> Result<Base, String> {
    let merge_base = git(root, &["merge-base", "HEAD", base_ref])?;
    let merge_base = merge_base.trim();
    let listed = git(root, &["ls-tree", "--name-only", merge_base, "--", path])?;
    if listed.trim().is_empty() {
        return Ok(Base::Seeding);
    }
    git(root, &["show", &format!("{merge_base}:{path}")]).map(Base::Text)
}

/// Every tracked `.rs` file with its contents. A path git lists but the
/// worktree deleted (a pending deletion) is skipped; any other unreadable
/// file is an error.
pub(crate) fn tracked_sources(root: &Path) -> Result<Vec<Source>, String> {
    let deleted = git_paths(root, &["ls-files", "-z", "--deleted", "--", "*.rs"])?;
    let mut out = Vec::new();
    for rel in git_paths(root, &["ls-files", "-z", "--", "*.rs"])? {
        if deleted.contains(&rel) {
            continue;
        }
        let text = fs::read_to_string(root.join(&rel)).map_err(|e| format!("{rel}: {e}"))?;
        out.push(Source { path: rel, text });
    }
    Ok(out)
}

/// The shrink-only comparison every counted ratchet shares: a key `now`
/// has that `base` lacks goes to `on_added`, a count raised past the
/// base's goes to `on_raised(key, old, new)`; lowered or equal passes.
pub(crate) fn raised<K: Ord>(
    base: &std::collections::BTreeMap<K, usize>,
    now: &std::collections::BTreeMap<K, usize>,
    on_added: impl Fn(&K) -> String,
    on_raised: impl Fn(&K, usize, usize) -> String,
) -> Vec<String> {
    now.iter()
        .filter_map(|(key, &n)| match base.get(key) {
            None => Some(on_added(key)),
            Some(&old) if n > old => Some(on_raised(key, old, n)),
            Some(_) => None,
        })
        .collect()
}

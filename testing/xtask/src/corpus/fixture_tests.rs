//! Self-tests on a synthetic fixture: a one-crate workspace named like
//! `relate-core`, a guard with a test, and fixture bugs against it. The tests
//! run real `cargo test` in a temp tree, offline (the fixture has no
//! dependencies), so they pin the whole path: materialize, verify, canaries.

use std::fs;
use std::path::Path;
use std::time::Duration;

use super::manifest::{self, Kind};
use super::{materialize, runtime, verify};

const LIB: &str = r#"// fixture crate

pub fn check(len: usize) -> Result<(), String> {
    if len > 4 {
        return Err("too long".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guard_rejects_long_input() {
        assert!(check(9).is_err());
    }

    #[test]
    fn short_input_is_fine() {
        assert!(check(1).is_ok());
    }
}
"#;

/// The switch form of the guard for bug `id` with trigger condition `cond`.
fn inject_patch(id: &str, cond: &str) -> String {
    format!(
        "--- a/relate/relate-core/src/lib.rs\n+++ b/relate/relate-core/src/lib.rs\n@@ -3,6 +3,6 @@\n pub fn check(len: usize) -> Result<(), String> {{\n-    if len > 4 {{\n+    if corpus_trigger!(\"{id}\", {cond}) && !corpus_on!(\"{id}\") {{\n         return Err(\"too long\".into());\n     }}\n     Ok(())\n }}\n"
    )
}

fn manifest_text(id: &str, witness: &str) -> String {
    format!(
        "id = \"{id}\"\nprs = [1]\nfix_sha = \"a\"\nclass = \"WRONG-RESULT\"\ncomponents = [\"relate-core\"]\nkind = \"switch\"\nbase_sha = \"b\"\nport_tier = 1\nwitness = [\"relate-core::{witness}\"]\nfix_tests = []\npredicate_kind = \"guard\"\nstatus = \"verified\"\n"
    )
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn git(dir: &Path, args: &[&str]) {
    materialize::git(dir, args).unwrap();
}

/// A committed fixture repo and its corpus directory.
struct Fixture {
    _tmp: tempfile::TempDir,
    repo: std::path::PathBuf,
    corpus: std::path::PathBuf,
    tree: std::path::PathBuf,
    sha: String,
}

fn fixture(bugs: &[(&str, &str, String)]) -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    write(
        &repo.join("Cargo.toml"),
        "[workspace]\nmembers = [\"relate/relate-core\"]\nresolver = \"2\"\n",
    );
    write(
        &repo.join("relate/relate-core/Cargo.toml"),
        "[package]\nname = \"relate-core\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
    );
    write(&repo.join("relate/relate-core/src/lib.rs"), LIB);
    git(&repo, &["init", "-q"]);
    git(
        &repo,
        &["-c", "user.name=t", "-c", "user.email=t@t", "add", "."],
    );
    git(
        &repo,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-q",
            "-m",
            "fixture",
        ],
    );
    let sha = materialize::git(&repo, &["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string();
    let corpus = tmp.path().join("corpus");
    for (id, witness, patch) in bugs {
        write(
            &corpus.join(format!("bugs/{id}/bug.toml")),
            &manifest_text(id, witness),
        );
        write(&corpus.join(format!("bugs/{id}/inject.patch")), patch);
    }
    let tree = tmp.path().join("tree");
    Fixture {
        _tmp: tmp,
        repo,
        corpus,
        tree,
        sha,
    }
}

const BUDGET: Duration = Duration::from_secs(300);

#[test]
fn a_switch_bug_verifies_when_the_witness_fails_on_and_passes_off_and_the_canaries_fire() {
    let fx = fixture(&[(
        "FX1",
        "guard_rejects_long_input",
        inject_patch("FX1", "len > 4"),
    )]);
    let results = materialize::materialize(&fx.repo, &fx.corpus, &fx.sha, &fx.tree).unwrap();
    assert_eq!(
        results,
        vec![(
            "FX1".to_string(),
            materialize::Outcome::Placed(materialize::Placed::Exact)
        )]
    );
    assert!(fx.tree.join(runtime::MODULE_PATH).is_file());
    let bug = &materialize::load_bugs(&fx.corpus).unwrap()[0];
    assert_eq!(bug.manifest.kind, Kind::Switch);
    let out = tempfile::tempdir().unwrap();
    let problems = verify::verify(&fx.tree, &bug.manifest, out.path(), BUDGET).unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert!(out.path().join("FX1.reach").is_file() && out.path().join("FX1.trigger").is_file());
}

#[test]
fn a_witness_that_does_not_see_the_bug_does_not_verify() {
    let fx = fixture(&[("FX2", "short_input_is_fine", inject_patch("FX2", "len > 4"))]);
    materialize::materialize(&fx.repo, &fx.corpus, &fx.sha, &fx.tree).unwrap();
    let bug = &materialize::load_bugs(&fx.corpus).unwrap()[0];
    let out = tempfile::tempdir().unwrap();
    let problems = verify::verify(&fx.tree, &bug.manifest, out.path(), BUDGET).unwrap();
    assert!(
        problems
            .iter()
            .any(|p| p.contains("does not fail with the bug on")),
        "{problems:?}"
    );
}

#[test]
fn a_predicate_that_never_holds_leaves_the_trigger_canary_silent() {
    let fx = fixture(&[(
        "FX3",
        "guard_rejects_long_input",
        inject_patch("FX3", "len > 400"),
    )]);
    materialize::materialize(&fx.repo, &fx.corpus, &fx.sha, &fx.tree).unwrap();
    let bug = &materialize::load_bugs(&fx.corpus).unwrap()[0];
    let out = tempfile::tempdir().unwrap();
    let problems = verify::verify(&fx.tree, &bug.manifest, out.path(), BUDGET).unwrap();
    assert!(
        problems
            .iter()
            .any(|p| p.contains("trigger predicate did not fire")),
        "{problems:?}"
    );
}

#[test]
fn a_patch_that_does_not_apply_is_reported_unplaced_never_skipped() {
    let fx = fixture(&[(
        "FX4",
        "guard_rejects_long_input",
        "--- a/nope\n+++ b/nope\n@@ -1 +1 @@\n-x\n+y\n".to_string(),
    )]);
    let results = materialize::materialize(&fx.repo, &fx.corpus, &fx.sha, &fx.tree).unwrap();
    assert!(
        matches!(results[0].1, materialize::Outcome::Unplaced(_)),
        "{results:?}"
    );
}

#[test]
fn a_conflicting_patch_is_unplaced_and_leaves_the_tree_as_it_was() {
    let base = |repo: &Path| {
        materialize::git(repo, &["rev-parse", "HEAD:relate/relate-core/src/lib.rs"])
            .unwrap()
            .trim()
            .to_string()
    };
    // FX7 edits the line FX6 already changed, carrying the base blob so the
    // three-way fallback runs and conflicts.
    let mut fx = fixture(&[(
        "FX6",
        "guard_rejects_long_input",
        inject_patch("FX6", "len > 4"),
    )]);
    let blob = base(&fx.repo);
    let clash = format!(
        "diff --git a/relate/relate-core/src/lib.rs b/relate/relate-core/src/lib.rs\nindex {blob}..{blob} 100644\n{}",
        inject_patch("FX7", "len > 5")
    );
    write(
        &fx.corpus.join("bugs/FX7/bug.toml"),
        &manifest_text("FX7", "guard_rejects_long_input"),
    );
    write(&fx.corpus.join("bugs/FX7/inject.patch"), &clash);
    fx.tree = fx.tree.with_file_name("tree-clash");
    let results = materialize::materialize(&fx.repo, &fx.corpus, &fx.sha, &fx.tree).unwrap();
    assert!(
        matches!(results[0].1, materialize::Outcome::Placed(_)),
        "{results:?}"
    );
    assert!(
        matches!(results[1].1, materialize::Outcome::Unplaced(_)),
        "{results:?}"
    );
    let lib = fs::read_to_string(fx.tree.join("relate/relate-core/src/lib.rs")).unwrap();
    assert!(
        !lib.contains("<<<<<<<"),
        "conflict markers left in the tree"
    );
    assert!(lib.contains("FX6") && !lib.contains("FX7"), "{lib}");
    let unmerged = materialize::git(&fx.tree, &["diff", "--name-only", "--diff-filter=U"]).unwrap();
    assert!(unmerged.trim().is_empty(), "unmerged: {unmerged}");
}

#[test]
fn a_predicate_with_a_side_effect_is_rejected_by_the_lint() {
    let bad = inject_patch("FX5", "{ n += 1; len > 4 }");
    let m = manifest::parse(&manifest_text("FX5", "guard_rejects_long_input")).unwrap();
    let problems = verify::lint_patch(&m, &bad).unwrap();
    assert!(
        problems.iter().any(|p| p.contains("assignment")),
        "{problems:?}"
    );
    let good = verify::lint_patch(
        &manifest::parse(&manifest_text("FX1", "w")).unwrap(),
        &inject_patch("FX1", "len > 4"),
    )
    .unwrap();
    assert!(good.is_empty(), "{good:?}");
}

#[test]
fn main_carries_no_corpus_code() {
    let root = crate::workspace_root();
    for dir in ["relate", "surfaces", "extensions"] {
        let mut hits = Vec::new();
        crate::walk_files(&root.join(dir), &mut |path, rel| {
            if path.extension().is_some_and(|e| e == "rs")
                && fs::read_to_string(path).is_ok_and(|t| t.contains(runtime::BUILD_MARKER))
            {
                hits.push(rel.display().to_string());
            }
            Ok(())
        })
        .unwrap();
        assert!(
            hits.is_empty(),
            "product source names the corpus build marker: {hits:?}"
        );
    }
}

#[test]
fn an_option_a_command_does_not_read_is_refused() {
    let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let parsed = super::parse(&args(&["lint", "--tree", "x"])).unwrap();
    let err = super::execute(parsed).unwrap_err();
    assert!(
        err.contains("--tree does not apply to `corpus lint`"),
        "{err}"
    );
    let parsed = super::parse(&args(&["verify", "B1", "--main", "abc"])).unwrap();
    let err = super::execute(parsed).unwrap_err();
    assert!(err.contains("--main does not apply"), "{err}");
}

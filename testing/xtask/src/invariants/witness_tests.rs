//! The witness byte search over fixture buffers and files, and the env
//! refusal. The real compiles are in `rustc_tests.rs`.

use std::ffi::OsString;
use std::path::PathBuf;

use super::witness::{
    contains_corpus_marker, contains_marker, file_has_marker, refuse_switch_in_env, scan_files,
    CORPUS_MARKER, MARKER,
};

fn vars(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
    pairs
        .iter()
        .map(|(k, v)| (OsString::from(k), OsString::from(v)))
        .collect()
}

#[test]
fn the_marker_is_found_at_the_start_the_middle_and_the_end() {
    let mut buffer = vec![0xAA; 100];
    assert!(!contains_marker(&buffer));
    for at in [0, 37, 68] {
        let mut with = buffer.clone();
        with[at..at + 32].copy_from_slice(&MARKER);
        assert!(contains_marker(&with), "marker at {at}");
    }
    buffer.extend_from_slice(&MARKER);
    assert!(contains_marker(&buffer));
}

#[test]
fn near_misses_and_short_buffers_are_not_the_marker() {
    assert!(!contains_marker(&[]));
    assert!(!contains_marker(&MARKER[..31]));
    let mut other_version = MARKER;
    other_version[29] = b'2';
    assert!(!contains_marker(&other_version));
    let doubled_first = [&MARKER[..1], &MARKER[..31]].concat();
    assert!(!contains_marker(&doubled_first));
    // The text without its two NUL bytes is not the 32-byte marker.
    assert!(!contains_marker(b"RELATE-UNCHECKED-INVARIANTS-v1"));
}

#[test]
fn a_marker_after_a_false_start_is_still_found() {
    let mut buffer = MARKER[..20].to_vec();
    buffer.extend_from_slice(&MARKER);
    assert!(contains_marker(&buffer));
}

#[test]
fn scanning_names_each_carrying_file_and_errors_on_a_missing_one() {
    let dir = crate::scratch_dir().unwrap();
    let clean = dir.path().join("clean");
    let dirty = dir.path().join("dirty");
    std::fs::write(&clean, b"nothing here").unwrap();
    std::fs::write(&dirty, [b"head".as_slice(), &MARKER, b"tail"].concat()).unwrap();
    assert!(scan_files(std::slice::from_ref(&clean)).unwrap().is_empty());
    let found = scan_files(&[clean.clone(), dirty.clone()]).unwrap();
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("dirty"), "{found:?}");
    let missing: PathBuf = dir.path().join("absent");
    let error = scan_files(&[clean, missing]).unwrap_err();
    assert!(error.contains("absent"), "{error}");
    assert!(file_has_marker(&dirty).unwrap());
}

#[test]
fn the_env_refusal_names_the_variable_for_every_rustflags_spelling() {
    for name in [
        "RUSTFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
        "CARGO_BUILD_RUSTFLAGS",
        "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS",
    ] {
        let value = "-C opt-level=3\x1f--cfg\x1frelate_unchecked_invariants";
        let error = refuse_switch_in_env(vars(&[(name, value)])).unwrap_err();
        assert!(error.contains(name), "{error}");
    }
    // The acknowledgement cfg contains the switch's name.
    assert!(refuse_switch_in_env(vars(&[(
        "RUSTFLAGS",
        "--cfg relate_unchecked_invariants_acknowledged"
    )]))
    .is_err());
}

#[test]
fn the_env_refusal_ignores_unrelated_variables_and_clean_flags() {
    assert!(refuse_switch_in_env(vars(&[
        ("RUSTFLAGS", "-C link-arg=-fuse-ld=mold"),
        ("CARGO_TARGET_DIR", "relate_unchecked_invariants"),
        ("NOTES", "--cfg relate_unchecked_invariants"),
    ]))
    .is_ok());
    assert!(refuse_switch_in_env(vars(&[])).is_ok());
}

#[test]
fn the_corpus_marker_is_found_alone_and_named_apart_from_the_witness() {
    assert!(!contains_corpus_marker(b"RELATE_BUG_CORPUS_BUIL"));
    assert!(contains_corpus_marker(
        &[b"head".as_slice(), CORPUS_MARKER, b"tail"].concat()
    ));
    assert!(!contains_marker(CORPUS_MARKER));
    let dir = crate::scratch_dir().unwrap();
    let clean = dir.path().join("clean");
    let dirty = dir.path().join("dirty");
    std::fs::write(&clean, b"a release binary").unwrap();
    std::fs::write(&dirty, [b"x".as_slice(), CORPUS_MARKER].concat()).unwrap();
    assert!(scan_files(std::slice::from_ref(&clean)).unwrap().is_empty());
    let found = scan_files(&[clean, dirty]).unwrap();
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].contains("bug-corpus build marker") && found[0].contains("dirty"),
        "{found:?}"
    );
}

#[test]
fn an_artifact_finding_ends_with_the_remediation_block() {
    let text = super::artifact_remediation();
    for part in [
        "Why it is a rule: ADR-0983",
        "How to fix: ",
        "Escalate when: ",
        "docs/testing/verification-gates.md",
    ] {
        assert!(text.contains(part), "{part} missing from {text}");
    }
}

/// The lane's two artifact legs read the exit code of `check-invariants
/// --artifact`: a default build's test binary must give 0, and the unchecked
/// build's must give exactly 1 (the lane treats any other code as "not
/// unchecked"). Here a file standing in for each build is planted, and the
/// outcome behind the exit code is asserted, so a command that stopped
/// reporting the witness, or reported a failed search as a finding, goes red.
#[test]
fn the_artifact_command_is_clean_on_a_default_build_and_red_on_a_planted_witness() {
    use crate::Outcome;

    let dir = crate::scratch_dir().unwrap();
    let default_build = dir.path().join("default-build");
    let unchecked_build = dir.path().join("unchecked-build");
    std::fs::write(
        &default_build,
        b"ELF test binary, switchable checks compiled in",
    )
    .unwrap();
    std::fs::write(
        &unchecked_build,
        [b"ELF test binary".as_slice(), &MARKER, b"rest"].concat(),
    )
    .unwrap();

    assert!(matches!(
        super::artifact_outcome(std::slice::from_ref(&default_build)),
        Outcome::Clean
    ));
    assert!(matches!(
        super::artifact_outcome(std::slice::from_ref(&unchecked_build)),
        Outcome::Findings
    ));
    // One planted file among clean ones is still red.
    assert!(matches!(
        super::artifact_outcome(&[default_build.clone(), unchecked_build.clone()]),
        Outcome::Findings
    ));
    // A search that cannot run is an error (exit 2), never a finding the lane
    // would read as "carries the witness".
    assert!(matches!(
        super::artifact_outcome(&[dir.path().join("absent")]),
        Outcome::Error
    ));
}

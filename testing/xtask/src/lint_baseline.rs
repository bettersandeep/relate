//! `cargo xtask lint-baseline`: the shrink-only count of lint waivers
//! (ADR-0963).
//!
//! Every `#[expect(lint, ..)]` in a tracked `.rs` file is a waiver. The
//! gate counts them per (crate directory, lint) on the parsed syntax tree
//! and compares the counts with the committed
//! [`BASELINE`]: any waiver the tree adds, and any recorded count the
//! change raises past the merge base, fails; a recorded count the tree no
//! longer reaches fails until the file is lowered. Every lint counts, not
//! only the ones the workspace table names, so waivers cannot drift onto an
//! unratcheted lint.
//!
//! Line grammar of the baseline (`#` comment lines and blanks skipped):
//!
//! ```text
//! <crate-dir> <lint> <count>
//! ```

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::ExitCode;

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use syn::punctuated::Punctuated;
use syn::visit::Visit;
use syn::{Attribute, Meta, Token};

use crate::committed_list;
use crate::ratchet::{base_file, git_paths, raised, tracked_sources, Base, Source, DEFAULT_BASE};
use crate::unsafe_policy::EXCLUDED;
use crate::{report, Verdict};

/// Committed baseline, relative to the workspace root.
const BASELINE: &str = "testing/xtask/lint-baseline.txt";

const HELP: &str = "\
Count lint waivers and hold them to the committed baseline (ADR-0963).

Usage: cargo xtask lint-baseline [OPTIONS]

Options:
  --base <REF>  Ref whose merge base the baseline ratchet compares
                against (default: origin/main; a ref that does not
                resolve fails the gate: fetch it, or pass --base)
  --update      Rewrite testing/xtask/lint-baseline.txt from the tree
                (the ratchet still fails an entry that is new or raised)
  -h, --help    Print help

Counts every `#[expect(..)]` in a tracked `.rs` file, keyed by crate
directory and lint (`#![expect]` and `cfg_attr(.., expect(..))` included).
A tree count above the recorded one, or an entry the merge base did not
have, fails; a recorded count the tree no longer reaches fails until the
file is lowered. The baseline only shrinks.

Exit status:
  0  clean
  1  violations, each printed as `<crate> <lint>: <reason>`
  2  usage error, or git/the baseline/a source file could not be read or parsed
";

/// A waived lint in a crate: the unit the baseline counts.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct WaiverKey {
    crate_dir: String,
    lint: String,
}

impl std::fmt::Display for WaiverKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.crate_dir, self.lint)
    }
}

/// Waiver key → number of `#[expect]` waivers.
type Counts = BTreeMap<WaiverKey, usize>;

fn lint_name(path: &syn::Path) -> String {
    path.segments
        .iter()
        .map(|s| s.ident.to_string())
        .collect::<Vec<_>>()
        .join("::")
}

/// The lints named by one `expect(..)` argument list; `reason = ".."` and
/// other name-value pairs are not lints.
fn expect_lints(metas: &Punctuated<Meta, Token![,]>, out: &mut Vec<String>) {
    for meta in metas {
        if let Meta::Path(p) = meta {
            out.push(lint_name(p));
        }
    }
}

fn parse_metas(list: &syn::MetaList) -> Result<Punctuated<Meta, Token![,]>, syn::Error> {
    list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
}

/// The lints one attribute waives: an `expect(..)`, or the `expect(..)`
/// arms of a `cfg_attr(<predicate>, ..)`.
fn waived(meta: &Meta, out: &mut Vec<String>) -> Result<(), syn::Error> {
    let Meta::List(list) = meta else {
        return Ok(());
    };
    if list.path.is_ident("expect") {
        expect_lints(&parse_metas(list)?, out);
    } else if list.path.is_ident("cfg_attr") {
        for arm in parse_metas(list)?.iter().skip(1) {
            waived(arm, out)?;
        }
    }
    Ok(())
}

struct Collector {
    lints: Vec<String>,
    error: Option<syn::Error>,
}

impl Collector {
    fn record(&mut self, meta: &Meta) {
        if let Err(e) = waived(meta, &mut self.lints) {
            self.error.get_or_insert(e);
        }
    }

    /// The `#[..]` attributes inside a macro's token stream, which syn
    /// leaves opaque: a waiver written in a `macro_rules!` body or a macro
    /// call's input counts as one, the same as one written in the open.
    /// One attribute's tokens from inside a macro. A macro fragment such as
    /// `#[$meta]` is not an attribute yet and is skipped; a malformed
    /// `expect` or `cfg_attr` is an error, as it is in the open.
    fn record_tokens(&mut self, attr: TokenStream) {
        let waiver_head = matches!(
            attr.clone().into_iter().next(),
            Some(TokenTree::Ident(id)) if id == "expect" || id == "cfg_attr"
        );
        match syn::parse2::<Meta>(attr) {
            Ok(meta) => self.record(&meta),
            Err(e) if waiver_head => {
                self.error.get_or_insert(e);
            }
            Err(_) => {}
        }
    }

    fn scan_tokens(&mut self, tokens: TokenStream) {
        let mut trees = tokens.into_iter().peekable();
        while let Some(tree) = trees.next() {
            match tree {
                TokenTree::Punct(p) if p.as_char() == '#' => {
                    // `#` or `#!`, then the bracket group of the attribute.
                    if matches!(trees.peek(), Some(TokenTree::Punct(b)) if b.as_char() == '!') {
                        trees.next();
                    }
                    if let Some(TokenTree::Group(g)) = trees.peek() {
                        if g.delimiter() == Delimiter::Bracket {
                            self.record_tokens(g.stream());
                        }
                    }
                }
                TokenTree::Group(g) => self.scan_tokens(g.stream()),
                _ => {}
            }
        }
    }
}

impl<'ast> Visit<'ast> for Collector {
    fn visit_attribute(&mut self, attr: &'ast Attribute) {
        self.record(&attr.meta);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        self.scan_tokens(mac.tokens.clone());
    }
}

/// Every lint waived by an `#[expect]` in `src`, one entry per waiver.
fn waivers_in(src: &str) -> Result<Vec<String>, syn::Error> {
    let file = syn::parse_file(src)?;
    let mut collector = Collector {
        lints: Vec::new(),
        error: None,
    };
    collector.visit_file(&file);
    match collector.error {
        Some(e) => Err(e),
        None => Ok(collector.lints),
    }
}

/// The crate directory a file belongs to: the longest `Cargo.toml`
/// directory that prefixes it, or `.` for a file under none.
fn crate_of<'a>(path: &str, crate_dirs: &'a [String]) -> &'a str {
    crate_dirs
        .iter()
        .filter(|d| path.starts_with(&format!("{d}/")))
        .max_by_key(|d| d.len())
        .map_or(".", String::as_str)
}

fn crate_dirs(root: &Path) -> Result<Vec<String>, String> {
    Ok(git_paths(
        root,
        &["ls-files", "-z", "--", "Cargo.toml", "*/Cargo.toml"],
    )?
    .iter()
    .filter_map(|p| p.strip_suffix("/Cargo.toml"))
    .map(str::to_string)
    .collect())
}

fn count(sources: &[Source], dirs: &[String]) -> Result<Counts, String> {
    let mut counts = Counts::new();
    for src in sources.iter().filter(|s| {
        !EXCLUDED
            .iter()
            .any(|x| s.path.starts_with(&format!("{}/", x.dir)))
    }) {
        let lints = waivers_in(&src.text).map_err(|e| format!("{}: {e}", src.path))?;
        for lint in lints {
            *counts
                .entry(WaiverKey {
                    crate_dir: crate_of(&src.path, dirs).to_string(),
                    lint,
                })
                .or_default() += 1;
        }
    }
    Ok(counts)
}

fn parse(text: &str, list_path: &str) -> Result<Counts, String> {
    let mut counts = Counts::new();
    // `parse_entries` owns the line grammar's trim/comment/position and
    // duplicate rules; the entry text is the key, so a repeated key fails.
    committed_list::parse_entries(text, list_path, |line| {
        let mut parts = line.split_whitespace();
        let (Some(krate), Some(lint), Some(n), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err("expected `<crate-dir> <lint> <count>`".to_string());
        };
        let n: usize = n.parse().map_err(|_| format!("'{n}' is not a count"))?;
        if n == 0 {
            return Err("a count of 0 is an entry to delete".to_string());
        }
        counts.insert(
            WaiverKey {
                crate_dir: krate.to_string(),
                lint: lint.to_string(),
            },
            n,
        );
        Ok(format!("{krate} {lint}"))
    })?;
    Ok(counts)
}

fn render(counts: &Counts) -> String {
    let mut out = String::from(
        "# Lint waivers: `#[expect]` counts per crate directory and lint (ADR-0963).\n\
         # Generated by `cargo xtask lint-baseline --update`; the ratchet only lets it shrink.\n",
    );
    for (key, n) in counts {
        out.push_str(&format!("{key} {n}\n"));
    }
    out
}

/// Tree against the committed baseline: a waiver the file does not
/// record, and a record the tree no longer reaches, both fail.
fn compare(tree: &Counts, recorded: &Counts) -> Vec<String> {
    let mut out = Vec::new();
    for (key, n) in tree {
        let want = recorded.get(key).copied().unwrap_or(0);
        if *n > want {
            out.push(format!(
                "{key}: {n} waivers, baseline records {want}; a new #[expect] is a waiver the baseline only shrinks past (fix the site)"
            ));
        }
    }
    for (key, want) in recorded {
        let n = tree.get(key).copied().unwrap_or(0);
        if n < *want {
            out.push(format!(
                "{key}: baseline records {want}, tree has {n}; lower it with `cargo xtask lint-baseline --update`"
            ));
        }
    }
    out
}

/// What `now` records that `base` (the merge base's file) did not: a new
/// entry or a raised count. The baseline only shrinks.
fn ratchet(base: &Counts, now: &Counts) -> Vec<String> {
    raised(
        base,
        now,
        |key| format!("{key}: baseline entry added; the baseline only shrinks"),
        |key, old, n| {
            format!("{key}: recorded count raised {old} -> {n}; the baseline only shrinks")
        },
    )
}

fn verdict(root: &Path, base_ref: &str) -> Result<Verdict, String> {
    let sources = tracked_sources(root)?;
    let tree = count(&sources, &crate_dirs(root)?)?;
    let recorded = parse(&committed_list::read(root, BASELINE)?, BASELINE)?;

    let mut violations = compare(&tree, &recorded);
    let ratchet_note = match base_file(root, base_ref, BASELINE)? {
        Base::Text(base) => {
            violations.extend(ratchet(&parse(&base, "merge-base baseline")?, &recorded));
            "ratchet against the merge base"
        }
        Base::Seeding => "merge base has no baseline: seeding, ratchet skipped",
    };
    Ok(Verdict {
        opening: format!(
            "lint-baseline: {} waivers across {} (crate, lint) entries, {ratchet_note}",
            tree.values().sum::<usize>(),
            tree.len()
        ),
        violations,
    })
}

/// `--update`: rewrite the baseline from the tree. The ratchet and the
/// compare still run on the rewritten file, so a new or raised entry fails.
fn rewrite(root: &Path) -> Result<(), String> {
    let tree = count(&tracked_sources(root)?, &crate_dirs(root)?)?;
    fs::write(root.join(BASELINE), render(&tree)).map_err(|e| format!("{BASELINE}: {e}"))
}

pub(crate) fn run(args: &[String]) -> ExitCode {
    let mut base_ref = DEFAULT_BASE;
    let mut update = false;
    let mut rest = args.iter().skip(1);
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{HELP}");
                return ExitCode::SUCCESS;
            }
            "--update" => update = true,
            "--base" => match rest.next() {
                Some(r) => base_ref = r.as_str(),
                None => return crate::usage_error("--base needs a ref"),
            },
            other => return crate::usage_error(&format!("unexpected argument '{other}'")),
        }
    }
    let root = crate::workspace_root();
    if update {
        if let Err(e) = rewrite(&root) {
            eprintln!("error: {e}");
            return crate::Outcome::Error.exit_code();
        }
    }
    report(verdict(&root, base_ref)).exit_code()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counts(pairs: &[(&str, &str, usize)]) -> Counts {
        pairs
            .iter()
            .map(|(c, l, n)| {
                (
                    WaiverKey {
                        crate_dir: c.to_string(),
                        lint: l.to_string(),
                    },
                    *n,
                )
            })
            .collect()
    }

    #[test]
    fn counts_every_waiver_form_and_ignores_reasons_and_strings() {
        let src = r##"
            #![expect(dead_code, reason = "inner")]
            #[expect(clippy::a, clippy::b, reason = "two lints")]
            fn f() { let _ = "#[expect(clippy::c)]"; }
            #[cfg_attr(test, expect(clippy::d))]
            fn g() {}
            #[allow(clippy::e)]
            fn h() {}
        "##;
        let mut got = waivers_in(src).unwrap();
        got.sort();
        assert_eq!(got, ["clippy::a", "clippy::b", "clippy::d", "dead_code"]);
    }

    #[test]
    fn a_waiver_inside_a_nested_item_is_counted() {
        let src = "mod m { impl X { #[expect(clippy::a, reason = \"r\")] fn f() {} } }";
        assert_eq!(waivers_in(src).unwrap(), ["clippy::a"]);
    }

    #[test]
    fn the_nearest_crate_directory_owns_a_file() {
        let dirs = vec!["a".to_string(), "a/b".to_string()];
        assert_eq!(crate_of("a/b/src/x.rs", &dirs), "a/b");
        assert_eq!(crate_of("a/src/x.rs", &dirs), "a");
        assert_eq!(crate_of("loose.rs", &dirs), ".");
    }

    #[test]
    fn the_file_round_trips_and_rejects_bad_lines() {
        let tree = counts(&[("a", "clippy::x", 2), ("b", "dead_code", 1)]);
        assert_eq!(parse(&render(&tree), "l").unwrap(), tree);
        for bad in [
            "a clippy::x",
            "a clippy::x many",
            "a clippy::x 0",
            "a l 1\na l 2",
        ] {
            assert!(parse(bad, "l").is_err(), "accepted: {bad}");
        }
    }

    #[test]
    fn canary_a_new_waiver_fails_and_a_fixed_one_must_lower_the_file() {
        let recorded = counts(&[("a", "clippy::x", 2)]);
        assert!(compare(&recorded, &recorded).is_empty());

        let added = counts(&[("a", "clippy::x", 3)]);
        assert!(compare(&added, &recorded)[0].contains("3 waivers, baseline records 2"));
        let on_new_lint = counts(&[("a", "clippy::x", 2), ("a", "clippy::y", 1)]);
        assert_eq!(compare(&on_new_lint, &recorded).len(), 1);

        let fixed = counts(&[("a", "clippy::x", 1)]);
        assert!(compare(&fixed, &recorded)[0].contains("lower it"));
        assert!(compare(&Counts::new(), &recorded)[0].contains("tree has 0"));
    }

    #[test]
    fn a_waiver_inside_a_macro_body_counts() {
        let src = "macro_rules! m { () => { #[expect(clippy::x, reason = \"r\")] fn f() {} } }\n\
                   fn g() { vec![ { #[expect(dead_code)] 1 } ]; }";
        let lints = waivers_in(src).unwrap();
        assert_eq!(lints, ["clippy::x", "dead_code"]);
    }

    #[test]
    fn a_macro_fragment_attribute_is_skipped_but_a_malformed_waiver_fails() {
        let src = "macro_rules! m { ($(#[$meta:meta])*) => { $(#[$meta])* fn f() {} } }";
        assert!(waivers_in(src).unwrap().is_empty());
        assert!(waivers_in("macro_rules! m { () => { #[expect(=)] fn f() {} } }").is_err());
    }

    #[test]
    fn canary_the_ratchet_refuses_a_raised_or_new_entry_and_allows_shrinking() {
        let base = counts(&[("a", "clippy::x", 2)]);
        assert!(ratchet(&base, &base).is_empty());
        assert!(ratchet(&base, &counts(&[("a", "clippy::x", 1)])).is_empty());
        assert!(ratchet(&base, &Counts::new()).is_empty());
        assert!(ratchet(&base, &counts(&[("a", "clippy::x", 3)]))[0].contains("raised 2 -> 3"));
        assert!(ratchet(&base, &counts(&[("b", "clippy::x", 1)]))[0].contains("entry added"));
    }
}

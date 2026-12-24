//! The recursion inventory (ADR-0982, ADR-0990): every parser function that
//! re-enters the grammar has a row in `tests/recursion-inventory.tsv`, and
//! every construct that nests inside itself has a template whose cap under the
//! wasm budget is pinned in that same file. A recursive rule added without a
//! row fails `every_recursive_rule_has_a_row`, so the host-stack probe set
//! cannot silently miss a path again.
//!
//! "Re-enters the grammar" is derived, not listed: a function is recursive
//! when its body calls one of the depth guards the parser declares (the
//! `enter`/`with` names of every `depth_guard_family!` invocation, plus
//! `with_stack_charge`), or one of the grammar's own entry points, which are
//! the functions the guards wrap.
use super::stack_budget::{assert_budget_refusal, budgeted};
use super::*;
use crate::lexer::ParseOptions;
use crate::parser::MAX_NESTING_DEPTH;
use crate::stack_budget::ESP_IDF_BUDGET_UNITS;
use relate_test_support::run_with_big_stack;
use std::collections::{BTreeMap, BTreeSet};

const INVENTORY: &str = include_str!("../../../tests/recursion-inventory.tsv");
const ESP_IDF_MEASUREMENTS: &str = include_str!("../../../tests/espidf-stack-measurements.tsv");

/// The grammar's entry points: the functions the guards wrap. A body that
/// calls one re-enters the grammar even when it names no guard itself.
const GRAMMAR_ENTRY_POINTS: &[&str] = &[
    "parse_expression(",
    "parse_expression)",
    "parse_statement_block(",
    "parse_label_or(",
    "parse_label_unary(",
    "parse_value_type(",
    "parse_pattern_path(",
    "parse_clause(",
    "parse_statement(",
    "parse_query(",
    "parse_search_spec(",
    "parse_regular_query(",
    "parse_unary(",
    "parse_primary(",
    "parse_label_expr_body(",
    "parse_legacy_colon_chain(",
    "parse_rel_pattern(",
    "parse_pattern_path_body(",
    "parse_when_branch_body(",
];

/// Where a recursive function's row points.
#[derive(Clone, Debug, PartialEq)]
enum RuleTarget {
    /// It nests as this inventory construct.
    Construct(&'static str),
    /// It adds no nesting level of its own, for this stated reason (a key
    /// into the `reason` rows).
    Exempt(&'static str),
}

struct Construct {
    pre: &'static str,
    open: &'static str,
    core: &'static str,
    close: &'static str,
    post: &'static str,
    cap: usize,
}

impl Construct {
    fn statement(&self, n: usize) -> String {
        format!(
            "{}{}{}{}{}",
            self.pre,
            self.open.repeat(n),
            self.core,
            self.close.repeat(n),
            self.post
        )
    }
}

struct Inventory {
    /// The parser's depth cap: declared by exactly one `limit` row.
    limit: usize,
    constructs: BTreeMap<&'static str, Construct>,
    rules: BTreeMap<&'static str, RuleTarget>,
    reasons: BTreeSet<&'static str>,
}

fn inventory() -> Inventory {
    let mut limit = None;
    let mut inv = Inventory {
        limit: 0,
        constructs: BTreeMap::new(),
        rules: BTreeMap::new(),
        reasons: BTreeSet::new(),
    };
    for line in INVENTORY.lines().filter(|l| !l.starts_with('#')) {
        let cols: Vec<&'static str> = line.split('\t').collect();
        let width = match cols[0] {
            "limit" | "reason" | "rule" => 3,
            "construct" => 9,
            other => panic!("unknown inventory row kind {other:?}"),
        };
        assert_eq!(cols.len(), width, "{} row shape: {line}", cols[0]);
        match cols[0] {
            "limit" => {
                assert_eq!(cols[1], "max_nesting_depth", "{line}");
                let value = cols[2].parse().expect("a numeric limit");
                assert!(limit.replace(value).is_none(), "a second limit row: {line}");
            }
            "reason" => {
                assert!(inv.reasons.insert(cols[1]), "a second reason row: {line}");
            }
            "construct" => {
                let construct = Construct {
                    pre: cols[2],
                    open: cols[3],
                    core: cols[4],
                    close: cols[5],
                    post: cols[6],
                    cap: cols[7].parse().expect("a numeric cap"),
                };
                let name = cols[1];
                assert!(
                    inv.constructs.insert(name, construct).is_none(),
                    "a second construct row: {line}"
                );
            }
            "rule" => {
                let target = match cols[2].strip_prefix("exempt:") {
                    Some(reason) => RuleTarget::Exempt(reason),
                    None => RuleTarget::Construct(cols[2]),
                };
                assert!(inv.rules.insert(cols[1], target).is_none(), "{line}");
            }
            _ => unreachable!("the width table admits only the four row kinds"),
        }
    }
    inv.limit = limit.expect("the inventory's limit row");
    inv
}

/// Every `.rs` under `src/parser`, tests excluded.
fn parser_sources() -> Vec<String> {
    fn walk(dir: &std::path::Path, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).expect("read the parser source dir") {
            let path = entry.expect("dir entry").path();
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if path.is_dir() {
                if name != "tests" {
                    walk(&path, out);
                }
            } else if name.ends_with(".rs") && name != "tests.rs" {
                out.push(std::fs::read_to_string(&path).expect("read a parser source"));
            }
        }
    }
    let mut out = Vec::new();
    walk(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/parser"),
        &mut out,
    );
    out
}

/// The guard call spellings the parser declares: the `enter = x` and
/// `with = y` names of every `depth_guard_family!` invocation, plus the
/// construct-level charge.
fn guard_calls(sources: &[String]) -> Vec<String> {
    let mut calls = vec!["with_stack_charge(".to_string()];
    for source in sources {
        for line in source.lines() {
            let line = line.trim();
            for key in ["enter = ", "with = "] {
                if let Some(rest) = line.strip_prefix(key) {
                    calls.push(format!("{}(", rest.trim_end_matches(',')));
                }
            }
        }
    }
    assert!(calls.len() > 5, "found the depth_guard_family! invocations");
    calls
}

/// The names of the recursive functions and of every function.
fn scan_parser_sources() -> (BTreeSet<String>, BTreeSet<String>) {
    let sources = parser_sources();
    let guards = guard_calls(&sources);
    let (mut recursive, mut all) = (BTreeSet::new(), BTreeSet::new());
    for source in &sources {
        let mut parts = source.split("fn ");
        parts.next();
        for part in parts {
            let name: String = part
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            if name.is_empty() {
                continue;
            }
            all.insert(name.clone());
            let enters = GRAMMAR_ENTRY_POINTS.iter().any(|c| part.contains(c))
                || guards.iter().any(|c| part.contains(c.as_str()));
            if enters {
                recursive.insert(name);
            }
        }
    }
    (recursive, all)
}

#[test]
fn every_recursive_rule_has_a_row() {
    let inv = inventory();
    assert_eq!(
        inv.limit, MAX_NESTING_DEPTH as usize,
        "the inventory's limit row"
    );
    let (recursive, all) = scan_parser_sources();
    let missing: Vec<&String> = recursive
        .iter()
        .filter(|name| !inv.rules.contains_key(name.as_str()))
        .collect();
    assert!(
        missing.is_empty(),
        "recursive parser functions with no row in tests/recursion-inventory.tsv \
         (add a construct to probe, or an exempt row saying why it adds no level): {missing:?}"
    );
    for (name, target) in &inv.rules {
        assert!(all.contains(*name), "stale rule row: no fn {name}");
        match target {
            RuleTarget::Construct(c) => assert!(
                inv.constructs.contains_key(c),
                "rule {name} names an unknown construct {c}"
            ),
            RuleTarget::Exempt(r) => assert!(
                inv.reasons.contains(r),
                "rule {name} names an unknown exemption reason {r}"
            ),
        }
    }
}

/// The deepest `n` the parser accepts under `options`' budget, by bisection;
/// `None` when the parser's own depth cap is reached first (the construct is
/// not budgeted). Only the budget's typed refusal ends the search: any other
/// failure inside the nest (a syntax error, the native depth cap) fails the
/// test loudly.
fn cap(name: &str, construct: &Construct, deepest: usize, options: ParseOptions) -> Option<usize> {
    let accepts = |n: usize| match parse_with_options(&construct.statement(n), options) {
        Ok(_) => true,
        Err(e) => {
            assert_budget_refusal(&e, &format!("{name} at depth {n}"));
            false
        }
    };
    if accepts(deepest) {
        return None;
    }
    let (mut lo, mut hi) = (1usize, deepest);
    while hi - lo > 1 {
        let mid = (lo + hi) / 2;
        if accepts(mid) {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    Some(lo)
}

#[test]
fn every_construct_parses_and_its_pinned_cap_holds() {
    run_with_big_stack(|| {
        let inv = inventory();
        // The parser's deepest accepted nest is one under its depth cap.
        let deepest = inv.limit - 1;
        for (name, construct) in &inv.constructs {
            parse_with_options(&construct.statement(3), ParseOptions::default())
                .unwrap_or_else(|e| panic!("{name}: the template is not valid syntax: {e:?}"));
            let measured = cap(name, construct, deepest, budgeted())
                .unwrap_or_else(|| panic!("{name}: no budget refusal below the depth cap"));
            assert_eq!(
                measured, construct.cap,
                "{name}: update its cap column and the wasm spec"
            );
            let refused = parse_with_options(&construct.statement(measured + 1), budgeted())
                .expect_err("one past the cap is refused");
            assert_budget_refusal(&refused, name);
        }
    });
}

/// The ESP-IDF budget against the device: every inventory construct has a
/// measurement row, and every construct that overflowed on the device is
/// admitted to at most half the depth it ran at (the margin ADR-0982 keeps
/// for wasm). A construct that never overflowed (the depth cap refused it
/// first, or 500 ran) needs no bound; an unmeasured one is refused at depth 2
/// by a later check or needs a fixture, and the parser budget refuses its
/// deep forms before those checks run.
#[test]
fn espidf_budget_keeps_every_construct_within_half_its_measured_depth() {
    run_with_big_stack(|| {
        let inv = inventory();
        let options = ParseOptions {
            stack_budget: Some(ESP_IDF_BUDGET_UNITS),
            ..ParseOptions::default()
        };
        let deepest = inv.limit - 1;
        let mut measured = BTreeSet::new();
        for line in ESP_IDF_MEASUREMENTS.lines().filter(|l| !l.starts_with('#')) {
            let cols: Vec<&str> = line.split('\t').collect();
            assert_eq!(cols.len(), 4, "measurement row shape: {line}");
            let name = cols[0];
            let construct = inv
                .constructs
                .get(name)
                .unwrap_or_else(|| panic!("a measurement row for no construct: {name}"));
            assert!(measured.insert(name), "a second measurement row: {name}");
            match cols[3] {
                "crash" => {
                    let ran: usize = cols[1].parse().expect("a numeric deepest_ok");
                    let admitted = cap(name, construct, deepest, options).unwrap_or_else(|| {
                        panic!(
                            "{name}: the ESP-IDF budget never refused a construct that \
                                 overflowed the device stack at depth {ran}"
                        )
                    });
                    assert!(
                        admitted * 2 <= ran,
                        "{name}: the ESP-IDF budget admits {admitted} levels, more than half \
                         of the {ran} the device ran"
                    );
                }
                "cap" | "reaches-cap" | "unmeasured" => {}
                other => panic!("{name}: unknown outcome {other:?}"),
            }
        }
        let missing: Vec<_> = inv
            .constructs
            .keys()
            .filter(|name| !measured.contains(*name))
            .collect();
        assert!(
            missing.is_empty(),
            "no ESP-IDF measurement for {missing:?}: measure it on the device"
        );
    });
}

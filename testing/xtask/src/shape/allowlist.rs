//! The committed shape allowlist (`testing/xtask/shape-allowlist.txt`): one
//! line per accepted exception, each carrying its reason, and the ratchet
//! that lets the list only shrink.
//!
//! Line grammar (`#` starts a comment line, blank lines are skipped):
//!
//! ```text
//! file-length <path> <max-lines> -- <reason>
//! double-path <file>::<module> -- <reason>
//! ```
//!
//! The reason is required and read by humans only; the model keeps what
//! the checks consult.

use std::collections::{BTreeMap, BTreeSet};

use crate::committed_list;

/// The parsed allowlist, one table per check.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Allowlist {
    /// `.rs` path (workspace-relative, `/`-separated) → the line count it
    /// may not grow past.
    pub(super) file_length: BTreeMap<String, usize>,
    /// `<file>::<module>` sites.
    pub(super) double_path: BTreeSet<String>,
}

/// The entry text before its ` -- <reason>`; the reason is required.
fn split_reason(rest: &str) -> Result<&str, String> {
    rest.split_once(" -- ")
        .map(|(head, _)| head.trim())
        .ok_or_else(|| "missing ` -- <reason>` (every entry carries its reason)".to_string())
}

impl Allowlist {
    pub(super) fn parse(text: &str, list_path: &str) -> Result<Self, String> {
        let mut list = Self::default();
        // `parse_entries` owns the line loop and the duplicate rule; each
        // line's identity is `<kind> <key>`.
        committed_list::parse_entries(text, list_path, |line| list.add(line))?;
        Ok(list)
    }

    /// Record one entry and return its identity.
    fn add(&mut self, line: &str) -> Result<String, String> {
        let (kind, rest) = line
            .split_once(' ')
            .ok_or("expected `<kind> <key> ... -- <reason>`")?;
        let head = split_reason(rest)?;
        match kind {
            "file-length" => {
                let (path, max) = head
                    .split_once(' ')
                    .ok_or("expected `file-length <path> <max-lines> -- <reason>`")?;
                let max_lines = max
                    .trim()
                    .parse()
                    .map_err(|_| format!("'{}' is not a line count", max.trim()))?;
                self.file_length.insert(path.to_string(), max_lines);
                Ok(format!("{kind} {path}"))
            }
            "double-path" => {
                if !head.contains("::") {
                    return Err(format!("'{head}' is not `<file>::<module>`"));
                }
                self.double_path.insert(head.to_string());
                Ok(format!("{kind} {head}"))
            }
            other => Err(format!("unknown entry kind '{other}'")),
        }
    }
}

/// The ratchet: what `now` carries that `base` (the merge base's list)
/// did not. A new entry, or a recorded line count raised past the base's,
/// is an exception added; the list only shrinks, so each is a violation.
pub(super) fn ratchet(base: &Allowlist, now: &Allowlist) -> Vec<String> {
    let mut out = crate::ratchet::raised(
        &base.file_length,
        &now.file_length,
        |path| {
            format!(
                "{path}: file-length entry added; the allowlist only shrinks (split the file instead)"
            )
        },
        |path, old, max| {
            format!("{path}: recorded max raised {old} -> {max}; the allowlist only shrinks")
        },
    );
    for site in now.double_path.difference(&base.double_path) {
        out.push(format!(
            "{site}: double-path entry added; the allowlist only shrinks (drop the re-export or the `pub mod`)"
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &str = "\
# comment
file-length a/b.rs 1200 -- generated table
double-path a/lib.rs::x -- legacy facade
";

    #[test]
    fn parses_both_kinds() {
        let list = Allowlist::parse(LIST, "l").unwrap();
        assert_eq!(list.file_length["a/b.rs"], 1200);
        assert!(list.double_path.contains("a/lib.rs::x"));
    }

    #[test]
    fn rejects_missing_reason_unknown_kind_and_duplicates() {
        for bad in [
            "file-length a.rs 1200",
            "file-length a.rs many -- nan",
            "bogus a.rs -- r",
            "double-path nomodule -- r",
            "file-length a.rs 1200 -- r\nfile-length a.rs 1100 -- r",
            "double-path a.rs::x -- r\ndouble-path a.rs::x -- r",
        ] {
            assert!(Allowlist::parse(bad, "l").is_err(), "accepted: {bad}");
        }
    }

    #[test]
    fn ratchet_flags_added_and_raised_entries_only() {
        let base = Allowlist::parse(LIST, "l").unwrap();
        assert!(ratchet(&base, &base).is_empty());

        let mut shrunk = base.clone();
        shrunk.file_length.insert("a/b.rs".into(), 1100);
        shrunk.double_path.clear();
        assert!(ratchet(&base, &shrunk).is_empty());

        let mut grown = base.clone();
        grown.file_length.insert("a/b.rs".into(), 1300);
        grown.file_length.insert("c.rs".into(), 1001);
        grown.double_path.insert("d.rs::y".into());
        let found = ratchet(&base, &grown);
        assert_eq!(found.len(), 3, "{found:?}");
    }
}

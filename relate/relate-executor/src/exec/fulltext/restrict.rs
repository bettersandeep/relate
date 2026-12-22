//! The identity-allowlist restriction of a fulltext scan: when the prepared
//! gate carries an identity set smaller than the corpus (an inner
//! `id(n) IN $ids`, `n IN $nodes`, or the id of a pre-bound entity), the
//! scan probes those documents' postings instead of enumerating every
//! posting of every query term — the BM25 twin of the vector scan's
//! `id_allowlist` probe.
//!
//! The restriction is applied per source stream, never to the scoring: a
//! restricted stream yields exactly the `(document, addend)` entries of the
//! unrestricted stream whose document is allowed, in the same order, so a
//! document's per-leaf sums, boolean admission and score are computed from
//! the same addends in the same order as the full scan's — bit for bit.
//! Nothing a score depends on is read from the candidate set: `N`, `df`,
//! `avgdl` and a document's field length are the corpus's.

use crate::exec::search_filters::{id_allowlist, PreparedSearchFilter};
use crate::fulltext_corpus::Corpus;
use relate_core::Value;
use relate_ir::{SearchClause, SearchKind, SearchSpec};

/// The ascending corpus document indexes of the allowlist's members, `None`
/// when the scan should enumerate: no identity filter, ids not strictly
/// ascending in document order, or an allowlist not smaller
/// than the corpus (the enumeration is the cheaper pass). Members the corpus
/// does not carry — another label's nodes, deleted or never-existing ids —
/// contribute no document, exactly as the per-candidate gate would never
/// see them. The gate still evaluates every filter on each admitted
/// document, so the restriction can only narrow.
pub(super) fn allowed_docs(
    corpus: &Corpus,
    filters: &[PreparedSearchFilter<'_>],
) -> Option<Vec<u32>> {
    if !corpus.can_probe_ids() {
        return None;
    }
    let allowed = id_allowlist(filters).filter(|ids| ids.len() < corpus.docs.len())?;
    let mut docs: Vec<u32> = allowed
        .iter()
        .filter_map(|&id| corpus.doc_index(id))
        .collect();
    docs.sort_unstable();
    Some(docs)
}

/// The id a standalone fulltext source is restricted to when the input row
/// already binds the SEARCH variable to `bound`: the one scan whose
/// candidate set a pre-bound entity fixes before any fetch (BM25 statistics
/// are the corpus's, never the candidate set's, so the entity's score does
/// not depend on which other entities a window holds). A COMBINE input is
/// never restricted — its unfiltered rank feeds the fused score — and a
/// vector source keeps its widening: the approximate companion's ranking is
/// a property of the window it serves. A relationship id restricts the gate
/// (and stops the widening) the same way; both kinds probe postings when
/// their corpus supports it ([`allowed_docs`]).
pub(crate) fn pre_bound_id(search: &SearchClause, bound: &Value) -> Option<i64> {
    let SearchSpec::Index(index) = &search.spec else {
        return None;
    };
    if index.kind != SearchKind::Fulltext {
        return None;
    }
    match bound {
        Value::Node(node) => Some(node.id),
        Value::Relationship(rel) => Some(rel.id),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relationship_allowlist_falls_back_without_strict_id_order() {
        let filters = [PreparedSearchFilter::Ids { ids: [7].into() }];
        for ids in [vec![7, 1, 9], vec![1, 7, 7]] {
            let corpus = Corpus::new(ids, Vec::new());
            assert_eq!(allowed_docs(&corpus, &filters), None);
        }
    }
}

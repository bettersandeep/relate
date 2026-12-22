//! The shared fulltext inverted-corpus data model (ADR-0778, ADR-0781): the
//! analyzer vocabulary enum, the graph-slot cache key, and the immutable
//! per-field posting structures (`Posting`, `FieldStats`, `CorpusField`,
//! `Corpus`). Placed at the crate root — the `vector_similarity` / `row`
//! precedent — so `graph` (which owns the cross-statement cache slots) and
//! `exec::fulltext` (which builds, scans, and scores corpora) both import
//! downward without `graph` ever depending on `exec`.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use relate_model::EntityKind;

use crate::redo::IndexDetailSpec;

/// The search-side analyzers this engine differentiates.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum Analyzer {
    Standard,
    /// `standard-folding`: the standard tokenizer plus ASCII folding.
    StandardFolding,
    English,
    /// `cjk`: overlapping bigrams over Han, Hiragana and Katakana runs.
    Cjk,
}

impl Analyzer {
    #[cfg(any(test, feature = "test-hooks"))]
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::StandardFolding => "standard-folding",
            Self::English => "english",
            Self::Cjk => "cjk",
        }
    }
}

/// The graph-level cache key for one fulltext corpus (ADR-0781): every fact
/// that determines a corpus's population, field order, and tokenization.
/// `properties` keeps definition order because BM25 field score sums add in
/// that order (ADR-0778).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct FulltextCorpusKey {
    pub(crate) entity: EntityKind,
    pub(crate) labels: Vec<String>,
    pub(crate) properties: Vec<String>,
    pub(crate) analyzer: Analyzer,
}

impl FulltextCorpusKey {
    pub(crate) fn from_detail(detail: &IndexDetailSpec, analyzer: Analyzer) -> Self {
        Self {
            entity: detail.entity_kind(),
            labels: detail.labels.clone(),
            properties: detail.properties.clone(),
            analyzer,
        }
    }
}

/// One posting: the document — its index into `Corpus::docs` — beside the
/// exclusive end offset `pos_end` of its occurrences inside the owning
/// [`TermPostings::positions`] slice (ADR-0805). Entries sit per
/// `(field, term)`, ascending by document. Keeping `Posting` at 8 bytes
/// leaves single-term, fuzzy, and wildcard scans touching `postings` alone
/// (`tf = pos_end - prev_pos_end`) while phrase scans read `positions` only
/// for surviving documents.
#[cfg_attr(test, derive(PartialEq, Eq))]
#[derive(Debug)]
pub(crate) struct Posting {
    pub(crate) doc: u32,
    pos_end: u32,
}

/// One term's inverted list inside a field (ADR-0805): the ascending
/// per-document [`Posting`] headers beside one packed flat array of
/// token positions (`positions`), where posting `i` owns
/// `positions[prev_pos_end..postings[i].pos_end]`.
#[cfg_attr(test, derive(PartialEq, Eq))]
#[derive(Debug, Default)]
pub(crate) struct TermPostings {
    postings: Vec<Posting>,
    positions: Vec<u32>,
}

/// The named iterator behind [`TermPostings::doc_tf_iter`]: nameable so a
/// scan can hold it in a struct or enum without boxing.
pub(crate) struct DocTfIter<'a> {
    postings: std::slice::Iter<'a, Posting>,
    prev_end: u32,
}

impl Iterator for DocTfIter<'_> {
    type Item = (u32, u32);

    fn next(&mut self) -> Option<(u32, u32)> {
        let posting = self.postings.next()?;
        let tf = posting.pos_end - self.prev_end;
        self.prev_end = posting.pos_end;
        Some((posting.doc, tf))
    }
}

/// The index of the first posting with `posting.doc >= doc` in an ascending
/// posting slice — the one seek both [`TermPostings::seek`] and
/// [`DocTfIter::seek_ge`] drive.
fn first_at_or_after(postings: &[Posting], doc: u32) -> usize {
    postings.partition_point(|posting| posting.doc < doc)
}

impl<'a> DocTfIter<'a> {
    /// A stream with no entries: the stale list of a term the field never held.
    pub(crate) fn empty() -> Self {
        Self {
            postings: [].iter(),
            prev_end: 0,
        }
    }

    /// Skip every remaining posting whose document is below `doc`, so the
    /// next entry is the first at or past it (a binary search over the
    /// remaining headers, the `tf` of the entries after the skip unchanged:
    /// it reads the offsets of the postings just before them).
    pub(crate) fn seek_ge(&mut self, doc: u32) {
        let rest = self.postings.as_slice();
        let skipped = first_at_or_after(rest, doc);
        if let Some(last) = skipped.checked_sub(1) {
            self.prev_end = rest[last].pos_end;
            self.postings = rest[skipped..].iter();
        }
    }
}

impl TermPostings {
    /// Read-only view of the ascending per-document posting headers.
    pub(crate) fn postings(&self) -> &[Posting] {
        &self.postings
    }

    /// Document frequency: one posting per carrying document.
    pub(crate) fn df(&self) -> usize {
        self.postings.len()
    }

    /// Advance `cursor` monotonically to the first posting with
    /// `posting.doc >= doc`, returning its document id or `None` when
    /// exhausted.
    pub(crate) fn seek(&self, cursor: &mut usize, doc: u32) -> Option<u32> {
        let cur = *cursor;
        let next = cur + first_at_or_after(&self.postings[cur..], doc);
        *cursor = next;
        self.postings.get(next).map(|p| p.doc)
    }

    /// The strictly ascending token positions of the `index`-th carrying
    /// document.
    pub(crate) fn positions_at(&self, index: usize) -> &[u32] {
        let start = if index == 0 {
            0
        } else {
            self.postings[index - 1].pos_end as usize
        };
        let end = self.postings[index].pos_end as usize;
        &self.positions[start..end]
    }

    /// `(doc, tf)` for every carrying document, ascending by `doc`, without
    /// touching `positions`.
    pub(crate) fn doc_tf_iter(&self) -> DocTfIter<'_> {
        DocTfIter {
            postings: self.postings.iter(),
            prev_end: 0,
        }
    }

    /// Append one document's strictly ascending positions for this term.
    pub(crate) fn push_doc(&mut self, doc: u32, positions: impl IntoIterator<Item = u32>) {
        debug_assert!(
            self.postings.last().is_none_or(|p| p.doc < doc),
            "postings must be appended in strictly ascending unique doc order (got {doc})"
        );
        let before = self.positions.len();
        self.positions.extend(positions);
        relate_core::invariant!(
            self.positions.len() > before,
            "a posting must carry at least one position"
        );
        let pos_end = u32::try_from(self.positions.len())
            .expect("a fulltext term holds at most u32::MAX occurrences in a field");
        self.postings.push(Posting { doc, pos_end });
    }

    /// Append another list built over later documents (parallel build
    /// merge): the postings stay ascending because the caller merges
    /// doc-ordered chunks in order; `pos_end` rebases by the positions
    /// already held.
    pub(crate) fn append(&mut self, other: &TermPostings) {
        // The same invariant `push_doc` guards, over the merged total: a
        // term holds at most u32::MAX occurrences in a field.
        let total = self
            .positions
            .len()
            .checked_add(other.positions.len())
            .expect("positions length overflow");
        u32::try_from(total)
            .expect("a fulltext term holds at most u32::MAX occurrences in a field");
        let offset = u32::try_from(self.positions.len())
            .expect("a fulltext term holds at most u32::MAX occurrences in a field");
        self.postings.extend(other.postings.iter().map(|p| Posting {
            doc: p.doc,
            pos_end: p.pos_end + offset,
        }));
        self.positions.extend_from_slice(&other.positions);
    }

    /// Retained allocation of the posting headers and flat position array.
    pub(crate) fn heap_bytes(&self) -> usize {
        self.postings.capacity() * std::mem::size_of::<Posting>()
            + self.positions.capacity() * std::mem::size_of::<u32>()
    }
}

/// Per-field corpus statistics beside the field's postings: how many
/// indexed entities carry the field, the field's total token count (for
/// `avgdl`), the term → positional postings, and each document's field
/// length (BM25 `dl`), parallel to `Corpus::docs` and set exactly where
/// the document carries tokens in the field. A term's document
/// frequency is its posting list's length — one entry per carrying
/// document — so the `df` table the forward corpus kept is subsumed
/// here, not duplicated.
#[cfg_attr(test, derive(PartialEq, Eq))]
#[derive(Debug, Default)]
pub(crate) struct FieldStats {
    pub(crate) docs: usize,
    pub(crate) total_len: usize,
    pub(crate) postings: HashMap<String, TermPostings>,
    pub(crate) lengths: Vec<u32>,
    /// Ascending `(document, position)` start of every non-first,
    /// non-empty list element (ADR-0805): what keeps an exact phrase
    /// inside one element when dropped stop words leave a gap as wide as
    /// the inter-element one.
    pub(crate) element_starts: Vec<(u32, u32)>,
}

impl FieldStats {
    /// Document count `N` as `f64` for BM25 IDF.
    pub(crate) fn n(&self) -> f64 {
        self.docs as f64
    }

    /// Average field length (`total_len / docs`) for BM25 normalization.
    /// Callers must hold a non-empty field (`self.docs > 0`), which holds for
    /// every field with at least one matched posting.
    pub(crate) fn avgdl(&self) -> f64 {
        self.total_len as f64 / self.n()
    }

    /// Document `doc`'s field length `dl` as `f64` for BM25 normalization.
    pub(crate) fn doc_len(&self, doc: u32) -> f64 {
        f64::from(self.lengths[doc as usize])
    }

    /// Whether an element starts in `doc` after position `start` and at or
    /// before `end`, i.e. whether a phrase spanning `start..=end` bridges
    /// two list elements.
    pub(crate) fn crosses_element_boundary(&self, doc: u32, start: u32, end: u32) -> bool {
        let next = self
            .element_starts
            .partition_point(|&key| key <= (doc, start));
        self.element_starts
            .get(next)
            .is_some_and(|&key| key <= (doc, end))
    }

    /// Merge another build's chunk statistics into this one (ADR-0832's
    /// in-order chunk merge): counts sum, lengths concatenate, postings
    /// append in document order (`TermPostings::append` rebases
    /// `pos_end`).
    pub(crate) fn merge(&mut self, other: FieldStats) {
        self.docs += other.docs;
        self.total_len += other.total_len;
        self.lengths.extend_from_slice(&other.lengths);
        self.element_starts.extend(other.element_starts);
        for (term, term_postings) in other.postings {
            self.postings
                .entry(term)
                .or_default()
                .append(&term_postings);
        }
    }

    /// The statistics' retained allocation: the postings map's slot
    /// array beside each term's text, each list's posting headers and
    /// packed positions, and the length column's slots.
    pub(crate) fn heap_bytes(&self) -> usize {
        let mut bytes = self.lengths.capacity() * std::mem::size_of::<u32>();
        bytes += self.element_starts.capacity() * std::mem::size_of::<(u32, u32)>();
        bytes += self.postings.capacity()
            * (std::mem::size_of::<String>() + std::mem::size_of::<TermPostings>());
        for (term, term_postings) in &self.postings {
            bytes += term.len() + term_postings.heap_bytes();
        }
        bytes
    }
}

/// One indexed field: its property name with its postings and
/// statistics — one row per index definition entry, the scan's field
/// order and its facts in a single table.
#[cfg_attr(test, derive(PartialEq, Eq))]
#[derive(Debug)]
pub(crate) struct CorpusField {
    pub(crate) property: Arc<str>,
    pub(crate) stats: FieldStats,
    /// The field's terms in byte order, built on the first prefix lookup
    /// ([`Self::prefix_postings`]) and kept for the corpus's lifetime: a
    /// corpus nobody prefix-searches never builds it, and an exact term
    /// never reads it (the hash map stays the primary dictionary).
    prefix_directory: OnceLock<Box<[Box<str>]>>,
}

impl CorpusField {
    pub(crate) fn new(property: Arc<str>, stats: FieldStats) -> Self {
        Self {
            property,
            stats,
            prefix_directory: OnceLock::new(),
        }
    }

    /// What the prefix directory retains: the terms' boxed slots beside
    /// their text. The same figure before and after the build (it is a
    /// function of the dictionary, which is immutable), so [`Corpus::heap_bytes`]
    /// charges it with the corpus up front — a lazily initialised
    /// directory therefore never holds bytes the corpus's charge missed.
    pub(crate) fn directory_bytes(&self) -> usize {
        self.stats
            .postings
            .keys()
            .map(|term| std::mem::size_of::<Box<str>>() + term.len())
            .sum()
    }

    /// Whether the directory is already built.
    pub(crate) fn directory_built(&self) -> bool {
        self.prefix_directory.get().is_some()
    }

    /// What the built directory actually retains (its slots and their
    /// text), `None` before the build — the measured counterpart of
    /// [`Self::directory_bytes`].
    #[cfg(test)]
    pub(crate) fn built_directory_bytes(&self) -> Option<usize> {
        self.prefix_directory
            .get()
            .map(|d| std::mem::size_of_val(&**d) + d.iter().map(|t| t.len()).sum::<usize>())
    }

    /// The posting lists of every term that starts with `prefix`, in byte
    /// order of the terms: a binary search to the first candidate, then
    /// the run of terms sharing the prefix, so the work is the matches
    /// plus one search, not the vocabulary. The first call builds the
    /// directory.
    pub(crate) fn prefix_postings<'a, 'p>(
        &'a self,
        prefix: &'p str,
    ) -> impl Iterator<Item = &'a TermPostings> + 'p
    where
        'a: 'p,
    {
        let directory = self.prefix_directory.get_or_init(|| {
            let mut terms: Box<[Box<str>]> = self
                .stats
                .postings
                .keys()
                .map(|t| Box::from(&**t))
                .collect();
            terms.sort_unstable();
            terms
        });
        let start = directory.partition_point(|term| &**term < prefix);
        directory[start..]
            .iter()
            .take_while(move |term| term.starts_with(prefix))
            .map(|term| &self.stats.postings[&**term])
    }
}

/// One index's documents — the population's entity ids, indexed by the
/// posting document index — and its fields: each field its property name
/// with its inverted postings and BM25 statistics, one table in
/// definition order. Immutable once built so graph-level cache slots share
/// it lock-free across statements via `Arc` (ADR-0781). No per-document
/// state is retained: the inner-WHERE gate reads a surviving document's
/// record lazily at the gate.
#[cfg_attr(test, derive(PartialEq, Eq))]
#[derive(Debug)]
pub(crate) struct Corpus {
    ids_strictly_ascending: bool,
    pub(crate) docs: Vec<i64>,
    /// The index's fields in definition order — the field order every
    /// scan and its score sums read, so the posting-driven scores add
    /// their fields in the same order the per-document walk did.
    pub(crate) fields: Vec<CorpusField>,
}

impl Corpus {
    pub(crate) fn new(docs: Vec<i64>, fields: Vec<CorpusField>) -> Self {
        // Relationship enumeration need not be ordered. Check once per
        // immutable corpus, without changing any posting's document index.
        let ids_strictly_ascending = docs.is_sorted_by(|a, b| a < b);
        Self {
            docs,
            fields,
            ids_strictly_ascending,
        }
    }

    pub(crate) fn can_probe_ids(&self) -> bool {
        self.ids_strictly_ascending
    }

    /// The posting document index of the entity `id`, `None` when the corpus
    /// does not carry it. The boundary between the corpus's `i64` entity ids
    /// and the `u32` document index its postings use — owned here, behind the
    /// build's one `u32` document-count guarantee. Requires ascending unique ids
    /// (guaranteed for nodes; see [`Self::can_probe_ids`] for relationships).
    pub(crate) fn doc_index(&self, id: i64) -> Option<u32> {
        debug_assert!(self.can_probe_ids());
        let at = self.docs.binary_search(&id).ok()?;
        Some(u32::try_from(at).expect("a corpus document index is a u32"))
    }

    /// The corpus's retained allocation — each level of the layout
    /// estimates its own beside its declaration, and this sum adds only
    /// the facts the corpus alone owns: the documents' slot array, the
    /// fields' slot array, each field's property-name payload once, and
    /// each field's statistics. Used by the per-statement `CorpusMemo`
    /// fallback's byte meter (ADR-0463, ADR-0657).
    pub(crate) fn heap_bytes(&self) -> usize {
        let mut bytes = self.docs.capacity() * std::mem::size_of::<i64>();
        bytes += self.fields.capacity() * std::mem::size_of::<CorpusField>();
        for field in &self.fields {
            // The prefix directory is counted whether or not it is built:
            // it is lazy, so the charge covers its eventual build instead
            // of missing bytes allocated after the corpus was charged.
            bytes += field.property.len() + field.stats.heap_bytes() + field.directory_bytes();
        }
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[should_panic(expected = "a posting must carry at least one position")]
    fn a_posting_without_a_position_panics() {
        TermPostings::default().push_doc(0, std::iter::empty());
    }

    fn stats(element_starts: &[(u32, u32)]) -> FieldStats {
        FieldStats {
            element_starts: element_starts.to_vec(),
            ..FieldStats::default()
        }
    }

    /// A span crosses exactly when an element of the same document starts
    /// after its first position and at or before its last.
    #[test]
    fn a_span_crosses_a_boundary_only_inside_its_own_document() {
        let stat = stats(&[(0, 101), (0, 250), (2, 101)]);
        // Before, at and after the boundary of document 0.
        assert!(!stat.crosses_element_boundary(0, 0, 100));
        assert!(stat.crosses_element_boundary(0, 0, 101));
        assert!(stat.crosses_element_boundary(0, 100, 102));
        // Starting on the boundary is inside the later element.
        assert!(!stat.crosses_element_boundary(0, 101, 200));
        assert!(stat.crosses_element_boundary(0, 101, 250));
        assert!(stat.crosses_element_boundary(0, 0, 1000));
        assert!(!stat.crosses_element_boundary(0, 250, 1000));
        // A document without boundaries never crosses, whatever its
        // neighbours hold.
        assert!(!stat.crosses_element_boundary(1, 0, u32::MAX));
        assert!(stat.crosses_element_boundary(2, 0, 101));
        assert!(!stat.crosses_element_boundary(3, 0, u32::MAX));
        assert!(!FieldStats::default().crosses_element_boundary(0, 0, u32::MAX));
    }

    /// Merging chunks keeps the boundaries in document order and counts
    /// them in the retained estimate.
    #[test]
    fn merge_appends_boundaries_and_the_estimate_counts_them() {
        let mut left = stats(&[(0, 101)]);
        left.merge(stats(&[(5, 101), (5, 202)]));
        assert_eq!(left.element_starts, [(0, 101), (5, 101), (5, 202)]);
        assert!(left.crosses_element_boundary(5, 150, 202));
        assert!(left.heap_bytes() >= 3 * std::mem::size_of::<(u32, u32)>());
    }
}

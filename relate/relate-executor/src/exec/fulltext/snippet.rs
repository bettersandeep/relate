//! Marked excerpts and match spans for one document (ADR-0955).
//!
//! The index keeps token ordinals, never character offsets, so a highlight
//! re-analyzes the node's stored property text at call time with the index
//! analyzer, keeping the tokens whose term the query named. The corpus is
//! read only to answer which terms the document carries in which field; no
//! index structure grows and nothing runs unless the procedure is called.

use std::collections::HashSet;
use std::sync::Arc;

use relate_core::{Error, Result};

use super::query::{Group, Leaf, Node, Occur, Target};
use crate::overlay::ExecGraph;

/// The tuning one call carries: fragment length and count, and the markers
/// wrapped around each highlighted run.
pub(crate) struct SnippetOptions {
    /// Characters per fragment.
    pub(crate) fragment_size: usize,
    pub(crate) max_fragments: usize,
    pub(crate) pre_tag: String,
    pub(crate) post_tag: String,
}

impl Default for SnippetOptions {
    fn default() -> Self {
        Self {
            fragment_size: 150,
            max_fragments: 3,
            pre_tag: "<mark>".to_owned(),
            post_tag: "</mark>".to_owned(),
        }
    }
}

/// One highlighted text of one document: an indexed property's string, or
/// one element of a string-list property.
pub(crate) struct FieldSnippet {
    pub(crate) field: Arc<str>,
    /// The fragments, HTML-escaped, with the highlighted runs wrapped in the
    /// markers; fragments are joined by one space and a cut edge is `…`.
    pub(crate) snippet: String,
    /// The highlighted byte ranges `[start, end)` of the stored text, of the
    /// fragments the snippet shows, ascending and disjoint.
    pub(crate) spans: Vec<(usize, usize)>,
}

/// The excerpt of one text: [`FieldSnippet`] without its field.
struct Excerpt {
    snippet: String,
    spans: Vec<(usize, usize)>,
}

impl FieldSnippet {
    /// The bytes the span lists hold once they are Cypher values — a
    /// two-integer list per span: what the procedure's result cells
    /// retain beyond the snippet text, charged before they are built.
    pub(crate) fn span_values_bytes(&self) -> u64 {
        let value = std::mem::size_of::<relate_core::Value>() as u64;
        let per_span = value.saturating_add(crate::memory::vec_heap_exact(2, value));
        (self.spans.len() as u64).saturating_mul(per_span)
    }
}

/// Bytes the per-text bookkeeping of one [`FieldSnippet`] holds beside its
/// text and spans.
const SNIPPET_RECORD_BYTES: u64 = std::mem::size_of::<FieldSnippet>() as u64;
/// Bytes one retained span holds.
const SPAN_BYTES: u64 = std::mem::size_of::<(usize, usize)>() as u64;
/// The most bytes one source character takes once HTML-escaped (`&quot;`
/// is 6 for one, `&amp;` and `&#39;` are 5): the charge's worst case.
const ESCAPED_CHAR_BYTES: u64 = 6;

/// The exact-term leaves of `group` a highlight can mark: each term beside
/// the `property:` it was qualified with. A prohibited clause names text the
/// document must not carry, so its terms mark nothing. Every other leaf
/// kind is refused, wherever it sits: a highlight never approximates a
/// phrase, a fuzzy term or a wildcard.
fn exact_leaves<'q>(
    group: &'q Group,
    negated: bool,
    out: &mut Vec<(Option<&'q str>, &'q str)>,
) -> Result<()> {
    for clause in &group.clauses {
        let negated = negated || clause.occur == Occur::MustNot;
        match &clause.node {
            Node::Group(sub) => exact_leaves(sub, negated, out)?,
            Node::Leaf(Leaf {
                property,
                target: Target::Term(term),
                ..
            }) => {
                if !negated {
                    out.push((property.as_deref(), term));
                }
            }
            Node::Leaf(_) => {
                return Err(Error::argument_error(
                    "db.index.fulltext.snippetNode highlights only exact terms: \
                     phrases, fuzzy terms and wildcards are not supported",
                ))
            }
        }
    }
    Ok(())
}

/// Highlight the terms of `query` in each indexed text of node `id`: one
/// [`FieldSnippet`] per matching text, in index property order. Empty when
/// the node is outside the index population or the query names no term the
/// node carries. An unsupported query shape is an argument error, raised
/// before the node is looked up.
pub(crate) fn snippet_node(
    memo: &super::CorpusMemo,
    graph: &ExecGraph<'_>,
    scan: &super::FulltextScan,
    query: &str,
    id: i64,
    options: &SnippetOptions,
) -> Result<Vec<FieldSnippet>> {
    let group = super::parse(query, scan.analyzers.query)?;
    let mut leaves = Vec::new();
    exact_leaves(&group, false, &mut leaves)?;
    if leaves.is_empty() {
        return Ok(Vec::new());
    }
    let corpus = memo.corpus(graph, &scan.detail, scan.analyzers.index)?;
    let Some(doc) = corpus.doc_index(id) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for field in &corpus.fields {
        // The terms the document carries in this field: one posting seek
        // each, and none read for a field the query does not address.
        let wanted: HashSet<&str> = leaves
            .iter()
            .filter(|(property, _)| property.is_none_or(|wanted| wanted == &*field.property))
            .filter(|(_, term)| {
                field
                    .stats
                    .postings
                    .get(*term)
                    .is_some_and(|postings| postings.seek(&mut 0, doc) == Some(doc))
            })
            .map(|(_, term)| *term)
            .collect();
        if wanted.is_empty() {
            continue;
        }
        // The node came from the index population, so a vanished node is the
        // crate's one enumerated-candidate invariant; an absent key is no text.
        let Some(value) = crate::exec::candidates::enumerated_node_prop(graph, id, &field.property)
        else {
            continue;
        };
        super::analyzer::for_each_text(&value, &mut |text| {
            let tokens = scan.analyzers.index.analyze_spanned(text)?;
            let marked = tokens
                .iter()
                .filter(|token| wanted.contains(token.term.as_str()))
                .map(|token| (token.start, token.end));
            let charge = |bytes| graph.check_expression_allocation(bytes);
            if let Some(Excerpt { snippet, spans }) = excerpt(text, marked, options, charge)? {
                graph.reserve_expression_vec(&mut out, 1, SNIPPET_RECORD_BYTES)?;
                out.push(FieldSnippet {
                    field: field.property.clone(),
                    snippet,
                    spans,
                });
            }
            Ok(())
        })?;
    }
    Ok(out)
}

/// The next run of `marked` (ascending starts), merged with every later
/// span that overlaps or touches it: overlapping bigrams and adjacent
/// ideographs mark one run.
fn next_run(
    marked: &mut std::iter::Peekable<impl Iterator<Item = (usize, usize)>>,
) -> Option<(usize, usize)> {
    let (start, mut end) = marked.next()?;
    while let Some(&(next_start, next_end)) = marked.peek() {
        if next_start > end {
            break;
        }
        end = end.max(next_end);
        marked.next();
    }
    Some((start, end))
}

/// `at` moved back by up to `chars` characters.
fn back(text: &str, at: usize, chars: usize) -> usize {
    text[..at]
        .char_indices()
        .rev()
        .take(chars)
        .last()
        .map_or(at, |(start, _)| start)
}

/// `at` moved forward by up to `chars` characters.
fn forward(text: &str, at: usize, chars: usize) -> usize {
    text[at..]
        .char_indices()
        .nth(chars)
        .map_or(text.len(), |(offset, _)| at + offset)
}

fn push_escaped(out: &mut String, text: &str) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
}

/// The excerpt of `text` around `marked` (ascending byte spans): up to
/// `max_fragments` fragments of at most `fragment_size` characters, each
/// opening a quarter of its length before the first run it holds and
/// holding every later run that starts inside it (a run crossing the
/// fragment's end is cut there). Fragments are disjoint and earliest-first,
/// so the work and the output stop at the last fragment. `None` when no
/// span is marked. Every retained size is passed to `charge` before it is
/// built (the expression allocation budget, ADR-0463).
fn excerpt(
    text: &str,
    marked: impl Iterator<Item = (usize, usize)>,
    options: &SnippetOptions,
    charge: impl Fn(u64) -> Result<()>,
) -> Result<Option<Excerpt>> {
    let mut marked = marked.peekable();
    let mut snippet = String::new();
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut previous_end = 0;
    let mut pending = next_run(&mut marked);
    for _ in 0..options.max_fragments {
        let Some(first) = pending else {
            break;
        };
        let start = back(text, first.0, options.fragment_size / 4).max(previous_end);
        let end = forward(text, start, options.fragment_size);
        let from = spans.len();
        let mut run = Some(first);
        while let Some((run_start, run_end)) = run.filter(|(run_start, _)| *run_start < end) {
            charge(crate::memory::vec_heap_exact(spans.len() + 1, SPAN_BYTES))?;
            spans.push((run_start, run_end.min(end)));
            run = next_run(&mut marked);
        }
        pending = run;
        let marks = (spans.len() - from) as u64;
        let tags = (options.pre_tag.len() + options.post_tag.len()) as u64;
        charge(
            (snippet.len() as u64)
                .saturating_add(((end - start) as u64).saturating_mul(ESCAPED_CHAR_BYTES))
                .saturating_add(marks.saturating_mul(tags))
                .saturating_add(2 * '…'.len_utf8() as u64 + 1),
        )?;
        if !snippet.is_empty() {
            snippet.push(' ');
        }
        // `start` never precedes `previous_end`: adjacent fragments read on.
        if start > previous_end {
            snippet.push('…');
        }
        let mut at = start;
        for &(run_start, run_end) in &spans[from..] {
            push_escaped(&mut snippet, &text[at..run_start]);
            snippet.push_str(&options.pre_tag);
            push_escaped(&mut snippet, &text[run_start..run_end]);
            snippet.push_str(&options.post_tag);
            at = run_end;
        }
        push_escaped(&mut snippet, &text[at..end]);
        if end < text.len() {
            snippet.push('…');
        }
        previous_end = end;
    }
    Ok((!spans.is_empty()).then_some(Excerpt { snippet, spans }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(
        text: &str,
        marked: &[(usize, usize)],
        options: &SnippetOptions,
    ) -> Option<(String, Vec<(usize, usize)>)> {
        excerpt(text, marked.iter().copied(), options, |_| Ok(()))
            .unwrap()
            .map(|Excerpt { snippet, spans }| (snippet, spans))
    }

    fn at(text: &str, needle: &str) -> (usize, usize) {
        let start = text.find(needle).unwrap();
        (start, start + needle.len())
    }

    fn sized(fragment_size: usize, max_fragments: usize) -> SnippetOptions {
        SnippetOptions {
            fragment_size,
            max_fragments,
            ..SnippetOptions::default()
        }
    }

    #[test]
    fn a_short_text_is_one_marked_fragment() {
        let text = "the quick brown fox";
        let (snippet, spans) = run(text, &[at(text, "quick")], &SnippetOptions::default()).unwrap();
        assert_eq!(snippet, "the <mark>quick</mark> brown fox");
        assert_eq!(spans, [(4, 9)]);
    }

    #[test]
    fn no_marked_span_is_no_excerpt() {
        assert!(run("text", &[], &SnippetOptions::default()).is_none());
    }

    #[test]
    fn text_is_escaped_and_markers_are_not() {
        let text = "a <b> & \"q\" fox";
        let options = SnippetOptions {
            pre_tag: "<em class=\"x\">".to_owned(),
            post_tag: "</em>".to_owned(),
            ..SnippetOptions::default()
        };
        let (snippet, _) = run(text, &[at(text, "fox")], &options).unwrap();
        assert_eq!(
            snippet,
            "a &lt;b&gt; &amp; &quot;q&quot; <em class=\"x\">fox</em>"
        );
        let (snippet, _) = run(text, &[at(text, "<b>")], &options).unwrap();
        assert!(snippet.starts_with("a <em class=\"x\">&lt;b&gt;</em> &amp;"));
    }

    #[test]
    fn every_html_special_is_escaped() {
        let text = "a&b<c>d\"e'f hit";
        let (snippet, _) = run(text, &[at(text, "hit")], &SnippetOptions::default()).unwrap();
        assert_eq!(snippet, "a&amp;b&lt;c&gt;d&quot;e&#39;f <mark>hit</mark>");
    }

    #[test]
    fn empty_markers_are_allowed() {
        let text = "one two";
        let options = SnippetOptions {
            pre_tag: String::new(),
            post_tag: String::new(),
            ..SnippetOptions::default()
        };
        assert_eq!(
            run(text, &[at(text, "two")], &options).unwrap().0,
            "one two"
        );
    }

    #[test]
    fn fragments_are_earliest_first_disjoint_and_counted() {
        let text = format!(
            "hit {} hit {} hit {} hit",
            "x".repeat(60),
            "y".repeat(60),
            "z".repeat(60)
        );
        let marked: Vec<_> = text
            .match_indices("hit")
            .map(|(i, h)| (i, i + h.len()))
            .collect();
        assert_eq!(marked.len(), 4);
        let (snippet, spans) = run(&text, &marked, &sized(20, 2)).unwrap();
        // Two fragments of at most 20 chars, the earliest matches.
        assert_eq!(spans, [marked[0], marked[1]]);
        assert_eq!(snippet.matches("<mark>hit</mark>").count(), 2);
        let (_, all) = run(&text, &marked, &sized(20, 99)).unwrap();
        assert_eq!(all, marked);
    }

    #[test]
    fn matches_in_one_fragment_share_it_and_a_straddling_run_is_cut() {
        let text = "alpha beta gamma delta epsilon";
        let marked = [at(text, "alpha"), at(text, "gamma"), at(text, "epsilon")];
        let (snippet, spans) = run(text, &marked, &sized(14, 1)).unwrap();
        assert_eq!(spans, [(0, 5), (11, 14)]);
        assert_eq!(snippet, "<mark>alpha</mark> beta <mark>gam</mark>…");
    }

    #[test]
    fn overlapping_and_touching_spans_are_one_run() {
        let text = "数据库系统";
        // Bigram spans overlap: 数据, 据库, 库系.
        let marked = [(0, 6), (3, 9), (6, 12)];
        let (snippet, spans) = run(text, &marked, &SnippetOptions::default()).unwrap();
        assert_eq!(spans, [(0, 12)]);
        assert_eq!(snippet, "<mark>数据库系</mark>统");
    }

    #[test]
    fn fragments_cut_on_char_boundaries_and_show_the_cut() {
        let text = format!("{}é中hit{}", "é".repeat(30), "中".repeat(30));
        let marked = [at(&text, "hit")];
        for size in 1..40 {
            let (snippet, spans) = run(&text, &marked, &sized(size, 3)).unwrap();
            let shown = &text[spans[0].0..spans[0].1];
            // A fragment shorter than the match cuts it at the fragment end.
            assert!(
                "hit".starts_with(shown) && (shown == "hit" || size < 3),
                "{size}"
            );
            assert!(snippet.starts_with('…'), "{size}: {snippet}");
        }
    }

    #[test]
    fn a_leading_context_of_a_quarter_fragment_opens_the_window() {
        let text = format!("{}hit{}", "a".repeat(100), "b".repeat(100));
        let (snippet, _) = run(&text, &[at(&text, "hit")], &sized(40, 1)).unwrap();
        let expected = format!("…{}<mark>hit</mark>{}…", "a".repeat(10), "b".repeat(27));
        assert_eq!(snippet, expected);
    }

    #[test]
    fn output_is_bounded_by_the_options_not_the_text() {
        let outputs: Vec<_> = [500, 50_000]
            .into_iter()
            .map(|words| {
                let long = "hit ".repeat(words);
                let marked: Vec<_> = long
                    .match_indices("hit")
                    .map(|(i, h)| (i, i + h.len()))
                    .collect();
                run(&long, &marked, &sized(30, 2)).unwrap()
            })
            .collect();
        // Output size is a function of the options alone.
        assert_eq!(outputs[0], outputs[1]);
        assert!(outputs[0].1.len() <= 2 * 30);
    }

    #[test]
    fn the_charge_refuses_before_the_output_is_built() {
        let text = "hit ".repeat(2_000);
        let marked: Vec<_> = text
            .match_indices("hit")
            .map(|(i, h)| (i, i + h.len()))
            .collect();
        let refuse = |bytes: u64| {
            if bytes > 4096 {
                Err(Error::capacity_expression(bytes, 4096))
            } else {
                Ok(())
            }
        };
        let options = sized(1_000_000, 1);
        let refused = excerpt(&text, marked.iter().copied(), &options, refuse);
        assert!(matches!(refused, Err(Error::Capacity { .. })));
        assert!(excerpt(&text, marked.iter().copied(), &sized(30, 1), refuse).is_ok());
    }
}

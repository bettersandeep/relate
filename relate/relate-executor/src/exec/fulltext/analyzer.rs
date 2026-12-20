//! The fulltext analyzers: the behaviours the engine differentiates and the
//! index/query pair one scan crosses. The one name table lives in
//! [`catalog`].

use relate_core::{Error, Value};

use super::fold::fold;
use super::stemmer::porter_stem;

/// EnglishAnalyzer's default stop set (Lucene `DefaultEnglishStopWordSet`)
/// — live-verified: `FOR 'the' WITH ANALYZER 'english'` matches nothing
/// while the standard analyzer matches every plot containing `the`.
const ENGLISH_STOP_WORDS: [&str; 33] = [
    "a", "an", "and", "are", "as", "at", "be", "but", "by", "for", "if", "in", "into", "is", "it",
    "no", "not", "of", "on", "or", "such", "that", "the", "their", "then", "there", "these",
    "they", "this", "to", "was", "will", "with",
];

pub(crate) use crate::fulltext_corpus::Analyzer;

mod catalog;

pub(crate) use catalog::analyzer_catalog;

/// The kind of one tokenizer segment — the runs [`tokenize`] and
/// [`cjk_bigrams`] classify a text into.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// A run of ordinary word characters (alphanumerics and `_`).
    Word,
    /// A run of Katakana characters.
    Katakana,
    /// A run of Han ideographs and Hiragana characters — the scripts written
    /// without spaces between words.
    Ideographic,
}

impl Kind {
    /// The run kind `c` continues, or `None` where `c` is a separator.
    fn of(c: char) -> Option<Self> {
        if is_han(c) || is_hiragana(c) {
            Some(Self::Ideographic)
        } else if is_katakana(c) {
            Some(Self::Katakana)
        } else if c.is_alphanumeric() || c == '_' {
            Some(Self::Word)
        } else {
            None
        }
    }
}

/// A Han ideograph: the blocks the reference tokenizer emits one character
/// at a time, since Han text is written without spaces between words.
fn is_han(c: char) -> bool {
    matches!(
        c as u32,
        0x3400..=0x4DBF        // Extension A
        | 0x4E00..=0x9FFF      // Unified Ideographs
        | 0xF900..=0xFAFF      // Compatibility Ideographs
        | 0x20000..=0x2A6DF    // Extension B
        | 0x2A700..=0x2EBEF    // Extensions C–F
        | 0x2EBF0..=0x2EE5F    // Extension I
        | 0x2F800..=0x2FA1F    // Compatibility Ideographs Supplement
        | 0x30000..=0x3134F    // Extension G
        | 0x31350..=0x323AF    // Extension H
    )
}

/// Hiragana: one token per character, like Han.
fn is_hiragana(c: char) -> bool {
    matches!(c as u32, 0x3041..=0x3096 | 0x309D..=0x309F)
}

/// Katakana: a run of these stays one token (UAX #29's Katakana rule). The
/// range includes the prolonged sound mark (U+30FC) and the iteration
/// marks, so `データベース` stays one run.
fn is_katakana(c: char) -> bool {
    matches!(
        c as u32,
        0x30A1..=0x30FA | 0x30FC..=0x30FF | 0x31F0..=0x31FF | 0x32D0..=0x32FE
    )
}

/// A combining kana sound mark (U+3099 voiced, U+309A semi-voiced): it stays
/// with the kana before it, so decomposed `か` + U+3099 reads as `が`.
fn is_kana_mark(c: char) -> bool {
    matches!(c as u32, 0x3099 | 0x309A)
}

/// Whether `c` attaches to the open run instead of ending it: the one
/// decomposed-kana rule, a combining sound mark after an Ideographic or
/// Katakana run. [`cluster_spans`] asks this same predicate for the characters
/// inside such a run.
fn attaches_to_run(c: char, open: Option<Kind>) -> bool {
    is_kana_mark(c) && matches!(open, Some(Kind::Ideographic | Kind::Katakana))
}

/// The characters of an `kind` run (Ideographic or Katakana), each with any
/// trailing combining kana sound marks attached. A run is never empty and
/// never starts with a sound mark (see [`attaches_to_run`]). Answered as
/// `(start, end)` byte ranges of `run`.
fn cluster_spans(run: &str, kind: Kind) -> Vec<(usize, usize)> {
    let mut chars = run.char_indices();
    chars.next().expect("a run is never empty");
    let mut out = Vec::new();
    let mut start = 0;
    for (at, c) in chars {
        if !attaches_to_run(c, Some(kind)) {
            out.push((start, at));
            start = at;
        }
    }
    out.push((start, run.len()));
    out
}

/// Walk `text`, lowercased, as its tokenizer segments: the runs of word
/// characters, Katakana, and Han/Hiragana; every other character separates.
fn for_each_segment(text: &str, mut each: impl FnMut(Kind, &str)) {
    walk_segments(&text.to_lowercase(), |kind, _, run| each(kind, run));
}

/// The one segment walk over already-lowercased text: each run beside its
/// byte offset in `lower`. [`for_each_segment`] and the span-tracking
/// analysis both read it, so the two never split text differently.
fn walk_segments(lower: &str, mut each: impl FnMut(Kind, usize, &str)) {
    let mut open: Option<Kind> = None;
    let mut start = 0;
    for (at, c) in lower.char_indices() {
        let kind = Kind::of(c);
        if kind == open || attaches_to_run(c, open) {
            continue;
        }
        if let Some(previous) = open {
            each(previous, start, &lower[start..at]);
        }
        open = kind;
        start = at;
    }
    if let Some(previous) = open {
        each(previous, start, &lower[start..]);
    }
}

/// One tokenizer term beside its byte span in the lowercased text.
struct RawToken {
    term: String,
    start: usize,
    end: usize,
}

/// How the tokenizer's runs become terms: [`tokenize`]'s words, or the
/// `cjk` analyzer's overlapping bigrams over its ideographic runs.
#[derive(Clone, Copy, PartialEq)]
enum Shape {
    Words,
    Bigrams,
}

/// The tokenizer's terms over lowercased text, each with its span there.
fn raw_tokens(lower: &str, shape: Shape) -> Vec<RawToken> {
    let mut tokens = Vec::new();
    walk_segments(lower, |kind, at, run| {
        let mut push = |start: usize, end: usize| {
            tokens.push(RawToken {
                term: run[start..end].to_string(),
                start: at + start,
                end: at + end,
            })
        };
        match (kind, shape) {
            (Kind::Word, _) | (Kind::Katakana, Shape::Words) => push(0, run.len()),
            (_, Shape::Words) => cluster_spans(run, kind)
                .into_iter()
                .for_each(|(start, end)| push(start, end)),
            (_, Shape::Bigrams) => cluster_spans(run, kind)
                .windows(2)
                .for_each(|pair| push(pair[0].0, pair[1].1)),
        }
    });
    tokens
}

/// [`raw_tokens`]'s terms alone.
fn terms(lower: &str, shape: Shape) -> Vec<String> {
    raw_tokens(lower, shape)
        .into_iter()
        .map(|token| token.term)
        .collect()
}

/// Lowercase and split the way the reference tokenizer does. Latin text
/// splits on any run of non-alphanumeric characters except `_` — live-fitted:
/// the default analyzer keeps stop words and underscores (`foo_bar` is one
/// token; `foo` alone matches nothing) and splits hyphenated words
/// (`wish-granting` is two tokens), which is what the length statistics of
/// the calibrated scores require. The scripts written without spaces between
/// words split as UAX #29 has it: one token per Han ideograph and per
/// Hiragana character, a whole Katakana run as one token — so `中文` is
/// searchable inside `中文搜索引擎`.
pub(super) fn tokenize(text: &str) -> Vec<String> {
    terms(&text.to_lowercase(), Shape::Words)
}

/// Whether `text` holds at least one term [`tokenize`] would emit — the
/// lexical question the suffix grammar asks, without building the terms.
pub(super) fn has_token(text: &str) -> bool {
    let mut found = false;
    for_each_segment(text, |_, _| found = true);
    found
}

/// The `cjk` analyzer's terms: the overlapping character bigrams of every run
/// of Han, Hiragana or Katakana characters, and [`tokenize`]'s terms
/// elsewhere. A one-character run contributes no bigram — the reference
/// analyzer's output is the same, so a lone ideograph is not searchable
/// under `cjk`.
#[cfg(test)]
fn cjk_bigrams(text: &str) -> Vec<String> {
    terms(&text.to_lowercase(), Shape::Bigrams)
}

/// One analyzed token beside its pre-stop-filter position inside the text
/// (ADR-0805). Field order (`term`, then `pos`) lets `sort_unstable` group
/// a field's tokens by term with strictly ascending positions in one pass.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct PositionedToken {
    pub(super) term: String,
    pub(super) pos: u32,
}

/// A [`PositionedToken`] beside the byte span `start..end` of its raw term in
/// the *lowercased* text: the analysis's own coordinates, before
/// [`Analyzer::analyze_spanned`] maps them onto the original text.
struct LoweredToken {
    token: PositionedToken,
    start: usize,
    end: usize,
}

/// A [`PositionedToken`] beside the byte span `start..end` of the original
/// (not lowercased) text it was analyzed from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SpannedToken {
    pub(super) term: String,
    pub(super) pos: u32,
    pub(super) start: usize,
    pub(super) end: usize,
}

/// A forward-only walk over the original text's characters, each beside the
/// byte range its lowercase form takes in `text.to_lowercase()`: it answers
/// which original character a lowercased byte belongs to. Lowercasing is
/// per character (`str::to_lowercase` only reads context for the final
/// sigma, which keeps its byte length), so the ranges tile the lowercased
/// text. Queries must ask for non-decreasing offsets.
struct OriginalChars<'a> {
    chars: std::str::CharIndices<'a>,
    /// The current character's original byte range.
    original: (usize, usize),
    /// The end of the current character's lowercase form.
    lower_end: usize,
}

impl<'a> OriginalChars<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            chars: text.char_indices(),
            original: (0, 0),
            lower_end: 0,
        }
    }

    /// The original byte range of the character whose lowercase form holds
    /// lowercased byte `at`.
    fn containing(&mut self, at: usize) -> relate_core::Result<(usize, usize)> {
        while self.lower_end <= at {
            let Some((start, c)) = self.chars.next() else {
                return Err(Error::execution(
                    "fulltext span mapping read past the end of the text",
                ));
            };
            let next = self.chars.offset();
            self.original = (start, next);
            self.lower_end += c.to_lowercase().map(char::len_utf8).sum::<usize>();
        }
        Ok(self.original)
    }
}

/// Every string a property value holds, in order: the string itself, or each
/// element of a string list, recursively (Neo4j fulltext indexes string
/// arrays); anything else holds no text. The one reading of which parts of a
/// value are indexed text, shared by the index build and the highlight. The
/// recursion is unreachable for stored data — a nested list cannot be a
/// property value at all (live 2026.10.1 rejects it with 22N39, "cannot be
/// stored in properties") — but it keeps the walker total over the value
/// model instead of silently dropping an inner list.
pub(super) fn for_each_text(
    value: &Value,
    each: &mut impl FnMut(&str) -> relate_core::Result<()>,
) -> relate_core::Result<()> {
    match value {
        Value::String(text) => each(text),
        Value::List(items) => items
            .iter()
            .try_for_each(|item| for_each_text(item, &mut *each)),
        _ => Ok(()),
    }
}

/// A field's positioned tokens beside the position each non-first,
/// non-empty list element starts at. The gap alone cannot keep a phrase
/// inside one element: dropped stop words leave position gaps as wide as
/// [`POSITION_INCREMENT_GAP`], so the boundaries are recorded and checked
/// explicitly (ADR-0805).
#[derive(Default)]
pub(super) struct FieldTokens {
    pub(super) tokens: Vec<PositionedToken>,
    /// Ascending start position of every non-empty element after the
    /// first (the position its leading token would take were it unstopped).
    pub(super) element_starts: Vec<u32>,
}

/// Position gap inserted between distinct non-empty elements of a
/// string-list property (Lucene's `Analyzer.getPositionIncrementGap`
/// convention, ADR-0805). Removed stop words can leave the same gap, so
/// the gap is not what separates elements: [`FieldTokens::element_starts`]
/// is.
pub(super) const POSITION_INCREMENT_GAP: u32 = 100;

/// A token's index as the postings' `u32` position, or the typed capacity
/// refusal (the seam the overflow is tested through without a 4G field).
pub(super) fn position_of(index: usize) -> relate_core::Result<u32> {
    u32::try_from(index).map_err(|_| {
        relate_core::Error::capacity_fulltext_positions(index as u64, u64::from(u32::MAX))
    })
}

/// `base + by` as a `u32` position, or the typed capacity refusal.
fn offset_position(base: u32, by: u32) -> relate_core::Result<u32> {
    base.checked_add(by).ok_or_else(|| {
        relate_core::Error::capacity_fulltext_positions(
            u64::from(base) + u64::from(by),
            u64::from(u32::MAX),
        )
    })
}

impl Analyzer {
    /// The analyzer's tokens with their positions (ADR-0805): `standard`,
    /// `standard-folding`, and `cjk` assign dense `0, 1, 2, ...` positions;
    /// `english` assigns pre-stop-filter positions (Lucene's
    /// `PositionIncrementAttribute` contract) so dropped stop words leave
    /// gaps that exact phrases preserve (`"cat in the hat"` does not match
    /// `"cat hat"`). Both sides of one scan run this one analysis (ADR-0636).
    pub(super) fn analyze_positioned(
        self,
        text: &str,
    ) -> relate_core::Result<Vec<PositionedToken>> {
        self.positioned_spans(&text.to_lowercase())
            .map(|token| token.map(|lowered| lowered.token))
            .collect()
    }

    /// The one analysis behind [`Self::analyze_positioned`] and
    /// [`Self::analyze_spanned`]: each kept token beside the byte span of
    /// its raw term in the lowercased text.
    fn positioned_spans(
        self,
        lower: &str,
    ) -> impl Iterator<Item = relate_core::Result<LoweredToken>> {
        let (shape, transform): (Shape, fn(String) -> String) = match self {
            Self::Standard => (Shape::Words, |token| token),
            Self::StandardFolding => (Shape::Words, |token| fold(&token)),
            Self::English => (Shape::Words, |token| porter_stem(&token)),
            Self::Cjk => (Shape::Bigrams, |token| token),
        };
        let stop_words = self.stop_words();
        raw_tokens(lower, shape)
            .into_iter()
            .enumerate()
            .filter(move |(_, token)| !stop_words.contains(&token.term.as_str()))
            .map(move |(pos, token)| {
                position_of(pos).map(|pos| LoweredToken {
                    token: PositionedToken {
                        term: transform(token.term),
                        pos,
                    },
                    start: token.start,
                    end: token.end,
                })
            })
    }

    /// [`Self::analyze_positioned`]'s tokens, each beside the byte span of
    /// the text it came from in the *original* `text` (what a highlight
    /// marks): a span is widened to whole characters, so a character that
    /// lowercases into several (`İ`) is covered whole.
    pub(super) fn analyze_spanned(self, text: &str) -> relate_core::Result<Vec<SpannedToken>> {
        let lower = text.to_lowercase();
        let (mut starts, mut ends) = (OriginalChars::new(text), OriginalChars::new(text));
        self.positioned_spans(&lower)
            .map(|token| {
                let LoweredToken { token, start, end } = token?;
                Ok(SpannedToken {
                    term: token.term,
                    pos: token.pos,
                    start: starts.containing(start)?.0,
                    end: ends.containing(end - 1)?.1,
                })
            })
            .collect()
    }

    fn push_value_tokens(self, value: &Value, out: &mut FieldTokens) -> relate_core::Result<()> {
        for_each_text(value, &mut |text| {
            let tokens = self.analyze_positioned(text)?;
            if tokens.is_empty() {
                return Ok(());
            }
            let offset = if let Some(last) = out.tokens.last() {
                let start = offset_position(last.pos, 1 + POSITION_INCREMENT_GAP)?;
                out.element_starts.push(start);
                start
            } else {
                0
            };
            for token in tokens {
                out.tokens.push(PositionedToken {
                    term: token.term,
                    pos: offset_position(offset, token.pos)?,
                });
            }
            Ok(())
        })
    }

    /// The positioned tokens a value contributes to a fulltext field: its
    /// texts ([`for_each_text`]) through this analyzer, with a
    /// [`POSITION_INCREMENT_GAP`] between non-empty elements.
    pub(super) fn value_positioned_tokens(self, value: &Value) -> relate_core::Result<FieldTokens> {
        let mut out = FieldTokens::default();
        self.push_value_tokens(value, &mut out)?;
        Ok(out)
    }

    /// The analyzer's terms without positions, derived directly from
    /// [`Self::analyze_positioned`].
    #[cfg(test)]
    fn analyze(self, text: &str) -> Vec<String> {
        self.analyze_positioned(text)
            .unwrap()
            .into_iter()
            .map(|token| token.term)
            .collect()
    }
}

impl Analyzer {
    /// Whether the analyzer ASCII-folds (stored tokens, plain query terms
    /// and, by ruling, wildcard terms).
    pub(crate) fn folds(self) -> bool {
        matches!(self, Self::StandardFolding)
    }

    /// The stop-word set this analyzer filters: `english`'s Lucene default
    /// set, empty for the analyzers that filter none. The one home for the
    /// variant→set mapping, read by [`Self::analyze`] and by the
    /// `listAvailableAnalyzers` catalogue.
    pub(crate) fn stop_words(self) -> &'static [&'static str] {
        match self {
            Self::English => &ENGLISH_STOP_WORDS,
            Self::Standard | Self::StandardFolding | Self::Cjk => &[],
        }
    }
}

/// The two analyzers one scan crosses: the index's (what its stored tokens
/// went through) and the query's (what the query's terms go through).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Analyzers {
    pub(super) index: Analyzer,
    pub(super) query: Analyzer,
}

impl Analyzers {
    /// `query_override` is the evaluated `WITH ANALYZER`; absent, the query
    /// is analyzed by the index's own analyzer, exactly as its stored
    /// tokens were (ADR-0636).
    pub(crate) fn new(index: Analyzer, query_override: Option<Analyzer>) -> Self {
        Self {
            index,
            query: query_override.unwrap_or(index),
        }
    }
}

#[cfg(test)]
mod span_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenizer_splits_hyphens_and_lowercases() {
        assert_eq!(
            tokenize("A wish-granting GENIE."),
            ["a", "wish", "granting", "genie"]
        );
        // Live 2026.10.1: `foo_bar` is one token, and `foo` alone does not
        // match a document holding it.
        assert_eq!(tokenize("foo_bar baz"), ["foo_bar", "baz"]);
    }

    #[test]
    fn decomposed_kana_tokenizes_like_composed() {
        // か + U+3099 is が; the mark is not a separator and not a term.
        let decomposed = "か\u{3099}き\u{309A}";
        assert_eq!(tokenize(decomposed), ["か\u{3099}", "き\u{309A}"]);
        assert_eq!(tokenize("ハ\u{309A}ン"), ["ハ\u{309A}ン"]);
        assert_eq!(
            cjk_bigrams("あか\u{3099}い"),
            ["あか\u{3099}", "か\u{3099}い"]
        );
        // The decomposed form emits the same number of terms as the composed
        // one, each the composed term's base kana plus its sound mark.
        assert_eq!(tokenize("がぎ"), ["が", "ぎ"]);
        for (term, base) in tokenize(decomposed).iter().zip(["か", "き"]) {
            assert!(term.starts_with(base));
            assert_eq!(term.chars().count(), 2);
        }
        // A mark after a non-kana character is still a separator.
        assert_eq!(tokenize("a\u{3099}b"), ["a", "b"]);
    }

    #[test]
    fn tokenizer_splits_the_scripts_written_without_spaces() {
        // One token per Han ideograph and per Hiragana character, a whole
        // Katakana run as one token (live's UAX #29 shape) — the prolonged
        // sound mark included, so `データベース` is one run.
        assert_eq!(
            tokenize("中文搜索引擎"),
            ["中", "文", "搜", "索", "引", "擎"]
        );
        assert_eq!(
            tokenize("日本語のテキスト"),
            ["日", "本", "語", "の", "テキスト"]
        );
        assert_eq!(tokenize("graph データベース"), ["graph", "データベース"]);
        // The prolonged sound mark (U+30FC) belongs to the run, not a
        // separator: `データベース` is one token, never `デ` + `タベ` + `ス`.
        assert_eq!(tokenize("データベース"), ["データベース"]);
        assert_eq!(tokenize("テ\u{30FC}"), ["テ\u{30FC}"]);
        // Space-separated Korean stays one token per word.
        assert_eq!(tokenize("한국어 검색"), ["한국어", "검색"]);
        // The cjk analyzer bigrams each run and yields nothing for a
        // one-character run.
        assert_eq!(
            cjk_bigrams("中文搜索引擎"),
            ["中文", "文搜", "搜索", "索引", "引擎"]
        );
        assert_eq!(
            cjk_bigrams("graph データベース"),
            ["graph", "デー", "ータ", "タベ", "ベー", "ース"]
        );
        assert_eq!(cjk_bigrams("图"), Vec::<String>::new());
        assert_eq!(cjk_bigrams("한국어"), ["한국어"]);
    }

    #[test]
    fn a_folding_analyzer_folds_diacritics_and_ligatures() {
        assert_eq!(
            Analyzer::StandardFolding.analyze("Eifr\u{e9}m Stra\u{df}e"),
            ["eifrem", "strasse"]
        );
    }

    /// ADR-0636: without `WITH ANALYZER` the query runs the index's own
    /// analyzer; an override replaces the query side alone.
    #[test]
    fn the_query_without_an_override_follows_the_index_analyzer() {
        assert_eq!(
            Analyzers::new(Analyzer::StandardFolding, None).query,
            Analyzer::StandardFolding
        );
        assert_eq!(
            Analyzers::new(Analyzer::English, None).query,
            Analyzer::English
        );
        let overridden = Analyzers::new(Analyzer::StandardFolding, Some(Analyzer::English));
        assert_eq!(
            (overridden.index, overridden.query),
            (Analyzer::StandardFolding, Analyzer::English)
        );
    }

    #[test]
    fn analyzers_differ_on_stop_words_and_stemming() {
        assert_eq!(
            Analyzer::Standard.analyze("The princesses"),
            ["the", "princesses"]
        );
        assert_eq!(Analyzer::English.analyze("The princesses"), ["princess"]);
        assert_eq!(
            Analyzer::English
                .analyze_positioned("The cat in the hat")
                .unwrap(),
            [
                PositionedToken {
                    term: "cat".into(),
                    pos: 1
                },
                PositionedToken {
                    term: "hat".into(),
                    pos: 4
                },
            ]
        );
    }

    #[test]
    fn the_index_analyzer_reads_its_stored_config() {
        use std::collections::BTreeMap;
        let config = |analyzer: Value| {
            BTreeMap::from([(
                "indexConfig".to_string(),
                Value::map(BTreeMap::from([(
                    crate::exec::ddl_options::KEY_FULLTEXT_ANALYZER.to_string(),
                    analyzer,
                )])),
            )])
        };
        assert_eq!(
            crate::exec::ddl_options::index_analyzer(&BTreeMap::new(), "i").unwrap(),
            Analyzer::Standard
        );
        assert_eq!(
            crate::exec::ddl_options::index_analyzer(
                &config(Value::String("standard-folding".into())),
                "i"
            )
            .unwrap(),
            Analyzer::StandardFolding
        );
        assert!(crate::exec::ddl_options::index_analyzer(
            &config(Value::String("nope".into())),
            "i"
        )
        .is_err());
        assert!(crate::exec::ddl_options::index_analyzer(&config(Value::Int(1)), "i").is_err());
    }

    #[test]
    fn analyzer_values_are_validated_like_live() {
        // Live 2026.10.1: a NULL analyzer is no override — probed on a
        // default index, where the hits are the same either way; the query
        // follows the index's analyzer (ADR-0636). An unknown name is
        // 22N27, a non-STRING value is 22NB1.
        assert_eq!(Analyzer::from_value(&Value::Null).unwrap(), None);
        assert_eq!(
            Analyzer::from_value(&Value::String("ENGLISH".into())).unwrap(),
            Some(Analyzer::English)
        );
        assert_eq!(
            Analyzer::from_value(&Value::String("not-a-real-analyzer".into())).unwrap_err(),
            Error::argument_error(format!(
                "Invalid input 'not-a-real-analyzer' for analyzer name. Expected to be {}.",
                catalog::analyzer_names()
            ))
        );
        assert_eq!(
            Analyzer::from_value(&Value::Int(42)).unwrap_err(),
            Error::ty("Type mismatch: expected to be STRING but was 'INTEGER'.")
        );
    }

    fn strings(items: &[&str]) -> Value {
        Value::List(std::sync::Arc::new(
            items.iter().map(|s| Value::String((*s).into())).collect(),
        ))
    }

    /// Each non-empty element after the first records where it starts —
    /// one gap past its predecessor's last kept token, whatever stop words
    /// trail the predecessor or lead the element — and an element the
    /// analyzer strips bare records nothing.
    #[test]
    fn list_elements_record_their_start_positions() {
        let english = Analyzer::English;
        let field = english
            .value_positioned_tokens(&strings(&["cat", "hat"]))
            .unwrap();
        assert_eq!(field.element_starts, [1 + POSITION_INCREMENT_GAP]);
        let positions: Vec<u32> = field.tokens.iter().map(|t| t.pos).collect();
        assert_eq!(positions, [0, 1 + POSITION_INCREMENT_GAP]);

        // Trailing stop words do not advance the start; leading ones push
        // the first token past it.
        let field = english
            .value_positioned_tokens(&strings(&["cat the", "the hat"]))
            .unwrap();
        assert_eq!(field.element_starts, [1 + POSITION_INCREMENT_GAP]);
        assert_eq!(field.tokens[1].pos, 2 + POSITION_INCREMENT_GAP);

        // Three elements around an all-stop-word one.
        let field = english
            .value_positioned_tokens(&strings(&["a cat", "the the", "hat b", "c"]))
            .unwrap();
        assert_eq!(
            field.element_starts,
            [2 + POSITION_INCREMENT_GAP, 4 + 2 * POSITION_INCREMENT_GAP]
        );

        // A scalar string and a single element have no boundary.
        let scalar = Value::String("cat the hat".into());
        assert!(english
            .value_positioned_tokens(&scalar)
            .unwrap()
            .element_starts
            .is_empty());
        assert!(english
            .value_positioned_tokens(&strings(&["cat hat"]))
            .unwrap()
            .element_starts
            .is_empty());
    }

    /// A token index or offset past `u32::MAX` is the typed capacity
    /// refusal, not a panic; the boundary values still convert.
    #[cfg(target_pointer_width = "64")]
    #[test]
    fn positions_past_u32_max_are_a_typed_capacity_error() {
        use relate_core::{CapacityKind, Error};
        let limit = u64::from(u32::MAX);
        assert_eq!(position_of(u32::MAX as usize).unwrap(), u32::MAX);
        let over = u32::MAX as usize + 1;
        match position_of(over) {
            Err(Error::Capacity {
                used,
                limit: l,
                kind: CapacityKind::FulltextPositions,
            }) => assert_eq!((used, l), (over as u64, limit)),
            other => panic!("expected the fulltext capacity refusal, got {other:?}"),
        }
        assert_eq!(offset_position(u32::MAX - 1, 1).unwrap(), u32::MAX);
        match offset_position(u32::MAX, 1) {
            Err(Error::Capacity {
                used,
                kind: CapacityKind::FulltextPositions,
                ..
            }) => assert_eq!(used, limit + 1),
            other => panic!("expected the fulltext capacity refusal, got {other:?}"),
        }
    }

    /// The refusal reads as a plain-language structural bound.
    #[test]
    fn the_capacity_refusal_names_the_bound() {
        let text = relate_core::Error::capacity_fulltext_positions(4_294_967_296, 4_294_967_295)
            .to_string();
        assert!(
            text.contains("at least 4294967296 token positions"),
            "{text}"
        );
        assert!(text.contains("at most 4294967295"), "{text}");
    }
}

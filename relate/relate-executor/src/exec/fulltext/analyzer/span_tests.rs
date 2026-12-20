//! The span-tracking analysis ([`Analyzer::analyze_spanned`]): the same tokens
//! as [`Analyzer::analyze_positioned`], each beside the byte span of the
//! original text it came from.

use super::*;

const ANALYZERS_UNDER_TEST: [Analyzer; 4] = [
    Analyzer::Standard,
    Analyzer::StandardFolding,
    Analyzer::English,
    Analyzer::Cjk,
];

/// The original text each token's span addresses.
fn surfaces(analyzer: Analyzer, text: &str) -> Vec<(String, &str)> {
    analyzer
        .analyze_spanned(text)
        .unwrap()
        .into_iter()
        .map(|token| (token.term, &text[token.start..token.end]))
        .collect()
}

#[test]
fn spanned_tokens_carry_the_positioned_terms_and_positions() {
    let texts = [
        "A wish-granting GENIE, the İstanbul Σίσυφος ﬁnancial résumé!",
        "graph データベース 中文搜索引擎 한국어 검색 foo_bar",
        "か\u{3099}き\u{309A} ハ\u{309A}ン a\u{3099}b",
        "the cat in the hat; running Runs RAN",
        "",
        "  --  ",
    ];
    for analyzer in ANALYZERS_UNDER_TEST {
        for text in texts {
            let spanned: Vec<_> = analyzer
                .analyze_spanned(text)
                .unwrap()
                .into_iter()
                .map(|t| PositionedToken {
                    term: t.term,
                    pos: t.pos,
                })
                .collect();
            assert_eq!(
                spanned,
                analyzer.analyze_positioned(text).unwrap(),
                "{analyzer:?} {text:?}"
            );
        }
    }
}

#[test]
fn spans_slice_the_original_text_at_char_boundaries() {
    let text = "A wish-granting GENIE, the İstanbul Σίσυφος ﬁnancial résumé! 中文搜索 ハ\u{309A}ン";
    for analyzer in ANALYZERS_UNDER_TEST {
        let tokens = analyzer.analyze_spanned(text).unwrap();
        assert!(!tokens.is_empty());
        let mut previous = (0, 0);
        for token in tokens {
            // `get` is `None` off a char boundary.
            assert!(text.get(token.start..token.end).is_some(), "{token:?}");
            assert!(token.start < token.end);
            assert!(previous.0 <= token.start && previous.1 <= token.end);
            previous = (token.start, token.end);
        }
    }
}

#[test]
fn a_stemmed_term_spans_its_surface_form() {
    assert_eq!(
        surfaces(Analyzer::English, "Refunds are Issued, issuing"),
        [
            ("refund".to_owned(), "Refunds"),
            ("issu".to_owned(), "Issued"),
            ("issu".to_owned(), "issuing"),
        ]
    );
}

#[test]
fn a_folded_term_spans_the_unfolded_original() {
    assert_eq!(
        surfaces(Analyzer::StandardFolding, "un Résumé ﬁne"),
        [
            ("un".to_owned(), "un"),
            ("resume".to_owned(), "Résumé"),
            ("fine".to_owned(), "ﬁne"),
        ]
    );
}

#[test]
fn a_char_that_lowercases_into_several_is_covered_whole() {
    // `İ` (2 bytes) lowercases to `i` + U+0307 (3 bytes): the lowercased
    // text is longer than the original, and the combining mark separates,
    // so the first token `i` must span the whole `İ`.
    let text = "İstanbul";
    assert_eq!(text.to_lowercase().len(), text.len() + 1);
    assert_eq!(
        surfaces(Analyzer::Standard, text),
        [("i".to_owned(), "İ"), ("stanbul".to_owned(), "stanbul")]
    );
    // After a case-expanding char, later spans still address the original.
    assert_eq!(
        surfaces(Analyzer::Standard, "İİ x"),
        [
            ("i".to_owned(), "İ"),
            ("i".to_owned(), "İ"),
            ("x".to_owned(), "x")
        ]
    );
}

#[test]
fn a_final_sigma_keeps_the_original_span() {
    assert_eq!(
        surfaces(Analyzer::Standard, "ΟΔΟΣ ΣΑΣ"),
        [("οδος".to_owned(), "ΟΔΟΣ"), ("σας".to_owned(), "ΣΑΣ")]
    );
}

#[test]
fn cjk_bigrams_span_both_ideographs() {
    assert_eq!(
        surfaces(Analyzer::Cjk, "a 中文搜 b"),
        [
            ("a".to_owned(), "a"),
            ("中文".to_owned(), "中文"),
            ("文搜".to_owned(), "文搜"),
            ("b".to_owned(), "b"),
        ]
    );
    // A decomposed kana keeps its sound mark inside the span.
    let text = "あか\u{3099}い";
    let spans = surfaces(Analyzer::Cjk, text);
    assert_eq!(spans.len(), 2);
    assert_eq!(spans[0].1, "あか\u{3099}");
    assert_eq!(spans[1].1, "か\u{3099}い");
}

#[test]
fn stop_words_leave_position_gaps_but_no_spans() {
    let text = "the cat in the hat";
    let tokens = Analyzer::English.analyze_spanned(text).unwrap();
    let kept: Vec<_> = tokens
        .iter()
        .map(|t| (t.pos, &text[t.start..t.end]))
        .collect();
    assert_eq!(kept, [(1, "cat"), (4, "hat")]);
}

#[test]
fn offsets_hold_after_multibyte_prefixes() {
    let text = "日本語のテキスト データベース naïve CAFÉ";
    let tokens = Analyzer::StandardFolding.analyze_spanned(text).unwrap();
    let words: Vec<_> = tokens.iter().map(|t| &text[t.start..t.end]).collect();
    assert_eq!(
        words,
        [
            "日",
            "本",
            "語",
            "の",
            "テキスト",
            "データベース",
            "naïve",
            "CAFÉ"
        ]
    );
}

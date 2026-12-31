//! The YAML 1.2 core-schema scalar toolkit both YAML writers share — the
//! markdown vault's frontmatter (ADR-0406) and the structured folder
//! codec's span kit (ADR-0837): how a plain scalar resolves, when a
//! string may be written plain, and the double-quoted escape form. Every
//! one of them consults the one escape set, `needs_escape`: the C0
//! controls (U+0000–U+001F), DEL (U+007F) and the byte order mark
//! (U+FEFF, which the reader refuses anywhere inside a document) — a
//! plain scalar holds none, the double-quoted form escapes each, and a
//! block scalar holds none but its line breaks and tabs.
//!
//! Resolution is total over the core schema's null, boolean, decimal
//! integer and float spellings; [`Forms::Extended`] adds the schema's
//! `0x`/`0o` integers and `.inf`/`.nan` floats for a reader that keeps a
//! file's own spelling (the structured codec), while [`Forms::Core`]
//! leaves those as strings (the vault's canonical frontmatter, whose
//! renderer never writes them). A numeric literal outside its 64-bit
//! range is refused, never silently re-typed as a string or a float.

use std::fmt;

/// Which plain-scalar spellings resolve beyond strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Forms {
    /// Null, booleans, decimal integers and finite floats.
    Core,
    /// [`Forms::Core`] plus `0x`/`0o` integers and `.inf`/`.nan`.
    Extended,
}

/// What a plain scalar resolves to. `Str` is the scalar's own text.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Plain {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str,
}

/// A numeric literal outside the range its type holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlainError {
    IntegerRange(String),
    FloatRange(String),
}

impl fmt::Display for PlainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IntegerRange(raw) => {
                write!(f, "integer '{raw}' is outside the 64-bit signed range")
            }
            Self::FloatRange(raw) => {
                write!(f, "number '{raw}' is outside the finite 64-bit float range")
            }
        }
    }
}

/// Where a plain scalar sits: a flow collection (`[…]`, `{…}`) adds the
/// flow indicators a plain scalar there must not hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Context {
    Block,
    Flow,
}

/// Resolves a plain (unquoted, untagged) scalar per the core schema.
pub fn resolve_plain(raw: &str, forms: Forms) -> Result<Plain, PlainError> {
    match raw {
        "" | "~" | "null" | "Null" | "NULL" => return Ok(Plain::Null),
        "true" | "True" | "TRUE" => return Ok(Plain::Bool(true)),
        "false" | "False" | "FALSE" => return Ok(Plain::Bool(false)),
        _ => {}
    }
    if forms == Forms::Extended {
        if let Some(extended) = resolve_extended(raw)? {
            return Ok(extended);
        }
    }
    if is_integer_literal(raw) {
        // An integer literal outside i64 must not fall through to the
        // float parse, which would re-type it and lose digits.
        return raw
            .parse::<i64>()
            .map(Plain::Int)
            .map_err(|_| PlainError::IntegerRange(raw.to_string()));
    }
    if is_float_literal(raw) {
        let float = raw
            .parse::<f64>()
            .expect("a core-schema float literal is Rust float syntax");
        // A literal that overflows f64 is refused, never re-typed.
        return if float.is_finite() {
            Ok(Plain::Float(float))
        } else {
            Err(PlainError::FloatRange(raw.to_string()))
        };
    }
    // Word spellings (`inf`, `NaN`, …) are no core-schema float.
    Ok(Plain::Str)
}

/// A core-schema decimal float literal:
/// `[-+]? ( \. [0-9]+ | [0-9]+ ( \. [0-9]* )? ) ( [eE] [-+]? [0-9]+ )?`.
fn is_float_literal(raw: &str) -> bool {
    fn digits(s: &str) -> usize {
        s.bytes().take_while(u8::is_ascii_digit).count()
    }
    let s = raw.strip_prefix(['+', '-']).unwrap_or(raw);
    let whole = digits(s);
    let mut rest = &s[whole..];
    let mut fraction = 0;
    if let Some(after) = rest.strip_prefix('.') {
        fraction = digits(after);
        rest = &after[fraction..];
    } else if whole == 0 {
        return false;
    }
    if whole == 0 && fraction == 0 {
        return false;
    }
    match rest.strip_prefix(['e', 'E']) {
        None => rest.is_empty(),
        Some(exp) => {
            let exp = exp.strip_prefix(['+', '-']).unwrap_or(exp);
            let n = digits(exp);
            n > 0 && n == exp.len()
        }
    }
}

fn resolve_extended(raw: &str) -> Result<Option<Plain>, PlainError> {
    match raw {
        ".inf" | ".Inf" | ".INF" | "+.inf" | "+.Inf" | "+.INF" => {
            return Ok(Some(Plain::Float(f64::INFINITY)))
        }
        "-.inf" | "-.Inf" | "-.INF" => return Ok(Some(Plain::Float(f64::NEG_INFINITY))),
        ".nan" | ".NaN" | ".NAN" => return Ok(Some(Plain::Float(f64::NAN))),
        _ => {}
    }
    let (digits, radix) = if let Some(hex) = raw.strip_prefix("0x") {
        (hex, 16)
    } else if let Some(oct) = raw.strip_prefix("0o") {
        (oct, 8)
    } else {
        return Ok(None);
    };
    if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
        return Ok(None);
    }
    i64::from_str_radix(digits, radix)
        .map(|int| Some(Plain::Int(int)))
        .map_err(|_| PlainError::IntegerRange(raw.to_string()))
}

/// A decimal integer literal: an optional sign and ASCII digits.
fn is_integer_literal(raw: &str) -> bool {
    let digits = raw.strip_prefix(['+', '-']).unwrap_or(raw);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

/// Whether `ch` can only be written as an escape inside a double-quoted
/// scalar: the one set every writer consults. The C0 controls and DEL
/// are not printable YAML; U+FEFF is printable YAML, but the reader
/// refuses a raw byte order mark inside a document, so a value holding
/// one is written as `\ufeff` and read back byte-exact.
pub(crate) fn needs_escape(ch: char) -> bool {
    ch.is_ascii_control() || ch == '\u{FEFF}'
}

/// `needs_escape` for a literal block, which carries the interior line
/// break and tab as they are: the one predicate every block writer
/// consults, so the exemption cannot drift between them.
pub fn needs_escape_in_block(ch: char) -> bool {
    needs_escape(ch) && !matches!(ch, '\n' | '\t')
}

/// Whether `text` may be written as a plain scalar and read back as the
/// same string under `forms` in `context`.
pub fn is_plain_safe(text: &str, context: Context, forms: Forms) -> bool {
    if text.is_empty() {
        return false;
    }
    if text.starts_with([
        '!', '&', '*', '[', ']', '{', '}', '#', '|', '>', '@', '`', '"', '\'', '%', ',', '-', '?',
        ':', ' ',
    ]) {
        return false;
    }
    if text.ends_with([':', ' ', '\t']) || text.chars().any(needs_escape) {
        return false;
    }
    if text.contains(": ") || text.contains(" #") {
        return false;
    }
    if context == Context::Flow && text.contains([',', '[', ']', '{', '}']) {
        return false;
    }
    // Only a scalar that reloads as the same string may stay plain: one
    // that resolves to another value, or that the reader refuses, is
    // quoted.
    matches!(resolve_plain(text, forms), Ok(Plain::Str))
}

/// `text` as a double-quoted scalar — valid YAML and valid JSON.
pub fn double_quoted(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if needs_escape(c) => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn core_and_extended_forms_resolve() {
        let core = |raw| resolve_plain(raw, Forms::Core);
        let ext = |raw| resolve_plain(raw, Forms::Extended);
        assert_eq!(core("30"), Ok(Plain::Int(30)));
        assert_eq!(core("1.5"), Ok(Plain::Float(1.5)));
        assert_eq!(core("~"), Ok(Plain::Null));
        assert_eq!(core("TRUE"), Ok(Plain::Bool(true)));
        assert_eq!(core("0x1f"), Ok(Plain::Str));
        assert_eq!(ext("0x1f"), Ok(Plain::Int(31)));
        assert_eq!(ext("0o17"), Ok(Plain::Int(15)));
        assert_eq!(core(".inf"), Ok(Plain::Str));
        assert_eq!(ext("-.inf"), Ok(Plain::Float(f64::NEG_INFINITY)));
        assert!(matches!(ext(".nan"), Ok(Plain::Float(f)) if f.is_nan()));
        assert_eq!(ext("0x"), Ok(Plain::Str));
        assert_eq!(ext("inf"), Ok(Plain::Str));
    }

    /// Floats resolve by the core-schema grammar, never by Rust's wider
    /// float syntax: word spellings stay strings under both forms.
    #[test]
    fn floats_resolve_by_the_core_schema_grammar() {
        for forms in [Forms::Core, Forms::Extended] {
            let at = |raw| resolve_plain(raw, forms);
            assert_eq!(at(".5"), Ok(Plain::Float(0.5)));
            assert_eq!(at("-1."), Ok(Plain::Float(-1.0)));
            assert_eq!(at("+1e3"), Ok(Plain::Float(1000.0)));
            assert_eq!(at("2.5E-1"), Ok(Plain::Float(0.25)));
            for word in [
                "inf", "Infinity", "-inf", "NaN", "nan", "1e", "e5", ".", "+.e1", "1.5x",
            ] {
                assert_eq!(at(word), Ok(Plain::Str), "{word:?}");
            }
            assert_eq!(at("-1e999"), Err(PlainError::FloatRange("-1e999".into())));
        }
    }

    #[test]
    fn out_of_range_literals_are_refused() {
        for forms in [Forms::Core, Forms::Extended] {
            assert_eq!(
                resolve_plain("99999999999999999999", forms),
                Err(PlainError::IntegerRange("99999999999999999999".into()))
            );
            assert_eq!(
                resolve_plain("1e999", forms),
                Err(PlainError::FloatRange("1e999".into()))
            );
        }
        assert_eq!(
            resolve_plain("0xffffffffffffffffff", Forms::Extended),
            Err(PlainError::IntegerRange("0xffffffffffffffffff".into()))
        );
    }

    #[test]
    fn plain_safety_quotes_what_would_not_read_back() {
        assert!(is_plain_safe("words here", Context::Block, Forms::Core));
        assert!(is_plain_safe("a,b", Context::Block, Forms::Core));
        assert!(!is_plain_safe("a,b", Context::Flow, Forms::Core));
        assert!(is_plain_safe("0x1f", Context::Block, Forms::Core));
        assert!(!is_plain_safe("0x1f", Context::Block, Forms::Extended));
        for unsafe_text in [
            "", "12", "true", "- x", "a: b", "a #b", "x:", " x", "a\u{1}",
        ] {
            assert!(
                !is_plain_safe(unsafe_text, Context::Block, Forms::Extended),
                "{unsafe_text:?}"
            );
        }
        assert_eq!(double_quoted("a\"\\\n\u{7f}"), r#""a\"\\\n\u007f""#);
        assert_eq!(double_quoted("a\u{feff}b"), r#""a\ufeffb""#);
        assert!(!is_plain_safe("a\u{feff}b", Context::Block, Forms::Core));
    }
}

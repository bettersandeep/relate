//! Rendering a value back to YAML or JSON source in the style its original
//! token used, through the YAML 1.2 core-schema toolkit both YAML writers
//! share (`relate_markdown::yaml_scalar`). A file keeps its own spellings, so
//! a plain scalar is read with the extended forms (`0x1f`, `.inf`) and a
//! string that would read back as one of them is quoted.

use relate_markdown::yaml_scalar::{
    double_quoted, is_plain_safe, needs_escape_in_block, resolve_plain, Context, Forms, Plain,
};
use relate_model::folder_codec::CodecError;
use relate_model::CypherValue;
use saphyr_parser::ScalarStyle;

use crate::text::block_indicators;
use crate::Syntax;

pub fn inline(value: &CypherValue, context: Context, syntax: Syntax) -> Result<String, CodecError> {
    match value {
        CypherValue::Str(s)
            if syntax == Syntax::Yaml && is_plain_safe(s, context, Forms::Extended) =>
        {
            Ok(s.clone())
        }
        CypherValue::Str(s) => Ok(double_quoted(s)),
        other => non_string(other, syntax),
    }
}

pub(crate) fn styled(
    value: &CypherValue,
    style: ScalarStyle,
    context: Context,
    header: &str,
    indent: usize,
    syntax: Syntax,
) -> Result<String, CodecError> {
    let CypherValue::Str(s) = value else {
        return non_string(value, syntax);
    };
    if syntax == Syntax::Json {
        return Ok(double_quoted(s));
    }
    Ok(match style {
        ScalarStyle::Plain => inline(value, context, syntax)?,
        ScalarStyle::SingleQuoted if !s.contains('\n') && printable(s) => {
            format!("'{}'", s.replace('\'', "''"))
        }
        ScalarStyle::Literal | ScalarStyle::Folded => {
            block(s, header, indent).unwrap_or_else(|| double_quoted(s))
        }
        ScalarStyle::SingleQuoted | ScalarStyle::DoubleQuoted => double_quoted(s),
    })
}

fn non_string(value: &CypherValue, syntax: Syntax) -> Result<String, CodecError> {
    match value {
        CypherValue::Int(i) => Ok(i.to_string()),
        CypherValue::Bool(b) => Ok(b.to_string()),
        CypherValue::Float(f) if !f.is_finite() && syntax == Syntax::Json => Err(
            CodecError::unsupported(format!("JSON cannot hold the non-finite number {f}")),
        ),
        CypherValue::Float(f) if f.is_nan() => Ok(".nan".into()),
        CypherValue::Float(f) if f.is_infinite() => {
            Ok(if *f > 0.0 { ".inf" } else { "-.inf" }.into())
        }
        CypherValue::Float(f) => {
            // `{:?}` spells every finite float with a `.` or an exponent;
            // one that would read back as an integer gains its `.0`.
            let text = format!("{f:?}");
            Ok(match resolve_plain(&text, Forms::Extended) {
                Ok(Plain::Float(_)) => text,
                _ => format!("{text}.0"),
            })
        }
        other => Err(CodecError::unsupported(format!(
            "a scalar cannot hold {other:?}"
        ))),
    }
}

/// Whether a quoted or block scalar can hold `s` as written: no
/// character the one escape set names but line breaks and tabs.
fn printable(s: &str) -> bool {
    !s.chars().any(needs_escape_in_block)
}

fn block(s: &str, header: &str, indent: usize) -> Option<String> {
    let core = s.trim_end_matches('\n');
    let breaks = s.len() - core.len();
    if core.is_empty() || core.starts_with([' ', '\t']) || !printable(s) {
        return None;
    }
    let chomp = match breaks {
        0 => "-",
        1 => "",
        _ => "+",
    };
    let indicators = block_indicators(header);
    let keeps = indicators.len() == 1 + chomp.len()
        && indicators.starts_with('|')
        && indicators.ends_with(chomp);
    let mut out = if keeps {
        header.to_string()
    } else {
        format!("|{chomp}")
    };
    out.push('\n');
    let pad = " ".repeat(indent);
    for line in core.split('\n') {
        if !line.is_empty() {
            out.push_str(&pad);
            out.push_str(line);
        }
        out.push('\n');
    }
    for _ in 1..breaks {
        out.push('\n');
    }
    Some(out)
}

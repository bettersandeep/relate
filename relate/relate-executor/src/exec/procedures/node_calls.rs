//! The node-addressed fulltext procedures — `db.index.fulltext.explainNode`
//! and `db.index.fulltext.snippetNode`: the per-row frame they share
//! ([`node_call_source`]) and the retained-row charge, beside the one body
//! each supplies. The scan calls they sit beside live in [`super::scans`].

use std::collections::BTreeMap;

use relate_core::{Error, Result, Value};
use relate_ir::Expr;
use relate_model::EntityKind;

use crate::ctx::ExecCtx;
use crate::eval::eval;
use crate::procedure_registry::ProcSignature;
use crate::row::Row;

use super::super::compose::{ComposeSource, Produced};
use super::super::fulltext;
use super::contract::CallSpec;
use super::scans::{entity_kind_mismatch, snippet_options};

/// The facts a node procedure's body reads per input row, after the shared
/// frame ([`node_call_source`]) has read them: the row, the positional
/// arguments, the index name, the query string and the node's id.
struct NodeCall<'r, 'a> {
    ctx: ExecCtx<'a>,
    input: &'r Row,
    args: &'r [Expr],
    index: String,
    query: &'r str,
    node: i64,
    corpora: &'r fulltext::CorpusMemo,
}

/// The one composition source of the node-addressed fulltext procedures
/// (`explainNode`, `snippetNode`): the column-count assertion over the
/// registry row, the positional contract, the statement's corpus memo, and
/// the per-row reads of the index name, the query operand and the NODE
/// argument (a NULL query or node answers no rows). `body` supplies only
/// what differs: the analyzer resolution, the call, and the rows.
fn node_call_source<'a>(
    ctx: ExecCtx<'a>,
    call: CallSpec<'a>,
    signature: &'static ProcSignature,
    body: impl Fn(&NodeCall<'_, 'a>) -> Result<Vec<BTreeMap<String, Value>>> + 'a,
) -> Result<ComposeSource<'a>> {
    let args = call.check_diverted_positional(signature)?;
    let corpora = fulltext::CorpusMemo::new(ctx.graph);
    let columns: Vec<_> = signature.return_columns().collect();
    Ok(ComposeSource::new(
        &columns,
        call.yield_items,
        call.optional,
        call.where_clause,
        move |input| {
            let index =
                super::contract::string_arg(ctx, input, call.source, 0, "indexName", call.name)?;
            let query_value = eval(ctx.graph, input, &args[1], ctx.params)?;
            let Some(query) = fulltext::operand(&query_value)? else {
                return Ok(Produced::Rows(Vec::new()));
            };
            let node = match eval(ctx.graph, input, &args[2], ctx.params)? {
                Value::Node(node) => node,
                Value::Null => return Ok(Produced::Rows(Vec::new())),
                _ => {
                    return Err(Error::invalid_argument_type(format!(
                        "{} expects a NODE",
                        signature.name
                    )))
                }
            };
            let frame = NodeCall {
                ctx,
                input,
                args,
                index,
                query,
                node: node.id,
                corpora: &corpora,
            };
            body(&frame).map(Produced::Rows)
        },
    ))
}

/// Charge the retained rows of a node procedure under the expression
/// allocation budget (ADR-0463): its rows are retained even for a streaming
/// consumer, so their size is refused before they are built. `extra` is the
/// bytes the cells' values own beyond their slots.
fn charge_rows(
    graph: &crate::overlay::ExecGraph<'_>,
    signature: &'static ProcSignature,
    rows: usize,
    extra: u64,
) -> Result<()> {
    let cells = rows.saturating_mul(signature.returns.len());
    graph.check_expression_allocation(
        crate::workspace::map_entries_bytes(cells)
            .saturating_add(crate::memory::vec_heap_exact(
                cells,
                std::mem::size_of::<(String, Value)>() as u64,
            ))
            .saturating_add(extra),
    )
}

/// The rows of a node procedure: each value array keyed by the signature's
/// own return columns, whose count it must equal — the one place the
/// registry row and the produced cells are held to a single column list.
fn rows_of<const N: usize>(
    signature: &'static ProcSignature,
    rows: impl Iterator<Item = [Value; N]>,
) -> Vec<BTreeMap<String, Value>> {
    assert_eq!(
        signature.returns.len(),
        N,
        "the registry row and the produced cells share one column list"
    );
    rows.map(|values| {
        signature
            .return_columns()
            .map(str::to_owned)
            .zip(values)
            .collect()
    })
    .collect()
}

pub(super) fn explain_node_source<'a>(
    ctx: ExecCtx<'a>,
    call: CallSpec<'a>,
    signature: &'static ProcSignature,
) -> Result<ComposeSource<'a>> {
    node_call_source(ctx, call, signature, move |c| {
        let scan = fulltext::resolve_analyzers(c.ctx.graph, &c.index, None)?;
        entity_kind_mismatch(EntityKind::Node, scan.detail.entity_kind(), "fulltext")?;
        let Some(explained) =
            fulltext::explain_node(c.corpora, c.ctx.graph, &scan, c.query, c.node)?
        else {
            return Ok(Vec::new());
        };
        let score = explained.score;
        let fields = explained.matches;
        charge_rows(c.ctx.graph, signature, fields.len(), 0)?;
        Ok(rows_of(
            signature,
            fields.into_iter().map(|part| {
                [
                    Value::Int(part.clause as i64),
                    Value::String(part.field),
                    Value::String(part.term),
                    Value::Int(part.tf as i64),
                    Value::Int(part.df as i64),
                    Value::Float(part.boost),
                    Value::Float(part.field_score),
                    Value::Float(part.contribution),
                    Value::Float(score),
                ]
            }),
        ))
    })
}

pub(super) fn snippet_node_source<'a>(
    ctx: ExecCtx<'a>,
    call: CallSpec<'a>,
    signature: &'static ProcSignature,
) -> Result<ComposeSource<'a>> {
    node_call_source(ctx, call, signature, move |c| {
        let options = c
            .args
            .get(3)
            .map(|expr| eval(c.ctx.graph, c.input, expr, c.ctx.params))
            .transpose()?;
        let (options, query_analyzer) = snippet_options(options.as_ref(), signature.name)?;
        let scan = fulltext::resolve_analyzers(c.ctx.graph, &c.index, query_analyzer)?;
        entity_kind_mismatch(EntityKind::Node, scan.detail.entity_kind(), "fulltext")?;
        let texts =
            fulltext::snippet_node(c.corpora, c.ctx.graph, &scan, c.query, c.node, &options)?;
        // The snippet text was charged as it was built; the cells and the
        // span lists are charged here before they are.
        let spans = texts.iter().map(fulltext::FieldSnippet::span_values_bytes);
        charge_rows(c.ctx.graph, signature, texts.len(), spans.sum())?;
        Ok(rows_of(
            signature,
            texts.into_iter().map(|text| {
                let spans = text
                    .spans
                    .into_iter()
                    .map(|(start, end)| {
                        Value::List(std::sync::Arc::new(vec![
                            Value::Int(start as i64),
                            Value::Int(end as i64),
                        ]))
                    })
                    .collect();
                [
                    Value::String(text.field),
                    Value::String(text.snippet.into()),
                    Value::List(std::sync::Arc::new(spans)),
                ]
            }),
        ))
    })
}

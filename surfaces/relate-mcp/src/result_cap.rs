//! The default result cap of the MCP tools (ADR-0880): an agent reads a
//! tool result into a model's context, so `read_cypher` and `write_cypher`
//! cut the rows they return at a row cap or a byte budget, whichever binds
//! first, and say so in the envelope with the truncation record. The cap is
//! a rendering bound only — the statement ran in full, so an aggregate, an
//! ordering and a write's effect are unchanged.

use relate_model::wire::RowCapBy;
use serde_json::Value as Json;

/// The default row cap (ADR-0196's figure, shared with the CLI).
pub const DEFAULT_MAX_ROWS: usize = relate_model::wire::DEFAULT_MAX_ROWS;
/// The default byte budget of the rendered rows (ADR-0880).
pub const DEFAULT_MAX_BYTES: usize = relate_model::wire::DEFAULT_MAX_BYTES;

/// The cap one tool call's result runs under. `None` is unlimited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResultCap {
    /// The most rows a result returns.
    pub max_rows: Option<usize>,
    /// The most bytes of rendered row JSON a result returns.
    pub max_bytes: Option<usize>,
}

impl ResultCap {
    /// The shipped default: 100 rows or 64 KiB, whichever binds first.
    pub const fn shipped() -> Self {
        Self {
            max_rows: Some(DEFAULT_MAX_ROWS),
            max_bytes: Some(DEFAULT_MAX_BYTES),
        }
    }

    /// No cap — the operator's explicit opt-out (`--max-rows 0`,
    /// `--max-output-bytes 0`).
    pub const fn unlimited() -> Self {
        Self {
            max_rows: None,
            max_bytes: None,
        }
    }

    /// The cap through the flag → environment → default ladder
    /// (`RELATE_MAX_ROWS`, `RELATE_MAX_OUTPUT_BYTES`); `0` is unlimited, so a
    /// lifted bound is an explicit operator act.
    pub fn resolve(max_rows: Option<u64>, max_output_bytes: Option<u64>) -> Result<Self, String> {
        let bound =
            |flag: Option<u64>, var: &str, default: usize| -> Result<Option<usize>, String> {
                let n = relate_serve::resolve_flag_or_env(flag, var, default as u64)?;
                Ok(match n {
                    0 => None,
                    n => Some(relate_serve::count_cap_usize(var, n)?),
                })
            };
        Ok(Self {
            max_rows: bound(max_rows, "RELATE_MAX_ROWS", DEFAULT_MAX_ROWS)?,
            max_bytes: bound(
                max_output_bytes,
                "RELATE_MAX_OUTPUT_BYTES",
                DEFAULT_MAX_BYTES,
            )?,
        })
    }

    /// This cap lowered by a call's own `max_rows`: a per-call limit can only
    /// go lower than the server's, never higher (ADR-0880).
    pub fn lowered_by(self, per_call: Option<usize>) -> Self {
        let max_rows = match (self.max_rows, per_call) {
            (Some(server), Some(call)) => Some(server.min(call)),
            (None, call) => call,
            (server, None) => server,
        };
        Self { max_rows, ..self }
    }
}

impl Default for ResultCap {
    fn default() -> Self {
        Self::shipped()
    }
}

/// The rows a result returns under a cap, and what was cut.
pub struct Capped {
    /// The kept rows' wire values.
    pub rows: Vec<Json>,
    /// The rows the statement produced.
    pub total: usize,
    /// Why the cut was made; `None` when nothing was cut.
    pub cut_by: Option<RowCapBy>,
}

/// Render the first rows of a `total`-row result under `cap`. `render_row`
/// produces the wire value of row `i`; only the rows kept (plus the one that
/// crossed the byte budget) are rendered, so an uncapped-size result never
/// materializes whole just to be cut.
pub fn cap_rows(total: usize, cap: ResultCap, mut render_row: impl FnMut(usize) -> Json) -> Capped {
    let row_limit = cap.max_rows.map_or(total, |max| max.min(total));
    let mut rows = Vec::with_capacity(row_limit.min(1024));
    let mut bytes = 0usize;
    for index in 0..row_limit {
        let row = render_row(index);
        if let Some(budget) = cap.max_bytes {
            // `to_string` of a `Value` cannot fail; the comma between rows
            // is counted so the budget bounds the array's rendered size.
            bytes += relate_model::wire::rendered_row_bytes(&row);
            // The floor: the first row is always kept, so a budget below one
            // row's size still answers with a row, never an empty result.
            if bytes > budget && !rows.is_empty() {
                return Capped {
                    rows,
                    total,
                    cut_by: Some(RowCapBy::Bytes),
                };
            }
        }
        rows.push(row);
    }
    let cut_by = (row_limit < total).then_some(RowCapBy::Rows);
    Capped {
        rows,
        total,
        cut_by,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn row(i: usize) -> Json {
        json!({ "n": i })
    }

    #[test]
    fn rows_cut_at_the_row_cap_and_report_the_total() {
        let capped = cap_rows(250, ResultCap::shipped(), row);
        assert_eq!(capped.rows.len(), 100);
        assert_eq!(capped.total, 250);
        assert_eq!(capped.cut_by, Some(RowCapBy::Rows));
    }

    #[test]
    fn a_result_within_the_cap_is_whole() {
        let capped = cap_rows(100, ResultCap::shipped(), row);
        assert_eq!(capped.rows.len(), 100);
        assert_eq!(capped.cut_by, None);
    }

    #[test]
    fn the_byte_budget_cuts_before_the_row_cap() {
        let cap = ResultCap {
            max_rows: Some(100),
            max_bytes: Some(40),
        };
        let capped = cap_rows(100, cap, row);
        assert!(capped.rows.len() < 100 && !capped.rows.is_empty());
        assert_eq!(capped.cut_by, Some(RowCapBy::Bytes));
        let rendered: usize = capped.rows.iter().map(|r| r.to_string().len() + 1).sum();
        assert!(rendered <= 40);
    }

    #[test]
    fn a_budget_below_one_row_still_keeps_the_first_row() {
        let cap = ResultCap {
            max_rows: Some(100),
            max_bytes: Some(1),
        };
        let capped = cap_rows(10, cap, row);
        assert_eq!(capped.rows.len(), 1);
        assert_eq!(capped.cut_by, Some(RowCapBy::Bytes));
    }

    #[test]
    fn a_flag_wins_the_ladder_and_zero_lifts_the_bound() {
        let cap = ResultCap::resolve(Some(7), Some(0)).expect("resolves");
        assert_eq!(cap.max_rows, Some(7));
        assert_eq!(cap.max_bytes, None);
        let cap = ResultCap::resolve(Some(0), Some(4096)).expect("resolves");
        assert_eq!(cap.max_rows, None);
        assert_eq!(cap.max_bytes, Some(4096));
    }

    #[test]
    fn unlimited_keeps_every_row() {
        let capped = cap_rows(5000, ResultCap::unlimited(), row);
        assert_eq!(capped.rows.len(), 5000);
        assert_eq!(capped.cut_by, None);
    }

    #[test]
    fn a_per_call_limit_only_lowers_the_server_cap() {
        let server = ResultCap::shipped();
        assert_eq!(server.lowered_by(Some(10)).max_rows, Some(10));
        assert_eq!(server.lowered_by(Some(5000)).max_rows, Some(100));
        assert_eq!(server.lowered_by(None).max_rows, Some(100));
        assert_eq!(ResultCap::unlimited().lowered_by(Some(7)).max_rows, Some(7));
    }
}

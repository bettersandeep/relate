//! The streamed wire text (ADR-0950): the envelope rendered as one JSON
//! `String` with the same bytes as the value form, rows encoded one at a
//! time and the text charged to the statement's workspace ledger as it grows.

use relate_core::tokens::{
    charged_growth_target, with_optional_ledger, GrowthRefused, WorkspaceCharge,
};
use relate_model::wire::{self, StreamedResponseEnvelope};

use super::{
    envelope_head, located_error_envelope, query_result_row_to_cypher, run_script, run_statement,
};
use crate::{Connection, Error, QueryResult};

/// [`execute_wire`] as the envelope's JSON text, written straight to one
/// `String` with the same bytes as `execute_wire(..).to_string()` (the
/// envelope's keys, row order and number formatting are unchanged).
///
/// The rows are encoded one at a time into the output, so a result's peak
/// footprint is the engine's retained rows plus the output text, and the text
/// is charged against the statement's workspace ledger as it grows
/// (`concurrentLogicalWorkspaceLimit`, ADR-0452): a result whose text would
/// cross the ceiling returns the typed `resource limit exceeded` error
/// envelope instead of exhausting memory. The WASM `execute` is this
/// function's options form, [`crate::execute_wire_with_options_text`].
///
/// ```
/// use relate::{execute_wire, execute_wire_text, Database};
///
/// let db = Database::open(":memory:")?;
/// let mut conn = db.connect()?;
/// let query = "UNWIND range(1, 3) AS n RETURN n, 'x' AS s";
/// let text = execute_wire_text(&mut conn, query, None);
/// // The same rows the JSON-value form renders (the timings differ per run).
/// let tree = execute_wire(&mut conn, query, None);
/// assert_eq!(serde_json::from_str::<serde_json::Value>(&text).unwrap()["rows"], tree["rows"]);
/// assert!(text.contains(r#""rows":[{"n":1,"s":"x"},{"n":2,"s":"x"},{"n":3,"s":"x"}]"#));
/// # Ok::<(), relate::Error>(())
/// ```
pub fn execute_wire_text(conn: &mut Connection, query: &str, params_json: Option<&str>) -> String {
    run_statement(conn, query, params_json, statement_envelope_text)
        .unwrap_or_else(|refusal| refusal.to_string())
}

/// A statement's wire envelope as JSON text: [`super::statement_envelope`]'s
/// outcomes, rendered through [`query_result_to_wire_text`], and whether the
/// envelope is an error (the statement failed, or its text was refused).
fn statement_envelope_outcome(result: Result<QueryResult, Error>) -> (String, bool) {
    match result.and_then(query_result_to_wire_text) {
        Ok(text) => (text, false),
        Err(e) => (located_error_envelope(&e).to_string(), true),
    }
}

fn statement_envelope_text(result: Result<QueryResult, Error>) -> String {
    statement_envelope_outcome(result).0
}

/// [`run_script_wire`] with each statement's envelope as JSON text
/// ([`execute_wire_text`]'s form): the same statements, order and stop rule.
///
/// ```
/// use relate::{run_script_wire_text, Database};
///
/// let db = Database::open(":memory:")?;
/// let mut conn = db.connect()?;
/// let texts = run_script_wire_text(&mut conn, "CREATE (:City); MATCH (c:City) RETURN count(c) AS n", None);
/// assert_eq!(texts.len(), 2);
/// assert!(texts[1].contains(r#""rows":[{"n":1}]"#));
/// # Ok::<(), relate::Error>(())
/// ```
pub fn run_script_wire_text(
    conn: &mut Connection,
    script: &str,
    params_json: Option<&str>,
) -> Vec<String> {
    // The script's accumulated texts are workspace too: a script's total is
    // bounded by the limit, not each text alone. The charge lives inside the
    // installed scope and drops first, so the release lands on this ledger.
    let mut ledger = match conn.reserve_floor_ledger() {
        Ok(ledger) => ledger,
        Err(e) => return vec![located_error_envelope(&e).to_string()],
    };
    with_optional_ledger(ledger.as_mut(), || {
        let mut charge = WorkspaceCharge::empty();
        run_script(conn, script, params_json, |result| {
            let (text, failed) = statement_envelope_outcome(result);
            // Charged at the capacity the text holds, the one measure the
            // statement's own text charge uses.
            match charge.grow(text.capacity() as u64) {
                Ok(()) => (text, failed),
                Err(e) => (located_error_envelope(&e).to_string(), true),
            }
        })
        .unwrap_or_else(|refusal| vec![refusal.to_string()])
    })
}

/// The charge a streamed text extends before each growth of its buffer,
/// so the bytes are accounted before they are allocated: the one charged
/// growth policy ([`WorkspaceCharge::grow_buffer`]).
struct ChargedText {
    charge: WorkspaceCharge,
}

impl ChargedText {
    /// Make `out` able to hold `needed` bytes, charging first.
    fn ensure(&mut self, out: &mut String, needed: usize) -> crate::Result<()> {
        if needed <= out.capacity() {
            return Ok(());
        }
        let old = out.capacity();
        let target = charged_growth_target(old, needed);
        self.charge
            .grow_buffer(0, old, target, || {
                out.try_reserve_exact(target - out.len())
                    .ok()
                    .map(|()| out.capacity())
            })
            .map_err(|refused| match refused {
                GrowthRefused::Charge(error) => error,
                GrowthRefused::Allocation { bytes } => {
                    Error::storage(format!("result text allocation of {bytes} bytes failed"))
                }
            })
    }
}

/// [`super::query_result_to_wire`] as JSON text, streamed: the envelope's
/// bytes (`query_result_to_wire(&result)?.to_string()`) with the rows encoded
/// one at a time through [`wire::write_response_envelope`], so no
/// `CypherValue` row copy and no JSON row tree is ever held.
///
/// Takes the result by value: the ledger that charged its rows is installed
/// for the encoding, so the text's growth is charged beside them, and the
/// reservation ends with the result. A refusal
/// (`concurrent-logical-workspace-limit`) lands before the memory is taken.
pub fn query_result_to_wire_text(mut result: QueryResult) -> crate::Result<String> {
    let mut ledger = result._retained_ledger.take();
    // The charge lives inside the installed scope and drops first.
    with_optional_ledger(ledger.as_deref_mut(), || {
        let mut growth = ChargedText {
            charge: WorkspaceCharge::empty(),
        };
        let result = &result;
        let head: StreamedResponseEnvelope<'_> = envelope_head(result)?;
        let mut out = String::new();
        wire::write_response_envelope(&mut out, head, |out| {
            let reported = wire::reported_row_count(&result.header.columns, &result.rows);
            for index in 0..reported {
                let row = query_result_row_to_cypher(result, index);
                let json = wire::row_to_wire_json(&result.header.columns, &row).to_string();
                // The row and, past the first, its comma.
                growth.ensure(out, out.len() + 1 + json.len())?;
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&json);
            }
            Ok::<(), Error>(())
        })?;
        Ok(out)
    })
}

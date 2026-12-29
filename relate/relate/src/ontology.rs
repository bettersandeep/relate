//! ADR-0120 store integration: the ontology document as store-level
//! facade state, and the commit/open/checkpoint wiring the
//! `db.ontology.*` procedures (ADR-0227, on main's document shapes per
//! ADR-0364) call into.
//!
//! The document is the source of truth and is kept verbatim; no
//! `system_ontologies` graph is derived from it (ADR-0229 §3) — the
//! namespace is hidden (ADR-0830), and the document is reachable only
//! through the procedures.

use relate_core::atomic64::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock, RwLock};

use relate_executor::{ExecGraph, OntologyOp, RedoOp};
use relate_ontology::OntologyToolCatalog;
use relate_storage::Wal;

use crate::commit::try_wal_commit;
use crate::commit_timing::CommitTiming;
use crate::{CancelToken, Database, Error, Result, Shared};

/// The database every stored ontology belongs to (ADR-0121 §2).
const ONTOLOGY_DATABASE: &str = "neo4j";

struct DocumentCache {
    doc: Arc<str>,
    /// Memoized catalog resolution outcome (`Ok(catalog)` or the ADR-0667
    /// stored-document message) so repeated readers parse the stored bytes at
    /// most once.
    catalog: OnceLock<std::result::Result<Arc<OntologyToolCatalog>, String>>,
}

impl DocumentCache {
    fn from_doc(doc: Option<String>) -> Option<Arc<Self>> {
        doc.map(|doc| {
            Arc::new(Self {
                doc: Arc::from(doc),
                catalog: OnceLock::new(),
            })
        })
    }
}

/// The store's ontology document slot (ADR-0120 §1, ADR-0912): the verbatim
/// document and its lazily cached [`OntologyToolCatalog`] live together inside
/// one `Option<Arc<DocumentCache>>` behind a single `RwLock`, while `revision`
/// is a monotonic document-change counter bumped whenever a committed set,
/// drop, or follower reload installs a different document (re-setting identical
/// bytes or dropping when already absent is a no-op that preserves the cached
/// catalog and revision). Lock poisoning is recovered in place because doc and
/// cached catalog always swap together under the write lock.
pub(crate) struct OntologySlot {
    state: RwLock<Option<Arc<DocumentCache>>>,
    revision: AtomicU64,
}

impl OntologySlot {
    pub(crate) fn new(doc: Option<String>) -> Self {
        Self {
            state: RwLock::new(DocumentCache::from_doc(doc)),
            revision: AtomicU64::new(0),
        }
    }

    /// Snapshot the current document cache handle (a cheap `Arc` clone).
    fn cache(&self) -> Option<Arc<DocumentCache>> {
        self.state.read().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// The current document handle (a cheap `Arc` clone).
    pub(crate) fn get(&self) -> Option<Arc<str>> {
        self.cache().map(|cache| Arc::clone(&cache.doc))
    }

    /// Record a committed ontology document state (ADR-0120 §1). Called
    /// from the commit pipeline after the record is durable and applied,
    /// and from the open path with the loaded state. When `doc` matches the
    /// currently installed document (including `None == None`), returns
    /// without swapping the cached catalog or bumping `revision`.
    pub(crate) fn set(&self, doc: Option<String>) {
        let mut guard = self.state.write().unwrap_or_else(|p| p.into_inner());
        if guard.as_ref().map(|cache| cache.doc.as_ref()) == doc.as_deref() {
            return;
        }
        *guard = DocumentCache::from_doc(doc);
        self.revision.fetch_add(1, Ordering::Release);
    }

    pub(crate) fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    /// Resolve and memoize the [`OntologyToolCatalog`] for the currently
    /// stored document. A stored-bytes decode or validation failure uses the
    /// same ADR-0667 stored-document class (`Error::procedure_call` +
    /// [`relate_ontology::OntologyError::stored_document_message`]) as
    /// `db.ontology.get` / `db.ontology.apply` (distinct from open's
    /// `validate_stored_document`, which reports syntax corruption as
    /// `Error::internal`).
    pub(crate) fn tool_catalog(&self) -> Result<Arc<OntologyToolCatalog>> {
        let Some(cache) = self.cache() else {
            return Ok(Arc::new(OntologyToolCatalog::default()));
        };
        cache
            .catalog
            .get_or_init(|| {
                relate_ontology::parse_stored_ontology_document(cache.doc.as_bytes())
                    .map(|model| Arc::new(OntologyToolCatalog::from_model(&model)))
                    .map_err(|err| err.stored_document_message())
            })
            .clone()
            .map_err(Error::procedure_call)
    }
}

/// The committed-source flag (ADR-0649 as re-cut by ADR-0719): the
/// set/drop refusal follows the committed source's **presence** — the
/// file is the schema's source even while its document state is not
/// installed, so no procedure or facade path swaps a document in beside
/// it. Set when the store the handle serves carries a committed schema,
/// cleared when a follow reload reads none. The document slot itself is
/// never written here: it installs together with the WAL's segment-magic
/// flag ([`install_ontology_state`] on a reload, `Shared::new` on open),
/// from [`crate::committed::installed_document`].
pub(crate) fn set_committed_source(shared: &Shared, present: bool) {
    shared.committed_ontology.store(present, Ordering::Release);
}

/// The set/drop refusal the commit preflight consults: a store whose
/// ontology document comes from a committed file does not accept
/// procedure- or API-sourced document swaps. The flag's whole
/// protocol lives in this module — the Acquire load here pairs the
/// Release store in [`set_committed_source`].
pub(crate) fn refuse_ontology_swap(shared: &Shared) -> Result<()> {
    if shared.committed_ontology.load(Ordering::Acquire) {
        // A statement-level semantic rejection (the authored class, the
        // write-policy twin of read-only's) — never a storage failure.
        return Err(relate_core::ce_messages::committed_ontology_immutable());
    }
    Ok(())
}

impl Database {
    /// The store's current ontology document, verbatim as it was committed
    /// (ADR-0120 §1, ADR-0227). `None` when the store holds no ontology.
    /// Store-level state shared by every namespace; `db.ontology.get` and
    /// the checkpoint path read it here.
    #[doc(hidden)]
    pub fn ontology_document(&self) -> Result<Option<String>> {
        let _read = self.inner.read_guard()?;
        Ok(self.inner.ontology.get().map(|doc| doc.to_string()))
    }

    /// Resolved [`OntologyToolCatalog`] extracted from the store's committed
    /// ontology document (empty when no ontology is stored).
    ///
    /// ```
    /// use relate::Database;
    ///
    /// let db = Database::open(":memory:").unwrap();
    /// let catalog = db.ontology_tool_catalog().unwrap();
    /// assert!(catalog.is_empty());
    /// ```
    pub fn ontology_tool_catalog(&self) -> Result<Arc<OntologyToolCatalog>> {
        let _read = self.inner.read_guard()?;
        self.inner.ontology.tool_catalog()
    }

    /// Monotonically increasing revision bumped whenever a committed
    /// `db.ontology.set`, `db.ontology.drop`, direct facade set/drop, or
    /// follower reload changes the stored ontology document (identical re-sets
    /// and redundant drops leave the revision unchanged).
    ///
    /// ```
    /// use relate::Database;
    ///
    /// let db = Database::open(":memory:").unwrap();
    /// assert_eq!(db.ontology_revision(), 0);
    /// ```
    pub fn ontology_revision(&self) -> u64 {
        self.inner.ontology.revision()
    }

    /// Validate `document` and commit it as the store's ontology for
    /// `neo4j` (ADR-0120 §3, ADR-0227), replacing any current one. The
    /// `db.ontology.set` procedure does NOT call here: it pushes the same
    /// [`RedoOp::OntologySet`] into the statement's write overlay and the
    /// group-commit pipeline converges both paths in
    /// [`prepare_committed`]/[`install_committed`] (the procedure's
    /// no-mixed-writes statement rule is a compile-time gate and its
    /// transaction mixing rule an admission gate in
    /// `Connection::gates_classify_under_guard`, ADR-0667). After the
    /// commit is durable and applied, the stored document and the WAL's
    /// `MDBWAL04` segment-magic state are updated atomically with the
    /// commit (ADR-0120 §2/§4).
    ///
    /// The document is validated before any WAL write; an invalid
    /// document is a semantic error naming the violated rule.
    #[doc(hidden)]
    pub fn commit_ontology_set(&self, document: String) -> Result<()> {
        validate_ontology_document(&document)?;
        self.commit_ontology_op(RedoOp::OntologySet {
            database: ONTOLOGY_DATABASE.to_string(),
            spec: document,
        })
    }

    /// Drop the store's ontology (ADR-0120 §3, ADR-0227). Like
    /// [`Self::commit_ontology_set`], this is the direct facade; the
    /// `db.ontology.drop` procedure reaches the same commit pipeline
    /// through the statement's redo. After the commit, the document
    /// state is cleared and new WAL segments are `MDBWAL03` again.
    #[doc(hidden)]
    pub fn commit_ontology_drop(&self) -> Result<()> {
        self.commit_ontology_op(RedoOp::OntologyDrop {
            database: ONTOLOGY_DATABASE.to_string(),
        })
    }

    /// One store-level ontology op through the group-commit pipeline
    /// (auto-commit: the op is the whole record). The post-commit state
    /// update — document, segment-magic flag — runs inside
    /// [`crate::commit::commit_preflighted`], before the publication
    /// boundary opens, so no checkpoint can publish or recycle past the
    /// commit without seeing it. Like every local commit it passes the
    /// store's commit gate (ADR-0837 §1): entered before the state is
    /// read, held through the append — the op writes no node or
    /// relationship, so the state it leaves is the state it reads.
    fn commit_ontology_op(&self, op: RedoOp) -> Result<()> {
        let shared = &self.inner;
        let ticket = shared.commit_gate.enter(&CancelToken::new())?;
        let txn_id = shared.next_txn_id.fetch_add(1, Ordering::SeqCst);
        // The commit timestamp and the gate's view under the publication
        // read guard the `GraphCell` read contract requires (ADR-0137),
        // scoped to the admission and released before `try_wal_commit`
        // (whose flush takes the publication WRITE lock; the
        // `commit_optimistic` scoped-guard rule, commit.rs). Every graph
        // read inside the commit pipeline itself runs under that
        // write-side publication boundary.
        let (snapshot_ts, redo) = {
            let read = shared.read_guard()?;
            let pin = shared.graph.pin_now(&read)?;
            let snapshot_ts = pin.ts();
            let view = ExecGraph::read_at(shared.graph.get(&pin), snapshot_ts);
            (
                snapshot_ts,
                ticket.admit(shared, &pin, &view, snapshot_ts, vec![op])?,
            )
        };
        try_wal_commit(
            shared,
            snapshot_ts,
            txn_id,
            redo,
            CommitTiming::default(),
            None,
        )?;
        Ok(())
    }
}

/// Entry-point validation for [`Database::commit_ontology_set`]: the
/// document parses against main's vendored schema — the exact-URI gate
/// plus the structural validation of ADR-0364 §1/§2 (the set-time policy
/// of ADR-0364 §4). Semantic errors name the violated rule for the
/// procedure caller. (ADR-0229 §3: only the derived-graph build check is
/// gone; no graph is derived from a set.)
fn validate_ontology_document(doc: &str) -> Result<()> {
    let model = relate_ontology::parse_ontology_document(doc.as_bytes())
        .map_err(|err| Error::semantic(err.to_string()))?;
    relate_ontology::validate_tool_names(&model)
        .map_err(|err| Error::argument_error(err.to_string()))?;
    Ok(())
}

/// Screen a document the open path folded out of a snapshot or the WAL
/// (ADR-0120 §1). ADR-0364 §4 makes the version gate and structural
/// validation a `set`-time policy, not a property of documents at rest:
/// open keeps only the syntax/value-model screen (UTF-8, one document,
/// the JSON-equivalent value model, the depth cap), so a pre-bump
/// document is expected here and opens. A failure is therefore a corrupt
/// stored record — syntactically broken, not merely from an older spec —
/// which open must surface instead of deferring to the first
/// `db.ontology.get`/`apply` that touches it.
pub(crate) fn validate_stored_document(doc: Option<&str>) -> Result<()> {
    // A store with no document is trivially valid — the `None` policy lives
    // here, so no caller carries its own `if let` guard.
    let Some(doc) = doc else {
        return Ok(());
    };
    relate_ontology::parse_document_value(doc.as_bytes())
        .map_err(|err| Error::internal(format!("stored ontology document: {err}")))?;
    Ok(())
}

/// The ontology outcome of one accepted commit group: the last ontology
/// op in commit order wins (ADR-0120 §3). `doc` is the verbatim document
/// (`None` for a drop) — the sole stored source of truth (ADR-0229 §3);
/// no graph is derived from it.
pub(crate) struct CommittedOntology {
    doc: Option<String>,
}

/// Scan one group's accepted records for ontology ops (the last one wins,
/// ADR-0120 §3). Runs in [`crate::commit::commit_preflighted`] before the
/// first append. Infallible: every fallible check happens elsewhere — the
/// document was validated at set time, before the redo was pushed
/// (`validate_ontology_document` here, `validate_document` in the
/// executor's procedure path), and the 16 MiB envelope is the WAL
/// preflight's `RedoOp` validation (ADR-0120 §3). Nothing is built from
/// the document (ADR-0229 §3), so there is nothing left to fail here.
pub(crate) fn prepare_committed<'a>(
    records: impl IntoIterator<Item = &'a [RedoOp]>,
) -> Option<CommittedOntology> {
    let last = records
        .into_iter()
        .flat_map(|ops| ops.iter())
        .filter_map(RedoOp::ontology_op)
        .last();
    let doc = match last {
        Some(OntologyOp::Set(spec)) => Some(spec.to_string()),
        Some(OntologyOp::Drop) => None,
        None => return None,
    };
    Some(CommittedOntology { doc })
}

/// Install a committed ontology outcome on the store: the verbatim
/// document state and the WAL segment-magic flag (ADR-0120 §4) — after
/// the record is durable and applied. Runs under the commit's WAL mutex
/// and publication boundary, before any checkpoint can be scheduled, so a
/// checkpoint always observes the committed document. Infallible: every
/// fallible step happened before the record was ever accepted.
pub(crate) fn install_committed(shared: &Shared, wal: &mut Wal, committed: CommittedOntology) {
    install_ontology_state(shared, wal, committed.doc);
}

/// The one step that installs the store-level ontology state: the verbatim
/// document and the WAL's `ontology_held` segment-magic flag (ADR-0120
/// §4). Every path that changes the state — the commit pipeline and a
/// Follow-mode gap reload — takes it, so the two halves cannot drift.
pub(crate) fn install_ontology_state(shared: &Shared, wal: &mut Wal, doc: Option<String>) {
    let held = doc.is_some();
    shared.ontology.set(doc);
    wal.set_ontology_held(held);
}

//! The store's commit gate (ADR-0837 §1): always present on
//! [`Shared`], inert on every store but a folder store whose codec
//! refuses at commit. On such a store every local commit enters it
//! before it reads the state it writes over — taking the store's turn,
//! which serializes the store's commits from there through the WAL
//! append, so the state the gate checks is exactly the state that lands
//! — and is admitted through its ticket before the append: the codec
//! judges what the commits since the last checkpoint leave of the nodes
//! they wrote, this one's included, a refusal failing the commit with
//! nothing written. The WAL append takes only admitted redo, so no
//! writer reaches the WAL without passing the gate, and records the
//! nodes an admitted commit wrote once it landed. The folder's file I/O
//! (the check's reads against a checkpoint's apply) is the storage
//! folder state's own lock ([`relate_storage::FolderOpen`]); the turn
//! only orders commits. The pending set a check judges grows with the
//! writes until a checkpoint prunes it, so a commit that leaves more
//! than [`PENDING_CHECKPOINT_NODES`] pending asks for one, and the
//! check charges the copies it reads to the workspace budget (ADR-0463).
//! A replicated record applies unchecked — its source admitted it — but
//! takes the turn and records its nodes like a local commit. (The open's and every reload's check of the loaded files
//! is the load phase's own, [`crate::check_loaded_folder`].)

use std::collections::BTreeSet;
use std::sync::Arc;

use relate_core::tokens::WorkspaceCharge;
use relate_core::{CancellableGuard, CancellableLock, OnPanic};
use relate_executor::{ExecGraph, RedoOp, SnapshotPin};
use relate_ir::Direction;
use relate_storage::{FolderOpen, FolderTouch, PendingWrites, StoreTarget};

use super::group::GroupBatchCommit;
use crate::{CancelToken, Error, Result, Shared};

/// How many nodes may stay pending past a landed commit before it asks
/// for a checkpoint: every check re-sends the whole pending set, so the
/// set is bounded by checkpoints, not left to grow with the interval.
pub(crate) const PENDING_CHECKPOINT_NODES: usize = 1024;

/// One relationship id's charge in the check's id set: the id and the
/// set's per-entry slot estimate.
const REL_ID_ENTRY_BYTES: u64 = (std::mem::size_of::<i64>() + 32) as u64;

/// The store's commit gate: a commit-checked folder store's turn and
/// open, or inert on every other store.
pub(crate) enum CommitGate {
    Folder {
        turn: Arc<CancellableLock>,
        open: FolderOpen,
    },
    Inert,
}

/// A held turn, released on drop — a panicking holder releases it too:
/// a commit that panicked wrote nothing the next one could misread.
/// Owned, so a commit's turn can cross to the worker that flushes it.
pub(crate) struct FolderTurn {
    _held: CancellableGuard<Arc<CancellableLock>>,
}

impl CommitGate {
    /// The gate of `store`: a folder store's whose codec checks commits,
    /// or the inert one — a store whose codec is total or refuses only at
    /// checkpoint commits unchecked.
    pub(crate) fn of(store: &StoreTarget) -> Self {
        match store.folder() {
            Some(open) if open.checks_commits() => Self::Folder {
                turn: Arc::new(CancellableLock::new(OnPanic::Release)),
                open: open.clone(),
            },
            _ => Self::Inert,
        }
    }

    /// Enter the gate for one commit, before the commit reads the state
    /// it writes over: on a checked folder store, wait for the store's
    /// turn under `cancel` — the statement's cancellation and its
    /// deadline.
    pub(crate) fn enter(&self, cancel: &CancelToken) -> Result<CommitTicket> {
        Ok(match self {
            Self::Folder { turn, open } => CommitTicket::Folder {
                turn: FolderTurn {
                    _held: CancellableLock::acquire(Arc::clone(turn), Some(cancel))?,
                },
                cancel: cancel.clone(),
                open: open.clone(),
            },
            Self::Inert => CommitTicket::Inert,
        })
    }

    /// Whether the gate checks commits: a folder store whose codec
    /// refuses at commit (ADR-0837 §1). Such a store admits no pipelined
    /// write batch (ADR-0642) — a batch's statements answer SUCCESS
    /// before their one commit, so each commits, refused or not, before
    /// its own answer.
    pub(crate) fn checks(&self) -> bool {
        matches!(self, Self::Folder { .. })
    }

    /// Enter the gate for a replicated record `ops`
    /// ([`super::commit_replicated`]). Replicas apply without checking —
    /// the record was admitted on its source, as its uniqueness was
    /// (ADR-0439) — but on a checked folder store the record takes the
    /// store's turn, so the state it lands over and the pending set it
    /// extends are the ones the local commits' checks read, and records
    /// the nodes it writes once it lands: the next local commit's check
    /// judges them. The replica path carries no cancellation, so the wait
    /// for the turn blocks. `None` on every other store.
    pub(crate) fn enter_replicated(
        &self,
        shared: &Shared,
        ops: &[RedoOp],
    ) -> Result<Option<ReplicaLanding>> {
        let Self::Folder { turn, open } = self else {
            return Ok(None);
        };
        let held = FolderTurn {
            _held: CancellableLock::acquire(Arc::clone(turn), None)?,
        };
        // The ends the record's relationship writes touch, read over the
        // live graph under the publication read guard the cell requires
        // (ADR-0137) — taken after the turn, as a local commit's pin is.
        let touch = {
            let read = shared.read_guard()?;
            let graph = shared.graph.get(&read);
            let base = ExecGraph::read_at(graph, graph.commit_ts());
            FolderTouch::of(ops, |id| base.rel_ends(id))?
        };
        Ok(Some(ReplicaLanding {
            turn: held,
            open: open.clone(),
            touch,
        }))
    }
}

/// A replicated record's pass through a checked folder store's gate: the
/// held turn, and the nodes the record writes.
pub(crate) struct ReplicaLanding {
    turn: FolderTurn,
    open: FolderOpen,
    touch: FolderTouch,
}

impl ReplicaLanding {
    /// Record the record's nodes once it landed at `commit_ts`, under the
    /// turn it holds ([`record_landed`]), the turn released after.
    pub(crate) fn landed(self, commit_ts: u64) -> bool {
        record_landed(&self.turn, &self.open, &self.touch, commit_ts)
    }
}

/// One commit's pass through the gate, held from before the commit reads
/// the state it writes over through its WAL append: a checked folder
/// store's turn, or the inert gate's.
pub(crate) enum CommitTicket {
    /// The held turn, released when the ticket drops, the commit's token
    /// the check's wait for the folder's I/O polls, and the store's
    /// folder open.
    Folder {
        turn: FolderTurn,
        cancel: CancelToken,
        open: FolderOpen,
    },
    Inert,
}

/// Redo the gate admitted — the one form
/// [`try_wal_commit`](super::try_wal_commit) takes — with, on a checked
/// folder store, the nodes it writes, recorded once it lands. It borrows
/// the ticket that admitted it (`'t`), so the append and the pending
/// record it carries run only while that ticket holds the store's turn.
pub(crate) struct AdmittedRedo<'t> {
    ops: Vec<RedoOp>,
    landing: Option<FolderLanding<'t>>,
}

/// The nodes an admitted commit writes, the folder open that records them
/// once the commit landed, and the turn the admitting ticket holds.
pub(super) struct FolderLanding<'t> {
    held: &'t FolderTurn,
    open: &'t FolderOpen,
    touch: FolderTouch,
}

impl FolderLanding<'_> {
    /// Record the commit's nodes once it landed at `commit_ts`
    /// ([`record_landed`]).
    pub(super) fn landed(self, commit_ts: u64) -> bool {
        record_landed(self.held, self.open, &self.touch, commit_ts)
    }
}

/// Record the nodes `touch` names as pending at `commit_ts`, under the
/// store's turn (`_held`, the proof the caller holds it): the pending set
/// the next check reads moves only with the turn. Whether the set now
/// passes [`PENDING_CHECKPOINT_NODES`], so the commit asks for a
/// checkpoint.
fn record_landed(
    _held: &FolderTurn,
    open: &FolderOpen,
    touch: &FolderTouch,
    commit_ts: u64,
) -> bool {
    open.record(touch, commit_ts) > PENDING_CHECKPOINT_NODES
}

impl CommitTicket {
    /// Admit `ops`, written over the state at `snapshot_ts`, with `view`
    /// showing the store's state once they land. On a checked folder
    /// store a commit that writes a node or relationship is checked
    /// against the codec — one writing neither (an ontology or schema op,
    /// or no op at all) has nothing to check — and a commit whose
    /// snapshot another commit landed past (one
    /// that read its state before it entered the gate) is a retryable
    /// conflict, since the state `view` shows is then not the state that
    /// lands. The live graph is read under the caller's snapshot pin of
    /// it (`_pinned`, the proof): a reload's swap waits out every pin
    /// (ADR-0137), so the graph it reads is the one the commit wrote over.
    pub(crate) fn admit(
        &self,
        shared: &Shared,
        pinned: &SnapshotPin<'_>,
        view: &ExecGraph<'_>,
        snapshot_ts: u64,
        ops: Vec<RedoOp>,
    ) -> Result<AdmittedRedo<'_>> {
        let Self::Folder { turn, cancel, open } = self else {
            return Ok(AdmittedRedo::ungated(ops));
        };
        let graph = shared.graph.get(pinned);
        let base = ExecGraph::read_at(graph, snapshot_ts);
        let touch = FolderTouch::of(&ops, |id| base.rel_ends(id))?;
        if touch.nodes().next().is_none() {
            return Ok(AdmittedRedo::ungated(ops));
        }
        // A read-only or draining handle (an ephemeral open among them,
        // whose durable source was released) refuses the write before
        // running the folder check against it.
        crate::ensure_writable(shared)?;
        if graph.commit_ts() != snapshot_ts {
            return Err(Error::conflict());
        }
        let pending = open.pending_with(&touch);
        check_pending(turn, cancel, &shared.store, view, &pending)?;
        Ok(AdmittedRedo {
            ops,
            landing: Some(FolderLanding {
                held: turn,
                open,
                touch,
            }),
        })
    }
}

/// Check the nodes written since the last checkpoint — `pending`, this
/// commit's included — as `view` shows them once the commit lands: the
/// live ones with every relationship at them, and the ids of the gone
/// ones, against the folder codec, writing nothing, under the store's
/// turn (`_held`, the proof the caller holds it); the wait for the
/// folder's I/O stops on `cancel`. Everything the check holds is charged
/// to the workspace budget (ADR-0463) as it is read: the copies, the
/// delta the host builds from them at the same logical size, the set of
/// relationship ids at the pending nodes, and the folder files the host
/// reads for the codec.
fn check_pending(
    _held: &FolderTurn,
    cancel: &CancelToken,
    store: &StoreTarget,
    view: &ExecGraph<'_>,
    pending: &BTreeSet<i64>,
) -> Result<()> {
    let mut charge = WorkspaceCharge::empty();
    let mut nodes = Vec::new();
    let mut deleted = Vec::new();
    for &id in pending {
        match view.node(id) {
            Some(node) => {
                charge.grow(2 * node.logical_bytes())?;
                nodes.push(node);
            }
            None => deleted.push(id),
        }
    }
    let mut rel_ids = BTreeSet::new();
    for node in &nodes {
        for id in view.neighbors(node.id, Direction::Both) {
            if rel_ids.insert(id) {
                charge.grow(REL_ID_ENTRY_BYTES)?;
            }
        }
    }
    let mut rels = Vec::with_capacity(rel_ids.len());
    for id in rel_ids {
        let rel = view.rel(id).ok_or_else(|| {
            Error::internal(format!("relationship {id} is adjacent but unreadable"))
        })?;
        charge.grow(2 * rel.logical_bytes())?;
        rels.push(rel);
    }
    relate_storage::check_folder_commit(
        store,
        &PendingWrites {
            nodes: &nodes,
            rels: &rels,
            deleted: &deleted,
        },
        cancel,
        &mut charge,
    )
}

impl<'t> AdmittedRedo<'t> {
    fn ungated(ops: Vec<RedoOp>) -> Self {
        Self { ops, landing: None }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    pub(super) fn into_parts(self) -> (Vec<RedoOp>, Option<FolderLanding<'t>>) {
        (self.ops, self.landing)
    }

    /// Redo a test hands the WAL append without a gate.
    #[cfg(test)]
    pub(crate) fn unchecked(ops: Vec<RedoOp>) -> Self {
        Self::ungated(ops)
    }
}

/// The ADR-0210 batch-commit sink as the executor sees it: each batch
/// admitted through the statement's ticket over the statement's view —
/// its writes over the previous batch's commit — then committed.
pub(super) struct AdmittingBatch<'a> {
    pub(super) sink: &'a GroupBatchCommit,
    pub(super) ticket: &'a CommitTicket,
    /// The statement's snapshot pin, held across every batch.
    pub(super) pin: &'a SnapshotPin<'a>,
    pub(super) view: &'a ExecGraph<'a>,
}

impl relate_executor::BatchCommit for AdmittingBatch<'_> {
    fn commit_batch(&self, ops: Vec<RedoOp>, snapshot_ts: u64) -> Result<u64> {
        let redo = self
            .ticket
            .admit(&self.sink.shared, self.pin, self.view, snapshot_ts, ops)?;
        self.sink.commit(redo, snapshot_ts)
    }
}

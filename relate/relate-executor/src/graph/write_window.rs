//! The write window (ADR-0015 / ADR-0665): `begin_write` opens it,
//! `commit_write` publishes after the WAL fsync, `abort_write` rolls the
//! window's versions back, and the commit-time reclaim of unpinned
//! relationship deletes (ADR-0850) rides the publish. Split out of
//! `graph/mod.rs` — the one lifecycle, its redo buffer, and its reclaim
//! in one place.

use super::*;

const NO_ACTIVE_WRITE: u64 = u64::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(in crate::graph) enum RestoreGate {
    Open,
    Closed,
}

#[derive(Debug)]
pub(in crate::graph) enum RedoMode {
    Recording(Vec<RedoOp>),
    Replaying,
}

#[derive(Debug, Default)]
pub(in crate::graph) enum WritePhase {
    #[default]
    Restoring,
    Idle,
    Writing {
        write_ts: u64,
        redo: RedoMode,
        return_to: RestoreGate,
    },
}

pub(super) struct CommitPayload {
    pub(super) commit_ts: u64,
    pub(super) deleted_rels: Vec<RelId>,
    pub(super) touched_nodes: Vec<NodeId>,
    pub(super) touched_rels: Vec<RelId>,
}

impl WritePhase {
    pub(super) fn check_restoring(&self) -> Result<()> {
        match self {
            Self::Restoring => Ok(()),
            Self::Writing { .. } => Err(relate_core::Error::storage(
                "checkpoint restore while a write is open",
            )),
            Self::Idle => Err(relate_core::Error::storage(
                "checkpoint restore into a graph with committed writes",
            )),
        }
    }

    pub(super) fn close_restoring(&mut self) {
        if matches!(self, Self::Restoring) {
            *self = Self::Idle;
        }
    }

    pub(super) fn begin_write(&mut self, write_ts: u64) -> Result<()> {
        if write_ts == NO_ACTIVE_WRITE {
            return Err(relate_core::Error::execution("write timestamp exhausted"));
        }
        let return_to = match *self {
            Self::Restoring => RestoreGate::Open,
            Self::Idle => RestoreGate::Closed,
            Self::Writing { .. } => {
                return Err(relate_core::Error::execution("write window already open"));
            }
        };
        *self = Self::Writing {
            write_ts,
            redo: RedoMode::Recording(Vec::new()),
            return_to,
        };
        Ok(())
    }

    pub(super) fn begin_replay(&mut self, commit_ts: u64) -> Result<()> {
        if commit_ts == NO_ACTIVE_WRITE {
            return Err(relate_core::Error::execution("write timestamp exhausted"));
        }
        let return_to = match *self {
            Self::Restoring => RestoreGate::Open,
            Self::Idle => RestoreGate::Closed,
            Self::Writing { return_to, .. } => return_to,
        };
        *self = Self::Writing {
            write_ts: commit_ts,
            redo: RedoMode::Replaying,
            return_to,
        };
        Ok(())
    }

    pub(super) fn finish_commit(&mut self) {
        *self = Self::Idle;
    }

    pub(super) fn finish_abort(&mut self) {
        if let Self::Writing { return_to, .. } = *self {
            *self = match return_to {
                RestoreGate::Open => Self::Restoring,
                RestoreGate::Closed => Self::Idle,
            };
        }
    }

    pub(super) fn recording_ops(&self) -> Option<&[RedoOp]> {
        match self {
            Self::Writing {
                redo: RedoMode::Recording(ops),
                ..
            } => Some(ops.as_slice()),
            Self::Restoring
            | Self::Idle
            | Self::Writing {
                redo: RedoMode::Replaying,
                ..
            } => None,
        }
    }

    pub(super) fn recording_ops_mut(&mut self) -> Option<&mut Vec<RedoOp>> {
        match self {
            Self::Writing {
                redo: RedoMode::Recording(ops),
                ..
            } => Some(ops),
            Self::Restoring
            | Self::Idle
            | Self::Writing {
                redo: RedoMode::Replaying,
                ..
            } => None,
        }
    }

    pub(super) fn is_recording(&self) -> bool {
        self.recording_ops().is_some()
    }

    pub(super) fn push_redo(&mut self, op: RedoOp) {
        if let Some(ops) = self.recording_ops_mut() {
            ops.push(op);
        }
    }

    pub(super) fn take_redo(&mut self) -> Vec<RedoOp> {
        self.recording_ops_mut()
            .map(std::mem::take)
            .unwrap_or_default()
    }

    pub(super) fn commit_touched(&self) -> (Vec<RelId>, Vec<NodeId>, Vec<RelId>) {
        use crate::redo::WriteTarget;
        let mut deleted_rels = Vec::new();
        let mut touched_nodes = Vec::new();
        let mut touched_rels = Vec::new();
        for op in self.recording_ops().into_iter().flatten() {
            match op.write_target() {
                WriteTarget::DeletedNode(id) | WriteTarget::MutatedNode(id) => {
                    touched_nodes.push(id);
                }
                WriteTarget::DeletedRel(id) => {
                    deleted_rels.push(id);
                    touched_rels.push(id);
                }
                WriteTarget::MutatedRel(id) => touched_rels.push(id),
                WriteTarget::CreatedNode(_)
                | WriteTarget::CreatedRel { .. }
                | WriteTarget::CreateIndex { .. }
                | WriteTarget::DropIndex { .. }
                | WriteTarget::CreateConstraint { .. }
                | WriteTarget::DropConstraint { .. }
                | WriteTarget::CatalogMeta
                | WriteTarget::PullIdentity
                | WriteTarget::Ontology => {}
            }
        }
        (deleted_rels, touched_nodes, touched_rels)
    }

    #[cfg(test)]
    pub(super) fn is_writing(&self) -> bool {
        matches!(self, Self::Writing { .. })
    }

    #[cfg(test)]
    pub(super) fn pending_redo_snapshot(&self) -> Vec<RedoOp> {
        self.recording_ops().unwrap_or(&[]).to_vec()
    }
}

/// Synchronized holder for [`WritePhase`] and the lock-free active write
/// timestamp (`NO_ACTIVE_WRITE` when no write window is open).
#[derive(Debug)]
pub(in crate::graph) struct WriteWindow {
    phase: RwLock<WritePhase>,
    active_ts: AtomicU64,
}

impl Default for WriteWindow {
    fn default() -> Self {
        Self {
            phase: RwLock::new(WritePhase::Restoring),
            active_ts: AtomicU64::new(NO_ACTIVE_WRITE),
        }
    }
}

impl WriteWindow {
    pub(super) fn is_writing(&self) -> bool {
        self.active_ts.load(Ordering::Acquire) != NO_ACTIVE_WRITE
    }

    pub(super) fn active_write_ts(&self) -> Option<u64> {
        let ts = self.active_ts.load(Ordering::Acquire);
        (ts != NO_ACTIVE_WRITE).then_some(ts)
    }

    pub(super) fn check_restoring(&self) -> Result<()> {
        self.phase.read().unwrap().check_restoring()
    }

    pub(super) fn close_restoring(&self) {
        self.phase.write().unwrap().close_restoring();
    }

    pub(super) fn begin_write(&self, write_ts: u64) -> Result<()> {
        let mut phase = self.phase.write().unwrap();
        phase.begin_write(write_ts)?;
        self.active_ts.store(write_ts, Ordering::Release);
        Ok(())
    }

    pub(super) fn begin_replay(&self, commit_ts: u64) -> Result<()> {
        let mut phase = self.phase.write().unwrap();
        phase.begin_replay(commit_ts)?;
        self.active_ts.store(commit_ts, Ordering::Release);
        Ok(())
    }

    pub(super) fn finish_commit(&self) {
        let mut phase = self.phase.write().unwrap();
        phase.finish_commit();
        self.active_ts.store(NO_ACTIVE_WRITE, Ordering::Release);
    }

    pub(super) fn finish_abort(&self) {
        let mut phase = self.phase.write().unwrap();
        phase.finish_abort();
        self.active_ts.store(NO_ACTIVE_WRITE, Ordering::Release);
    }

    pub(super) fn is_recording(&self) -> bool {
        self.is_writing() && self.phase.read().unwrap().is_recording()
    }

    pub(super) fn push_redo(&self, op: RedoOp) {
        if self.is_writing() {
            self.phase.write().unwrap().push_redo(op);
        }
    }

    pub(super) fn take_redo(&self) -> Vec<RedoOp> {
        self.phase.write().unwrap().take_redo()
    }

    pub(super) fn commit_payload(&self) -> Option<CommitPayload> {
        let phase = self.phase.read().unwrap();
        let WritePhase::Writing { write_ts, .. } = *phase else {
            return None;
        };
        let (deleted_rels, touched_nodes, touched_rels) = phase.commit_touched();
        Some(CommitPayload {
            commit_ts: write_ts,
            deleted_rels,
            touched_nodes,
            touched_rels,
        })
    }

    #[cfg(test)]
    pub(super) fn pending_redo_snapshot(&self) -> Vec<RedoOp> {
        self.phase.read().unwrap().pending_redo_snapshot()
    }
}

impl Graph {
    /// Begin a write statement: versions get xmin = commit_ts+1 until publish.
    /// Returns `Execution` if the next timestamp is the unsupported sentinel.
    pub fn begin_write(&self) -> Result<()> {
        // `checked_add` catches the overflow; `begin_write_at` owns the
        // sentinel rejection.
        let ts = self
            .commit_ts()
            .checked_add(1)
            .ok_or_else(|| relate_core::Error::execution("write timestamp exhausted"))?;
        self.begin_write_at(ts)
    }

    /// Begin a write with an explicit txn id (ADR-0015 optimistic snapshot).
    /// Returns `Execution` if `write_ts` is the unsupported sentinel.
    pub fn begin_write_at(&self, write_ts: u64) -> Result<()> {
        self.write_window.begin_write(write_ts)?;
        self.used_bytes_current.store(false, Ordering::Release);
        self.write_epoch.fetch_add(1, Ordering::Release);
        self.reset_stats();
        Ok(())
    }

    pub(super) fn begin_replay(&self, commit_ts: u64) -> Result<()> {
        self.write_window.begin_replay(commit_ts)?;
        self.used_bytes_current.store(false, Ordering::Release);
        self.write_epoch.fetch_add(1, Ordering::Release);
        Ok(())
    }

    pub fn pending_commit_ts(&self) -> u64 {
        self.write_window
            .active_write_ts()
            .unwrap_or_else(|| self.commit_ts())
    }

    pub fn take_redo(&self) -> Vec<RedoOp> {
        self.write_window.take_redo()
    }

    #[cfg(test)]
    pub(super) fn pending_redo_snapshot(&self) -> Vec<RedoOp> {
        self.write_window.pending_redo_snapshot()
    }

    /// The write window's one close: publish `commit_ts`, feed the
    /// attached store the rows this commit changed, then the shared
    /// window end — a graph that took a write is live, whatever shape its
    /// version chains hold.
    pub(super) fn end_write(&self, commit_ts: u64) {
        // ADR-0665's feed ordering: the store's delta holds the
        // publication's rows BEFORE a reader can resolve ts = commit_ts.
        // Storing published_ts first opened a window where a reader
        // resolved the new ts and the store — whose delta was still
        // empty — answered point reads from its pre-commit columns
        // beside the compact records' committed rows: a torn row. The
        // feed's materialization reads the write window's own rows at
        // the passed ts, never published_ts, so this order is the one
        // both halves agree on; a reader at an older ts ignores the
        // newer delta version, exactly as before.
        self.publish_to_prop_store(commit_ts);
        self.set_commit_ts(commit_ts);
        self.write_window.finish_commit();
    }

    /// Publish after WAL fsync.
    pub fn commit_write(&self) {
        // ADR-0850: this commit's relationship deletes, read off the redo
        // buffer before the window's close clears it — reclaimed below
        // once no pinned snapshot can see them. The apply path collects
        // its own (its redo recorder is off) and reclaims at its tail.
        let Some(CommitPayload {
            commit_ts,
            deleted_rels,
            touched_nodes,
            touched_rels,
        }) = self.write_window.commit_payload()
        else {
            return;
        };
        self.end_write(commit_ts);
        self.reclaim_commit_tail(
            &deleted_rels,
            super::reclaim::TouchedEntities {
                commit_ts,
                nodes: &touched_nodes,
                rels: &touched_rels,
            },
        );
    }

    pub fn abort_write(&self) {
        self.abort_write_at(self.pending_commit_ts());
    }

    pub(super) fn abort_write_at(&self, ts: u64) {
        self.used_bytes_current.store(false, Ordering::Release);
        self.nodes.retain(|_, vers| vers.abort(ts));
        self.rels.retain(|_, vers| vers.abort(ts));
        // An aborted write never reaches the attached store's feed.
        self.attached_store.clear();
        // `rebuild_indexes` below runs the single `recompute_used` pass once
        // adjacency, property counts, and constraint keys are all rebuilt.
        self.rebuild_adj_inner(false);
        // ADR-0864: the aborted window's ops moved the property counts too.
        self.rebuild_property_counts();
        self.rebuild_indexes();
        self.write_epoch.fetch_add(1, Ordering::Release);
        self.write_window.finish_abort();
    }
}

//! Shared commit preflight/apply pipeline for the group-commit leader
//! (`commit/group.rs`) and replicated apply (`commit.rs`): preflight, append,
//! durability barrier, ordered `apply_redo`, and `finish_applied_commit`.

use std::sync::{Arc, MutexGuard};

use relate_storage::Wal;

use super::records::Admitted;
use crate::checkpoint::Publication;
use crate::commit_timing::{CommitTimingBuf, TimingSink};
use crate::{DurabilityMode, Result, Shared};

/// What one preflighted commit group produced: the timing delta (empty when
/// `RELATE_COMMIT_TIMING` is off or the group was empty) and the last LSN the
/// group assigned — the pipeline is the one place that numbers the records, so
/// a caller that reports the LSN (the replicated path) reads it here instead
/// of pre-computing it.
pub(super) struct Committed {
    pub(super) timing: CommitTimingBuf,
    pub(super) last_lsn: u64,
}

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Copy)]
enum FaultPoint {
    AfterAppend,
    AfterSync(u64),
}

#[cfg(test)]
fn inject_fault(shared: &Shared, publication: &Publication<'_>, point: FaultPoint) -> Result<()> {
    use std::sync::atomic::Ordering;
    match point {
        FaultPoint::AfterAppend => {
            if shared.fail_after_append.swap(false, Ordering::SeqCst) {
                return Err(shared.poison(&crate::Error::io("injected post-append failure")));
            }
        }
        FaultPoint::AfterSync(first_ts) => {
            if shared.fail_after_sync.swap(false, Ordering::SeqCst) {
                // Simulate an unexpected graph change after validation: the
                // actual apply_redo call below must fail and take the real
                // poison branch.
                shared.graph.get(publication).apply_redo(vec![], first_ts)?;
            }
        }
    }
    Ok(())
}

#[cfg(not(test))]
fn inject_fault(
    _shared: &Shared,
    _publication: &Publication<'_>,
    _point: FaultPoint,
) -> Result<()> {
    Ok(())
}

/// Shared commit pipeline for the group-commit leader and replicated apply:
/// preflight, append, the durability barrier, the ordered `apply_redo`, and
/// `finish_applied_commit`. Runs under the caller's WAL mutex and publication
/// guard; any uncertain physical step poisons the shared state. An empty
/// admitted group is a no-op that returns the current `wal.lsn` and an empty
/// timing delta. Timing collection is owned by `timing`.
pub(super) fn commit_preflighted(
    shared: &Arc<Shared>,
    mut wal: MutexGuard<'_, Wal>,
    admitted: Vec<Admitted>,
    publication: Publication<'_>,
    mut timing: TimingSink,
) -> Result<Committed> {
    let Some(first) = admitted.first() else {
        return Ok(Committed {
            timing: CommitTimingBuf::default(),
            last_lsn: wal.lsn,
        });
    };
    let first_ts = first.record.commit_ts;
    // Split each admitted record into what the append consumes (its
    // timestamp and encoding) and what apply and timing keep, in one pass
    // over one source.
    let mut records = Vec::with_capacity(admitted.len());
    let mut accepted = Vec::with_capacity(admitted.len());
    for Admitted { record, encoded } in admitted {
        records.push(relate_write_local::AssignedRecord {
            commit_ts: record.commit_ts,
            encoded,
        });
        accepted.push(record);
    }
    shared
        .graph
        .get(&publication)
        .validate_redo_group_applicability(
            accepted.iter().map(|a| (a.ops.as_slice(), a.commit_ts)),
        )?;

    // ADR-0120 §2/§3: the group's store-level ontology outcome (the last
    // ontology op wins), scanned BEFORE the first append. Nothing is
    // derived from the document (ADR-0229 §3) and it was validated at set
    // time, before the redo was pushed, so this cannot fail; the 16 MiB
    // envelope below is the WAL preflight's own `RedoOp` validation.
    let ontology = crate::ontology::prepare_committed(accepted.iter().map(|a| a.ops.as_slice()));
    // ADR-0649's one set/drop gate: a store whose ontology document
    // comes from the committed schema file accepts no procedure- or
    // API-sourced swap — the file is the document's source. Checked
    // where every ontology op funnels, before any append.
    if ontology.is_some() {
        crate::ontology::refuse_ontology_swap(shared)?;
    }

    // Checkpoint admission was closed and any old worker fully drained before
    // the first frame. Keep the publication lock until every redo is applied.
    // Each record's encoding was made at admission; `append_assigned` stamps
    // the header and returns results in group order, so each record receives
    // its write cost by position.
    let appended = relate_write_local::append_assigned(&mut wal, records)
        .map_err(|cause| shared.poison(&cause))?;
    for (record, written) in accepted.iter_mut().zip(appended) {
        record.timing.encode_write_ns = written.encode_write_ns;
    }
    inject_fault(shared, &publication, FaultPoint::AfterAppend)?;

    // Full durability barriers once for the accepted group. Relaxed modes
    // acknowledge after apply: EverySecond's worker barriers the dirty WAL,
    // while Snapshot relies on a completed checkpoint. Rotation below adds no
    // second data-segment barrier: `sync` above already made the group's
    // records durable under the same WAL mutex.
    let synced = shared.resolved.durability_mode == DurabilityMode::Full;
    let sync_ns = if synced {
        wal.sync().map_err(|cause| shared.poison(&cause))?
    } else {
        0
    };
    inject_fault(shared, &publication, FaultPoint::AfterSync(first_ts))?;
    for a in accepted.iter_mut() {
        let t_apply = timing.mark();
        // `apply_redo_preflighted` consumes the ops: the WAL already encoded
        // them (admission encoded them, above), so apply moves them out instead
        // of cloning the property maps. `mem::take` leaves the entry in place
        // so timing can still read its other fields.
        let ops = std::mem::take(&mut a.ops);
        shared
            .graph
            .get(&publication)
            .apply_redo_preflighted(ops, a.commit_ts, a.pin)
            .map_err(|cause| shared.poison(&cause))?;
        timing.record(a.timing, sync_ns, t_apply);
    }
    // The ontology commit is durable and applied: update the store's
    // document state and the segment-magic flag now, under the still-held
    // WAL mutex and publication boundary, so no checkpoint can publish or
    // recycle past this commit without observing it (ADR-0120 §2/§4).
    if let Some(committed) = ontology {
        crate::ontology::install_committed(shared, &mut wal, committed);
    }
    // ADR-0503: the applied group is a new data state — every cached plan
    // is stale now. `finish_applied_commit`'s data-state publish (still
    // under this publication write boundary, so no admission can hold a
    // read guard across it) advances the stats generation with the
    // horizon; a read that planned before this group pinned its own
    // snapshot, exactly as before.
    // Rotation does not add another data-segment commit barrier: `sync` above
    // already made the group's records durable under the same WAL mutex.
    // `finish_applied_commit` releases the checkpoint publication boundary and
    // schedules a mode-appropriate rotation/checkpoint. Waiters are completed
    // by the caller's RAII `Waiters`.
    let last_lsn = wal.lsn;
    shared.finish_applied_commit(wal, publication)?;
    Ok(Committed {
        timing: timing.finish(synced),
        last_lsn,
    })
}

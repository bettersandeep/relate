//! Live open-store metadata readout (`Database::live_store_info`, ADR-1078).

use relate_storage::{StoreConstraintInfo, StoreIndexInfo, StoreInfoReport};

use crate::{Database, Result};

impl Database {
    /// Live store metadata for this open database: container layout, snapshot
    /// codec and checkpoint facts (when persistent), exact live node and
    /// relationship counts, and the live index and constraint catalog.
    ///
    /// ```
    /// let db = relate::Database::open(":memory:").unwrap();
    /// db.connect().unwrap().query("CREATE (:Person {name: 'Ada'})").unwrap();
    /// let info = db.live_store_info().unwrap();
    /// assert_eq!(info.layout, "memory");
    /// assert_eq!(info.node_count, Some(1));
    /// assert_eq!(info.rel_count, Some(0));
    /// ```
    pub fn live_store_info(&self) -> Result<StoreInfoReport> {
        let (totals, indexes, constraints) = {
            let _read = self.inner.read_guard()?;
            let totals = self.inner.graph.live_entity_totals()?;
            let indexes: Vec<StoreIndexInfo> = self
                .inner
                .graph
                .named_indexes()
                .iter()
                .map(StoreIndexInfo::from_def)
                .collect();
            let constraints: Vec<StoreConstraintInfo> = self
                .inner
                .graph
                .named_constraints()
                .iter()
                .map(StoreConstraintInfo::from_def)
                .collect();
            (totals, indexes, constraints)
        };
        let target_info = relate_storage::store_info_target(&self.inner.store)?;
        Ok(StoreInfoReport::from_target_info(&target_info).with_live(
            totals.nodes,
            totals.relationships,
            indexes,
            constraints,
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use relate_storage::{MemoryVfs, SnapshotCodecKind};

    use crate::{Database, OpenOptions};

    #[test]
    fn caller_supplied_vfs_reports_vfs_layout_distinct_from_memory() {
        let vfs = Arc::new(MemoryVfs::new());
        let db = Database::open_vfs(
            vfs,
            OpenOptions {
                snapshot_codec: Some(SnapshotCodecKind::Json),
                ..OpenOptions::default()
            },
        )
        .unwrap();
        db.connect().unwrap().query("CREATE (:VfsNode)").unwrap();
        let info = db.live_store_info().unwrap();
        assert_eq!(info.layout, "vfs");
        assert_eq!(info.codec.as_deref(), Some("json"));
        assert_eq!(info.total_bytes, None);
        assert_eq!(info.wal_segments, None);
        assert_eq!(info.node_count, Some(1));
        assert_eq!(info.rel_count, Some(0));
    }
}

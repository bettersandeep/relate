//! End-to-end behavior suites through the public API (`Database` /
//! `Connection`), split by concern. Machinery-internal tests live next to
//! their modules (`binding`, `commit`, `checkpoint`, `procedures`).

mod adoption;
mod bookmarks;
mod catalog;
mod ephemeral;
mod follow;
mod key_statistics_counts;
mod label_stats;
mod memory;
mod namespace;
#[cfg(feature = "parquet")]
mod open_peak;
mod persist;
mod persisted_sentinel;
mod plan_cache;
mod plan_cache_stats_epoch;
mod plan_cache_value_buckets;
mod point;
mod preview;
mod processing_limits;
mod property_counts;
mod queries;
mod read_admission;
mod resize;
mod shortest_path;
mod stack;
mod stack_caps;
mod support;
mod token_changes;
mod txn;

/// The store's id for an interned name — the one spelling the test suites
/// share. Callers resolve a name only after the statement that interns it has
/// committed, so a miss is a fixture bug, never a real absence. The resolve
/// runs under the publication read guard (`GraphCell`'s contract, ADR-0137 —
/// a `--follow` reload may replace the engine mid-read), the same guarded
/// reach [`crate::Shared::commit_ts`] takes.
pub(crate) fn key_id(shared: &crate::Shared, name: &str) -> relate_names::PropKeyId {
    use relate_names::TokenResolver;

    let read = shared
        .read_guard()
        .expect("a fixture's store is healthy and its publication unlocked");
    match shared.graph.get(&read).resolve_key(name) {
        relate_names::Token::Id(id) => id,
        other => panic!("`{name}` must be interned by now, resolved as {other:?}"),
    }
}

/// The label dictionary's id for an interned label name — the label twin of
/// [`key_id`], over the label dictionary's own id space (ADR-0900).
pub(crate) fn label_id(shared: &crate::Shared, name: &str) -> relate_names::LabelId {
    use relate_names::TokenResolver;

    let read = shared
        .read_guard()
        .expect("a fixture's store is healthy and its publication unlocked");
    match shared.graph.get(&read).resolve_label(name) {
        relate_names::Token::Id(id) => id,
        other => panic!("`{name}` must be interned by now, resolved as {other:?}"),
    }
}

/// The relationship-type dictionary's id for an interned type name — the
/// rel-type twin of [`label_id`], over the rel-type dictionary's own id
/// space (ADR-0900).
pub(crate) fn rel_type_id(shared: &crate::Shared, name: &str) -> relate_names::RelTypeId {
    use relate_names::TokenResolver;

    let read = shared
        .read_guard()
        .expect("a fixture's store is healthy and its publication unlocked");
    match shared.graph.get(&read).resolve_rel_type(name) {
        relate_names::Token::Id(id) => id,
        other => panic!("`{name}` must be interned by now, resolved as {other:?}"),
    }
}

/// Codec expectations in these suites are keyed on this crate's own
/// `parquet` feature, so a codec leaking into a lean build fails here.
#[test]
fn parquet_codec_is_compiled_exactly_with_the_parquet_feature() {
    assert_eq!(
        crate::SnapshotCodecKind::Parquet.is_compiled(),
        cfg!(feature = "parquet")
    );
}

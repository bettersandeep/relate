//! Publish the cut a read-only open loaded into a fresh store (ADR-0156,
//! ADR-0282): the shared machinery behind clone.

use std::cell::Cell;
use std::path::Path;
use std::sync::Arc;

use relate_storage::{
    checkpoint_at, init_empty_wal, parse_uri_creating_with_config, SnapshotCodecKind,
};

use crate::{CloneOptions, Database, Error, Result};

thread_local! {
    static FAIL_AFTER_DEST: Cell<bool> = const { Cell::new(false) };
    static PLANT_DEST: Cell<Option<PlantShape>> = const { Cell::new(None) };
}

/// The shape of a planted race-window destination (ADR-0161): one ternary
/// mode (no plant / plant shaped like the destination / plant always a
/// directory), carried as data so no incoherent both-set state exists.
#[doc(hidden)]
#[derive(Clone, Copy)]
pub enum PlantShape {
    /// Shaped like the destination: a sentinel file at a `.rl` bundle
    /// destination, a directory holding one sentinel file at a native
    /// directory destination.
    MatchDestination,
    /// Always a directory holding one sentinel file — even at a `.rl`
    /// bundle destination, where a directory raced into the ADR-0161 window
    /// makes the exclusive create fail (`IsADirectory` on Unix,
    /// `AccessDenied` on Windows) rather than `AlreadyExists`.
    Directory,
}

/// Test hook: the next clone publish on this thread fails
/// after the destination is created, then clears the hook.
#[doc(hidden)]
pub fn set_fail_after_dest(fail: bool) {
    FAIL_AFTER_DEST.with(|slot| slot.set(fail));
}

fn take_fail_after_dest() -> bool {
    FAIL_AFTER_DEST.with(|slot| slot.replace(false))
}

/// Test hook: the next clone publish on this thread plants
/// a stand-in destination between the existence pre-check and the exclusive
/// create — the ADR-0161 race window — then clears the hook. `Some(shape)`
/// arms the plant, `None` disarms it. [`PlantShape::MatchDestination`]
/// shapes the plant like the destination: a sentinel file (`.rl`
/// destination) or a directory holding one sentinel file (native directory
/// destination). [`PlantShape::Directory`] is always a directory holding one
/// sentinel file — even at a `.rl` bundle destination, where a directory
/// raced into the ADR-0161 window makes the exclusive create fail
/// (`IsADirectory` on Unix, `AccessDenied` on Windows) rather than
/// `AlreadyExists`.
#[doc(hidden)]
pub fn set_plant_destination(shape: Option<PlantShape>) {
    PLANT_DEST.with(|slot| slot.set(shape));
}

fn take_plant_destination() -> Option<PlantShape> {
    PLANT_DEST.with(|slot| slot.replace(None))
}

/// The bytes a planted race-window destination carries; tests assert they
/// survive the refused publish byte-identical.
#[doc(hidden)]
pub const PLANTED_SENTINEL: &[u8] = b"planted race-window destination";

fn plant_destination(dest: &Path, shape: PlantShape) {
    let bundle = match shape {
        PlantShape::MatchDestination => relate_storage::is_bundle_path(dest),
        PlantShape::Directory => false,
    };
    if bundle {
        std::fs::write(dest, PLANTED_SENTINEL).expect("plant bundle destination");
    } else {
        std::fs::create_dir(dest).expect("plant directory destination");
        std::fs::write(dest.join("sentinel"), PLANTED_SENTINEL).expect("plant sentinel");
    }
}

/// Publish the cut a read-only open of `source_db` loaded into a new store
/// at `dest` (`.rl` file or native directory). The destination checkpoint is
/// written in `codec` — resolved once by the caller (`Database::clone`: the
/// requested override, else the source's codec, ADR-0163); a codec this
/// build does not include fails inside the create, before the destination
/// exists. The
/// destination must not exist; a failure after it is created removes it.
/// `verb` ("clone") names the operation in error messages.
pub(crate) fn publish_into(
    dest: &str,
    source_db: &Database,
    verb: &'static str,
    codec: SnapshotCodecKind,
    codec_config: Option<relate_storage::CodecOpenConfig>,
) -> Result<()> {
    let dest_path = uri_path(dest);
    reject_destination(dest_path, verb)?;
    if let Some(shape) = take_plant_destination() {
        plant_destination(dest_path, shape);
    }
    // Create-exclusive (ADR-0161): a destination that appears between the
    // pre-check and the create is refused, never adopted. The
    // codec-specific configuration rides the create — a mismatched one
    // is refused before the destination's lease or bundle create.
    let dest_store = match parse_uri_creating_with_config(dest, None, Some(codec), codec_config) {
        Ok(store) => store,
        // The exclusive create made nothing, so there is nothing to remove:
        // the pre-existing destination must survive untouched. The typed
        // refusal re-frames with the publish's verb — the message is the
        // same `<verb> destination already exists` text it always was,
        // and the variant (and so the bindings' kind) is the typed one.
        Err(Error::DestinationExists { detail, .. }) => {
            return Err(frame_destination_exists(verb, detail))
        }
        Err(err) => return Err(remove_created(dest_path, err)),
    };
    // Bundle stores have no `filesystem_dir`, so the cleanup target is the
    // `.rl` file path; a native directory destination cleans up the store
    // root.
    let dest_root = dest_store
        .filesystem_dir()
        .map_or_else(|| dest_path.to_path_buf(), Path::to_path_buf);
    if take_fail_after_dest() {
        return Err(fail_after_create(
            dest_store,
            Error::storage(format!("{verb} failed after creating the destination")),
            |err| remove_created(&dest_root, err),
        ));
    }
    if let Err(err) = publish_cut(source_db, &dest_store) {
        return Err(fail_after_create(dest_store, err, |err| {
            remove_created(&dest_root, err)
        }));
    }
    Ok(())
}

/// The VFS-destination publish half of the bytes-clone grammar (ADR-0836):
/// the pool spelling of ADR-0161's exclusive create lives in the storage
/// construction (`StoreTarget::from_vfs_with_codec_opening` under
/// `CreateExclusive` refuses a non-empty VFS), so this half owns only the
/// publish and its failure exit — the pool was empty when the publish
/// found it, and a failure empties it back. The caller opens the store
/// the publish wrote and owes the same cleanup on a failed open.
pub(crate) fn publish_into_vfs(
    source_db: &Database,
    dest: Arc<dyn relate_storage::Vfs>,
    verb: &'static str,
    codec: SnapshotCodecKind,
    codec_config: Option<relate_storage::CodecOpenConfig>,
) -> Result<()> {
    let dest_store = relate_storage::StoreTarget::from_vfs_with_codec_opening(
        dest,
        codec,
        relate_storage::OpenMode::CreateExclusive,
        codec_config,
    )
    .map_err(|err| match err {
        // The exclusive create's typed refusal re-frames with the
        // publish's verb, exactly as the URI grammar frames its native
        // refusal.
        Error::DestinationExists { detail, .. } => frame_destination_exists(verb, detail),
        err => err,
    })?;
    if let Err(err) = publish_cut(source_db, &dest_store) {
        // The publish exit owns the store, so it shares the URI
        // grammar's drop-then-cleanup epilogue; the open exit's handles
        // died inside its own failed construction.
        let dest = dest_store.vfs();
        return Err(fail_after_create(dest_store, err, |err| {
            empty_created(&*dest, err)
        }));
    }
    Ok(())
}

/// The once-resolved destination publish every clone grammar shares once
/// its source is open (ADR-0163, ADR-0460): the requested codec override
/// or the source's kept one, with the codec-specific configuration the
/// destination codec resolves — one spelling for the URI and the VFS
/// destination alike, so the two grammars cannot drift apart. The export
/// (ADR-0935) publishes the same cut into a `.rl` image, so it resolves
/// through here too, with the default [`CloneOptions`] — never a second
/// spelling of "which codec does the destination get".
pub(crate) fn resolve_dest_publish(
    opts: &CloneOptions,
    source_db: &Database,
) -> Result<(SnapshotCodecKind, Option<relate_storage::CodecOpenConfig>)> {
    let dest_codec = opts
        .to_snapshot_format
        .unwrap_or_else(|| source_db.inner.store.snapshot_codec());
    let codec_config = clone_codec_config(opts, source_db, dest_codec)?;
    Ok((dest_codec, codec_config))
}

/// The clone's codec-specific open-time configuration (ADR-0460), the
/// one home of the inheritance policy: an explicit
/// [`CloneOptions::markdown_body_properties`] wins; without one, a
/// markdown destination cloning a markdown source inherits the source's
/// recorded configuration, so a copy keeps the source's note layout
/// without a flag; anything else carries nothing and the destination's
/// own defaults govern.
fn clone_codec_config(
    opts: &CloneOptions,
    source_db: &Database,
    dest_codec: SnapshotCodecKind,
) -> Result<Option<relate_storage::CodecOpenConfig>> {
    Ok(match &opts.markdown_body_properties {
        // An explicit configuration passes through unconditionally: the
        // storage create path owns the set-but-ignored refusal, raised
        // before the destination's lease or bundle create.
        Some(bodies) => Some(relate_storage::CodecOpenConfig::MarkdownBodies(
            bodies.clone(),
        )),
        // The inheritance case: a markdown destination cloning a
        // markdown source keeps the source's recorded layout — a
        // transcode never synthesizes a configuration, and an
        // unreadable source sidecar fails the clone rather than
        // silently deciding the layout.
        None if dest_codec == SnapshotCodecKind::Markdown
            && source_db.inner.store.snapshot_codec() == SnapshotCodecKind::Markdown =>
        {
            Some(relate_storage::CodecOpenConfig::MarkdownBodies(
                relate_storage::recorded_body_properties(&source_db.inner.store)?,
            ))
        }
        None => None,
    })
}

/// A VFS-destination clone's failure exit: empty the pool the publish
/// was creating into — it was empty when the publish found it, the
/// [`remove_created`] analogue for a caller-supplied pool — and return
/// the operation's own error, naming a cleanup that failed beside it.
/// `Vfs::empty_namespace` carries the contract (every entry goes, the
/// caller's root stays), so the cleanup never removes a directory the
/// engine did not create. An already-empty pool is the wanted state.
pub(crate) fn empty_created(dest: &dyn relate_storage::Vfs, err: Error) -> Error {
    match dest.empty_namespace() {
        Ok(()) => err,
        Err(cleanup) => Error::storage(format!(
            "{err} (emptying the clone destination failed: {cleanup})"
        )),
    }
}

/// The one verb framing of the exclusive-create refusal (ADR-0161) —
/// `<verb> destination already exists…` — over the typed variant, for
/// the URI and the VFS destination alike. ADR-0890 decision 3 keeps the
/// refusal typed where a publish re-frames it: the message text is the
/// same `<verb> destination already exists` text the stringly framing
/// rendered, and the bindings report the `StoreAlreadyExists` kind the
/// bare exclusive create reports.
fn frame_destination_exists(verb: &'static str, detail: Option<String>) -> Error {
    Error::DestinationExists {
        verb: Some(verb),
        detail,
    }
}

/// The shared epilogue of every post-create failure exit: drop the
/// destination store (releasing its flock and handles) before the
/// cleanup so it also succeeds on Windows (ADR-0161), then run the
/// grammar's own cleanup. Both destination kinds — the URI grammar's
/// path removal, the VFS grammar's namespace emptying — share this one
/// drop-then-cleanup discipline; only the cleanup differs.
fn fail_after_create(
    dest_store: relate_storage::StoreTarget,
    err: Error,
    cleanup: impl FnOnce(Error) -> Error,
) -> Error {
    drop(dest_store);
    cleanup(err)
}

/// Checkpoint the cut a read-only open of `source` loaded into `dest` and
/// start `dest` on an empty WAL (ADR-0156, ADR-0159). `checkpoint_at`
/// dispatches on `dest`'s codec, so the snapshot lands in the codec `dest`
/// was created with (ADR-0163) — the requested override or, absent one, the
/// source's codec.
pub(crate) fn publish_cut(source: &Database, dest: &relate_storage::StoreTarget) -> Result<()> {
    let guard = source.inner.read_guard()?;
    let graph = source.inner.graph.get(&guard);
    let lsn = source.inner.wal.lock()?.lsn;
    let snapshot_ts = graph.commit_ts();
    // ADR-0719: the clone carries the source's committed files — the
    // config file's exact bytes, read once here at the cut and validated
    // (an invalid edit refuses the clone).
    let carried = relate_storage::CarriedConfig::read(&source.inner.store)?;
    // ADR-0804: the destination's admission for this publish is the
    // CARRIED contract's exclusion list — the source's config's
    // declared patterns, from the very bytes the carry below plants.
    // Resolved before the carry lands (the fresh destination holds no
    // config yet), so the destination's write gate is armed with the
    // contract its next open will enforce — never an empty set that
    // would let a node land in a path the destination then silently
    // drops. The list rides the cut like `rewrite` does: the markdown
    // codec's dump is its only reader, every other codec's dump
    // ignores it — the codec gate lives where its answer is
    // observable, the `SHOW SETTINGS` install.
    let markdown_exclude = carried.config().exclude().to_vec();
    // ADR-0120 §7: the clone carries the source's current ontology
    // document; the destination checkpoint publishes it in `dest`'s codec.
    checkpoint_at(
        dest,
        &**graph,
        lsn,
        snapshot_ts,
        source.inner.ontology.get().as_deref(),
        &markdown_exclude,
    )?;
    init_empty_wal(dest, lsn)?;
    // The carry plants the config read at the cut and, into a markdown
    // destination, the committed ontology file the source resolves, so a
    // carried locator names a file the clone holds. The engine never
    // edits the user's files: these copies land in a destination the
    // engine itself is creating — a `.rl` bundle's in-band inode or a
    // fresh root — the same trust shape as the checkpoint carrying the
    // ontology document above.
    carried.carry(&source.inner.store, dest)?;
    Ok(())
}

/// The destination did not exist before this call — enforced by the
/// exclusive create (ADR-0161): callers reach this only after a successful
/// `parse_uri_creating`, and the destination store handle is dropped first
/// so removal also succeeds on Windows. Remove whatever the operation
/// created, file (`.rl`) or directory (native). A missing path means
/// creation never happened, so the original error stands. Any other removal
/// failure is part of the returned error. The framed error is the one
/// result the shared epilogue's cleanup shape takes.
pub(crate) fn remove_created(path: &Path, err: Error) -> Error {
    let removal = if path.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    };
    match removal {
        Ok(()) => err,
        Err(cleanup) if cleanup.kind() == std::io::ErrorKind::NotFound => err,
        Err(cleanup) => Error::storage(format!(
            "{err} (removing {} failed: {cleanup})",
            path.display()
        )),
    }
}

/// The destination must not exist (the ADR-0156 contract, every direction).
/// `verb` names the operation in error messages. One `symlink_metadata`
/// stat: an existing entry (file, directory, or symlink — dangling included)
/// is refused, a missing path only needs a final component, and any other
/// stat error propagates instead of being mistaken for "missing".
pub(crate) fn reject_destination(dest: &Path, verb: &'static str) -> Result<()> {
    match std::fs::symlink_metadata(dest) {
        // The payload names the addressable destination exactly as the
        // create arm's typed refusal does — `None` stays reserved for
        // the pool spelling, where no path exists to name.
        Ok(_) => Err(frame_destination_exists(
            verb,
            Some(dest.display().to_string()),
        )),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if dest.file_name().is_none() {
                return Err(Error::storage(format!(
                    "{verb} destination is not a valid path"
                )));
            }
            Ok(())
        }
        Err(err) => Err(Error::storage(format!("{verb} destination: {err}"))),
    }
}

pub(crate) fn uri_path(uri: &str) -> &Path {
    Path::new(uri.strip_prefix("file://").unwrap_or(uri))
}

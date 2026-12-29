//! `--load SOURCE` (LABS-903, ADR-0500): the source half of the two-axis
//! store grammar — `--database` names the store **target** (a local path or
//! `:memory:`), `--load` names where its content comes **from** (a `.rl`
//! path, a native directory, or an `http(s)` URL to a `.rl` bundle). The
//! two dispositions:
//!
//! - **The memory turn-into** — a `--load` whose target is a memory URI
//!   (the `--database` default): the source opens as
//!   [`relate::OpenMode::Ephemeral`], loads as usual, and then releases
//!   the source — nothing is held open or locked afterwards, and a fetched
//!   copy is removed right after the load. Read-only by construction.
//! - **The durable-target load** — a `--load` whose target is a path: the
//!   target must not exist yet (the load creates it), the source — fetched
//!   to scratch when remote — is cloned into it, the scratch is removed
//!   after the clone, and the run opens the target normally (writable by
//!   default). This is the one way to materialize a remote store at a path
//!   the caller chose.
//!
//! One module owns the grammar for both surfaces that carry the flag — the
//! query session and `serve` — so their `--load` behavior cannot drift:
//! [`memory_turn_into`] is the one derivation of the ephemeral fact,
//! [`access_mode`] the one open-mode resolution ([`Flags::open_mode`] and
//! serve's access build both delegate), [`parse_conflict`] the one
//! parse-time conflict policy, [`source_uri`] the pre-open source axis,
//! [`resolve`] the one open plan — the target refusal, `--snapshot-format` (a
//! built-in codec, or a folder codec extension, ADR-0834) and the
//! target/source resolution, in that order — [`CreatedTarget`] the rollback
//! guard when a post-open startup step refuses a newly created durable target,
//! and [`release_source_after_open`] the one post-open release rule. Each
//! surface reports the errors through its own exit contract
//! ([`ClassedError::code`]).

use relate::{CloneOptions, Database, OpenMode};

use crate::exit_class::ClassedError;

/// The store URI whose committed configuration (`relate.yaml`) governs a run
/// before open: the `--load` source when present, else `--database`.
#[cfg(any(feature = "mcp", feature = "tool"))]
pub(crate) fn source_uri<'a>(database: &'a str, load: Option<&'a str>) -> &'a str {
    load.unwrap_or(database)
}

/// RAII rollback guard for a durable target store created by [`resolve`]:
/// removes the target on [`Drop`] unless [`Self::disarm`]ed once startup
/// succeeds, so no post-open refusal (such as `--tools` preview gating after
/// an unpeekable `.rl` bundle or remote source, auth failure, or server config
/// refusal) leaves behind a broken target that poisons the user's retry.
/// Declare before the opened [`Database`] handle so the handle drops and
/// releases file locks before rollback runs.
#[cfg(any(feature = "serve", feature = "tool"))]
pub(crate) struct CreatedTarget(Option<std::path::PathBuf>);

#[cfg(any(feature = "serve", feature = "tool"))]
impl CreatedTarget {
    /// Arm rollback when `load_given` created a durable local target (no-op
    /// when `--load` was absent or targeted `:memory:`).
    pub(crate) fn arm(database: &str, load_given: bool) -> Self {
        if !load_given || memory_turn_into(database, true) {
            return Self(None);
        }
        let local = relate_storage::local_uri_path(database)
            .expect("durable --load target already validated as a local URI")
            .expect("durable --load target is not a memory URI");
        Self(Some(std::path::PathBuf::from(local)))
    }

    /// Commit the created target once startup succeeds.
    pub(crate) fn disarm(&mut self) {
        self.0 = None;
    }
}

#[cfg(any(feature = "serve", feature = "tool"))]
impl Drop for CreatedTarget {
    fn drop(&mut self) {
        let Some(path) = self.0.take() else {
            return;
        };
        let result = if path.is_dir() {
            std::fs::remove_dir_all(&path)
        } else if path.is_file() {
            std::fs::remove_file(&path)
        } else {
            Ok(())
        };
        if let Err(err) = result {
            crate::print_error(format_args!(
                "Error: could not remove created target {}: {err}",
                path.display()
            ));
        }
    }
}

/// Whether a `--load` with this target is the memory turn-into — the one
/// derivation of the ephemeral fact, consulted by [`access_mode`],
/// [`parse_conflict`], and [`resolve`]. Defined over the canonical memory
/// classification ([`relate_storage::is_memory_uri`], the predicate the
/// engine's open, `clone`, and telemetry's storage classification all
/// share), so every memory spelling — `:memory:` and the empty URI —
/// agrees instead of a second, narrower `":memory:" == …` literal. A
/// `--load` with any other target is the durable-target load.
pub(crate) fn memory_turn_into(database: &str, load_given: bool) -> bool {
    load_given && relate_storage::is_memory_uri(database)
}

/// The one open-mode resolution for a `--load` run (ADR-0480's access slot
/// with the one LABS-903 implication layered on it): a memory-target load
/// opens as [`OpenMode::Ephemeral`] — the memory turn-into — whatever the
/// access slot said; every other combination is the access slot's own
/// resolution. [`Flags::open_mode`] (the query path) and serve's access
/// build both delegate here, so the implication has exactly one statement
/// and the two surfaces cannot drift on it. Takes the flag's supplied-ness,
/// like [`memory_turn_into`] — only [`resolve`] needs the source string.
pub(crate) fn access_mode(database: &str, load_given: bool, access: Option<OpenMode>) -> OpenMode {
    if memory_turn_into(database, load_given) {
        OpenMode::Ephemeral
    } else {
        crate::parse_error::resolve_access(access)
    }
}

/// The `--load` static flag conflicts, refused at parse time — before any
/// post-parse resolution, so a `--fetch-params` source is never fetched
/// before the usage error. Takes the flag's supplied-ness, like
/// [`memory_turn_into`] and [`access_mode`] — only [`resolve`] needs the
/// source string. `None` when no `--load` was given or the combination
/// is sound (both messages spell the access flag through
/// [`crate::parse_error::ACCESS_FLAG`], the one vocabulary fact):
///
/// - `--read-only=live` with a `--load` (either target): a loaded source is
///   loaded once and released — there is no WAL left to follow, whatever
///   the target.
/// - any `--read-only` sighting with a **durable** `--load` target: the
///   load creates the store there and then opens it writable; a read-only
///   sighting cannot govern a load. (With a memory target a plain
///   `--read-only` is a harmless restatement — the turn-into is read-only
///   by construction — so only `=live` is refused there, by the rule
///   above.)
pub(crate) fn parse_conflict(
    database: &str,
    load_given: bool,
    access: Option<OpenMode>,
) -> Option<String> {
    use crate::parse_error::ACCESS_FLAG;
    if !load_given {
        return None;
    }
    if access.is_some_and(|m| m.follows()) {
        return Some(format!(
            "--load cannot follow: the source is loaded once and released — {ACCESS_FLAG}=live \
             needs a --database store"
        ));
    }
    if !memory_turn_into(database, true) && access.is_some() {
        return Some(format!(
            "{ACCESS_FLAG} cannot govern a --load that creates {database}: --load into a path \
             creates the store there, then opens it writable"
        ));
    }
    None
}

/// The local path or fetched scratch copy a `--load` source resolves to,
/// with the disposition it arrived by — the classification
/// [`remote_db::plan`] already produced, carried to the caller instead of
/// collapsed into a bare path and re-derived there.
enum Materialized {
    /// A local source, passed through unchanged.
    Local(String),
    /// A remote source's fetched scratch copy.
    Staged(std::path::PathBuf),
}

/// The open plan, one owner for the query session and `serve`: refuse the
/// target axis, apply `--snapshot-format` to `open`, then resolve the store
/// path to open from the two-axis grammar. `database` is the `--database`
/// target, `load` the `--load` source, `format` the `--snapshot-format`
/// value; `open` is the run's finished open — its safe mode governs a
/// remote source, its markdown body properties a created store — and the
/// plan writes the two codec fields it owns, the snapshot codec and the
/// folder codec.
///
/// The target axis is refused first, whatever `--load` or the format says
/// — a URL is a source, never a store to open, so `-d https://…` alone and
/// `-d https://… --load x.rl` are the same exit-2 refusal, before any
/// registry read, codec child or fetch. The format applies next: a
/// built-in codec sets the snapshot codec alone, in every build; any
/// other value — or none — is the extension system's `apply_codec_format`
/// (an installed codec's launch, or the codec a folder store records). A
/// folder codec's child is the last thing it
/// starts. With no `--load`, the target is the store; with one, the
/// memory turn-into or the durable-target load applies, creating the store
/// with the run's codec. Announcements print from here through
/// [`crate::print_notice`] — the load's announcements are success lines,
/// not diagnostics, so they use the notice sink — so both surfaces report
/// the load identically.
pub(crate) fn resolve(
    database: &str,
    load: Option<&str>,
    format: Option<crate::flags::SnapshotFormat>,
    open: &mut relate::OpenOptions,
) -> Result<String, ClassedError> {
    if crate::remote_db::is_remote_uri(database) {
        return Err(ClassedError::usage(format!(
            "--database names the store to open (a local path or :memory:); a remote store \
             is a --load source: --load {database}"
        )));
    }
    #[cfg(feature = "extensions")]
    use crate::extensions::codec::apply_codec_format;
    match format {
        Some(crate::flags::SnapshotFormat::Builtin(kind)) => open.snapshot_codec = Some(kind),
        #[cfg(feature = "extensions")]
        Some(crate::flags::SnapshotFormat::Codec(codec)) => {
            apply_codec_format(database, load, Some(&codec), open)?
        }
        #[cfg(feature = "extensions")]
        None => apply_codec_format(database, load, None, open)?,
        #[cfg(not(feature = "extensions"))]
        None => {}
    }
    let open: &relate::OpenOptions = open;
    let safe_mode = open.safe_mode;
    let Some(source) = load else {
        return Ok(database.to_string());
    };
    if memory_turn_into(database, true) {
        // The turn-into: the source (or its fetched scratch copy) opens as
        // the ephemeral store; the caller releases the scratch right after
        // the open ([`release_source_after_open`]). A local source is its
        // own announcement-free path; a fetched one names its scratch copy
        // — the machine shape the e2e announcement parse cuts at.
        return match materialize(source, safe_mode)? {
            Materialized::Staged(path) => {
                let path = staged_path(&path)?;
                crate::print_notice(format!(
                    "--load {source}: downloaded to {path}, turning into the in-memory store \
                     (the copy is released after the load)"
                ));
                Ok(path.to_string())
            }
            Materialized::Local(path) => Ok(path),
        };
    }
    // The durable-target load: the target must not exist yet (fail before
    // any fetch — the check is a local stat), the source — fetched to
    // scratch when remote — is cloned into it with the run's codec knobs,
    // the scratch is removed after the clone, and the target opens
    // normally. The disposition the source arrived by decides the
    // announcement at this one match — fetched-vs-local has no second
    // representation.
    if std::path::Path::new(database).exists() {
        return Err(ClassedError::usage(format!(
            "--load creates a store at a path that does not exist yet; {database} exists — open \
             it with --database alone"
        )));
    }
    match materialize(source, safe_mode)? {
        // A local source: the clone is the whole story, and the
        // announcement names what it loaded into.
        Materialized::Local(source_path) => {
            clone_into(&source_path, database, source, open)?;
            crate::print_notice(format!("--load {source}: loaded into {database}"));
        }
        // A fetched source: the scratch is unreferenced the moment the
        // clone returns — remove it now, never at exit — and the
        // announcement names the copy it removed, the same machine shape
        // the turn-into's does.
        Materialized::Staged(source_path) => {
            let source_path = staged_path(&source_path)?;
            clone_into(source_path, database, source, open)?;
            crate::remote_db::cleanup_staged();
            crate::print_notice(format!(
                "--load {source}: downloaded to {source_path}, loaded into {database} (the copy \
                 is removed after the clone)"
            ));
        }
    }
    Ok(database.to_string())
}

/// The staged scratch copy's path as the engine takes it: a staged path
/// that is not UTF-8 is refused loudly, never rendered lossily.
fn staged_path(path: &std::path::Path) -> Result<&str, ClassedError> {
    path.to_str().ok_or_else(|| {
        ClassedError::runtime(format!(
            "the staged --load copy {} is not a UTF-8 path",
            path.display()
        ))
    })
}

/// The durable-target load's one clone step (round 4, R-M2): the created
/// store takes the planned open's codec knobs — its snapshot codec and
/// markdown body-property configuration — so it and the open that follows
/// agree: a differing codec must not create a store the open then refuses,
/// leaving a broken target behind. The source's WAL directory is the
/// source's own (`--wal-dir` on the query path names the OPENED store's,
/// applied by the open).
fn clone_into(
    source_path: &str,
    database: &str,
    source: &str,
    open: &relate::OpenOptions,
) -> Result<(), ClassedError> {
    Database::clone(
        source_path,
        database,
        CloneOptions {
            wal_dir: None,
            to_snapshot_format: open.snapshot_codec,
            markdown_body_properties: open.markdown_body_properties.clone(),
        },
    )
    .map_err(|e| ClassedError::runtime(format!("--load {source}: {e}")))
}

/// The post-open release rule, one statement (LABS-903, ADR-0500): an
/// ephemeral open — the `--load` memory turn-into — released the source at
/// the open (the engine closed the host handle), so a fetched scratch copy
/// is unreferenced the moment the open returns and is removed then, never
/// at exit. Keyed on the open mode — the one fact both surfaces already
/// carry to the open ([`Flags::open_mode`] here, `ServeCmd::access` there),
/// the one representation of the turn-into there is — and called by both
/// post-open sites. The durable-target load's own release (the moment the
/// clone returns) lives in [`resolve`].
pub(crate) fn release_source_after_open(mode: OpenMode) {
    if mode == OpenMode::Ephemeral {
        crate::remote_db::cleanup_staged();
    }
}

/// The local path or fetched scratch copy a `--load` source resolves to:
/// [`crate::remote_db::plan`] classifies (and refuses — value shape, safe
/// mode — as usage errors, before any network I/O), the gated fetch stages
/// the remote bytes as scratch (a runtime error), and a local source passes
/// through unchanged.
fn materialize(source: &str, safe_mode: bool) -> Result<Materialized, ClassedError> {
    match crate::remote_db::plan(source, safe_mode).map_err(ClassedError::usage)? {
        Some(remote) => crate::remote_db::fetch_and_stage(&remote)
            .map(Materialized::Staged)
            .map_err(ClassedError::runtime),
        None => Ok(Materialized::Local(source.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh open for the plan to fill.
    fn open() -> relate::OpenOptions {
        relate::OpenOptions::default()
    }

    /// The shared durable-load fixture: a seeded store directory cloned
    /// into a `.rl` bundle (the source both durable-target tests load).
    fn seeded_bundle(home: &std::path::Path) -> std::path::PathBuf {
        let db = home.join("seed");
        {
            let db = Database::open(db.to_str().unwrap()).unwrap();
            let mut conn = db.connect().unwrap();
            conn.execute("CREATE (p:Person {name: 'Alice'})").unwrap();
            db.checkpoint().unwrap();
        }
        let source = home.join("source.rl");
        Database::clone(
            db.to_str().unwrap(),
            source.to_str().unwrap(),
            CloneOptions::default(),
        )
        .unwrap();
        source
    }

    #[test]
    fn the_memory_turn_into_is_a_load_with_a_memory_target() {
        // The target decides the disposition, and only a load can turn
        // into: a bare memory --database is the plain memory open. Every
        // memory spelling counts — the empty URI is memory to the engine
        // and to telemetry's classification alike.
        assert!(memory_turn_into(":memory:", true));
        assert!(memory_turn_into("", true));
        assert!(!memory_turn_into("out.rl", true));
        assert!(!memory_turn_into(":memory:", false));
        assert!(!memory_turn_into("out.rl", false));
    }

    #[test]
    fn the_one_access_mode_resolution_applies_the_turn_into() {
        // The memory-target load is the ephemeral mode whatever the access
        // slot said; every other combination is the slot's own resolution
        // (ADR-0480) — including the no-flag writable default.
        for access in [None, Some(OpenMode::ReadOnly)] {
            assert_eq!(access_mode(":memory:", true, access), OpenMode::Ephemeral);
        }
        assert_eq!(access_mode("out.rl", true, None), OpenMode::Writable);
        assert_eq!(
            access_mode("out.rl", true, Some(OpenMode::ReadOnly)),
            OpenMode::ReadOnly
        );
        assert_eq!(access_mode("db.rl", false, None), OpenMode::Writable);
    }

    #[test]
    fn a_load_cannot_follow_whatever_the_target() {
        for database in [":memory:", "out.rl"] {
            let conflict = parse_conflict(database, true, Some(OpenMode::Follow)).expect(database);
            assert!(
                conflict.contains("--load cannot follow"),
                "{database}: {conflict}"
            );
        }
    }

    #[test]
    fn a_read_only_sighting_governs_only_a_durable_load_target() {
        // Plain --read-only with the memory target is a harmless
        // restatement (the turn-into is read-only by construction).
        assert_eq!(
            parse_conflict(":memory:", true, Some(OpenMode::ReadOnly)),
            None
        );
        // With a durable target it cannot govern the load that creates it.
        let conflict = parse_conflict("out.rl", true, Some(OpenMode::ReadOnly))
            .expect("the durable-target conflict");
        assert!(
            conflict.contains("--read-only cannot govern a --load that creates out.rl"),
            "{conflict}"
        );
    }

    #[test]
    fn no_load_has_no_conflict_whatever_the_access() {
        for access in [None, Some(OpenMode::ReadOnly), Some(OpenMode::Follow)] {
            assert_eq!(parse_conflict("db.rl", false, access), None);
        }
    }

    #[test]
    fn a_remote_database_value_is_refused_whether_or_not_a_load_is_given() {
        // The target-axis refusal is one rule for both dispositions — the
        // same exit-2 refusal before any fetch, never a fetch followed by
        // the engine's clone error.
        for load in [None, Some("x.rl")] {
            for uri in ["https://example.com/s.rl", "HTTP://127.0.0.1:9/s.rl"] {
                let err = resolve(uri, load, None, &mut open()).unwrap_err();
                assert_eq!(err.code(), 2, "{uri} / {load:?}");
                assert!(
                    err.to_string()
                        .contains("a remote store is a --load source"),
                    "{uri} / {load:?}: {err}"
                );
            }
        }
    }

    /// The target refusal is the open plan's first step: a remote target is
    /// the exit-2 refusal whatever `--snapshot-format` names — before any
    /// registry read or codec child — and the open is left untouched.
    #[test]
    fn a_remote_database_value_is_refused_before_the_snapshot_format_applies() {
        let formats = [
            crate::flags::SnapshotFormat::Builtin(relate::SnapshotCodecKind::Json),
            #[cfg(feature = "extensions")]
            crate::flags::SnapshotFormat::Codec("not-installed".to_string()),
        ];
        for format in formats {
            let mut open = open();
            let err = resolve(
                "https://example.com/s.rl",
                None,
                Some(format.clone()),
                &mut open,
            )
            .unwrap_err();
            assert_eq!(err.code(), 2, "{format:?}");
            assert!(
                err.to_string()
                    .contains("a remote store is a --load source"),
                "{format:?}: {err}"
            );
            assert_eq!(open.snapshot_codec, None, "{format:?}");
        }
    }

    #[test]
    fn a_local_database_value_passes_through_unchanged() {
        for database in [":memory:", "", "db.rl", "./dir"] {
            let resolved = resolve(database, None, None, &mut open()).unwrap();
            assert_eq!(resolved, database);
        }
    }

    #[test]
    fn a_durable_target_load_refuses_an_existing_target_before_any_fetch() {
        // The target exists (a real temp file), so the refusal is the local
        // stat's — safe mode is on and a remote source would be refused by
        // it first only if the stat passed; here the exists-refusal wins
        // and no plan runs.
        let existing = tempfile::tempdir().unwrap();
        let target = existing.path().join("there.rl");
        std::fs::write(&target, b"x").unwrap();
        let err = resolve(
            target.to_str().unwrap(),
            Some("https://example.com/s.rl"),
            None,
            &mut relate::OpenOptions {
                safe_mode: true,
                ..open()
            },
        )
        .unwrap_err();
        assert_eq!(err.code(), 2);
        assert!(err.to_string().contains("does not exist yet"), "{err}");
    }

    #[test]
    fn a_local_source_with_a_durable_target_loads_by_clone() {
        let home = tempfile::tempdir().unwrap();
        // The shared fixture: a seeded store cloned into a bundle.
        let source = seeded_bundle(home.path());

        let target = home.path().join("target.rl");
        let resolved = resolve(
            target.to_str().unwrap(),
            Some(source.to_str().unwrap()),
            None,
            &mut open(),
        )
        .expect("the clone loads");
        assert_eq!(resolved, target.to_str().unwrap());
        assert!(target.is_file(), "the clone landed");

        // The target is a real store: it opens and answers.
        let loaded = Database::open(target.to_str().unwrap()).unwrap();
        let mut conn = loaded.connect().unwrap();
        let rows = conn
            .execute("MATCH (p:Person) RETURN count(p) AS c")
            .unwrap();
        assert_eq!(rows.rows[0][0], relate::Value::Int(1));
    }

    #[test]
    fn a_durable_target_load_creates_the_store_with_the_runs_codec() {
        // R-M2: the clone takes the run's codec knobs, so the created store
        // and the open that follows it agree — observable as the JSON
        // snapshot a Json-requesting load leaves behind (the default codec
        // would have written a Parquet manifest instead).
        let home = tempfile::tempdir().unwrap();
        let source = seeded_bundle(home.path());
        let target = home.path().join("target-dir");
        resolve(
            target.to_str().unwrap(),
            Some(source.to_str().unwrap()),
            Some(crate::flags::SnapshotFormat::Builtin(
                relate::SnapshotCodecKind::Json,
            )),
            &mut open(),
        )
        .expect("the clone loads");
        assert!(
            target.join("graph.json").is_file(),
            "the created store carries the requested codec's snapshot"
        );
    }
}

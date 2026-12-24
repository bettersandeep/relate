//! The sidecar's one typed probe (ADR-0406 §5, ADR-0623, ADR-0834 §2):
//! the bounded read and codec-key classification of the sidecar at
//! either spelling, on a VFS or at a host path, and the evidence
//! collapses every "is this a sidecar store, and whose" question
//! consults — codec resolution, the pre-lease default-WAL routing, the
//! reset refusal and the manifest readers.

use relate_core::{Error, Result};

#[cfg(not(target_arch = "wasm32"))]
use super::super::super::benign_absence;
use super::super::layout::{engine_dir_probe_error, SidecarSpelling};
use super::{CodecKeys, CodecRecord, SidecarCodec, MAX_SIDECAR};
use crate::codec::SnapshotCodecKind;
use crate::vfs::{Vfs, VfsFile, VfsOpen};
use crate::StoreTarget;
use std::io::Read;

/// What the sidecar manifest says about a directory (ADR-0406 §5,
/// ADR-0834 §2) — the one typed classification every "is this a
/// sidecar store" question consults, at either spelling: codec
/// resolution, the pre-lease default-WAL routing, the reset refusal,
/// the manifest readers, and the legacy presence probes below.
#[derive(Clone, Debug)]
pub(crate) enum ManifestProbe {
    /// No sidecar: not a sidecar store (yet).
    Absent,
    /// A sidecar whose codec keys name a folder-store codec: the codec,
    /// and the bytes its reader parses into the typed manifest.
    Sidecar { codec: SidecarCodec, bytes: Vec<u8> },
    /// A sidecar naming another codec.
    Other(SnapshotCodecKind),
    /// A sidecar that is present but oversized, unreadable,
    /// unparseable, or names no codec — the cause kept for the reader's
    /// refusal: every fail-closed decision treats the directory as a
    /// markdown store anyway (the reset refusal and `.relate/` WAL
    /// routing must not be bypassable by a corrupt manifest).
    Unparseable(Unparseable),
}

/// Why a present sidecar does not classify.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Unparseable {
    /// Past the sidecar's bound (ADR-0648), refused before a byte is
    /// read.
    PastBound,
    /// Present, but its bytes (or its stat) could not be read — the
    /// host-path probe's answer (the VFS probe surfaces the error).
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    Unreadable,
    /// Present, but not a regular file — a symlink, a FIFO, a device:
    /// the host-path probe refuses it before opening it, so no read
    /// follows it out of the store, hangs on it or runs unbounded.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    NotRegular,
    /// Not JSON, or its codec keys do not have their types.
    NotJson,
    /// Its codec keys name no codec a sidecar can carry.
    NoCodec,
}

impl std::fmt::Display for Unparseable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Unparseable::PastBound => "it exceeds the sidecar bound",
            Unparseable::Unreadable => "it cannot be read",
            Unparseable::NotRegular => "it is not a regular file (symlinks refused)",
            Unparseable::NotJson => "it is not a JSON object with codec keys",
            Unparseable::NoCodec => "its codec keys name no folder-store codec",
        })
    }
}

impl ManifestProbe {
    /// The folder-store codec this probe evidences, fail-closed: a
    /// parsed sidecar names its codec, and every other present sidecar —
    /// unparseable, or naming another codec — evidences the markdown
    /// codec (its readers then refuse it). `None` only when no sidecar
    /// is present.
    fn evidenced_kind(&self) -> Option<SnapshotCodecKind> {
        match self {
            ManifestProbe::Absent => None,
            ManifestProbe::Sidecar { codec, .. } => Some(codec.kind()),
            ManifestProbe::Other(_) | ManifestProbe::Unparseable(_) => {
                Some(SnapshotCodecKind::Markdown)
            }
        }
    }
}

/// The one bounded read + classification of the sidecar at a spelling
/// (either, ADR-0623): the metadata length bounds the read before any
/// byte is fetched, the bytes classify through the one bytes-level
/// classifier, and every probe failure — `exists`, `metadata`, the
/// read itself — speaks the one probe-context sentence naming the
/// spelling's engine directory, the directory actually probed: the
/// [`SidecarSpelling`] value pairs the path with the name, so neither
/// spelling's failures can ever name the other's.
pub(in crate::codec) fn probe_sidecar(
    vfs: &dyn Vfs,
    spelling: SidecarSpelling,
) -> Result<ManifestProbe> {
    if !sidecar_present(vfs, spelling)? {
        return Ok(ManifestProbe::Absent);
    }
    let name = spelling.manifest();
    let fail = |err: Error| engine_dir_probe_error(spelling.engine_dir(), &err);
    let len = vfs.metadata(name).map_err(fail)?.len;
    if sidecar_past_bound(len) {
        return Ok(ManifestProbe::Unparseable(Unparseable::PastBound));
    }
    // The metadata is the VFS's word, and so is the opened handle's
    // length: the read is capped, never sized by either.
    let file = vfs.open(name, VfsOpen::read_only()).map_err(fail)?;
    let remaining = file.len().map_err(fail)?;
    let bytes = read_capped(HandleRead { file, remaining }).map_err(|e| fail(e.into()))?;
    Ok(classify_manifest_bytes(bytes))
}

/// The probes' one sidecar read, over either backend's reader: capped
/// one byte past the bound, so no reported length — a VFS's metadata or
/// handle, a host file that grew — sizes the buffer, and the classifier
/// refuses a buffer past it.
fn read_capped(reader: impl Read) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(MAX_SIDECAR + 1).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// A VFS handle as a reader over the length it reports — the VFS
/// probe's side of [`read_capped`].
struct HandleRead {
    file: Box<dyn VfsFile>,
    remaining: u64,
}

impl Read for HandleRead {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let len = usize::try_from(self.remaining)
            .unwrap_or(usize::MAX)
            .min(buf.len());
        if len == 0 {
            return Ok(0);
        }
        self.file
            .read_exact(&mut buf[..len])
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        self.remaining -= len as u64;
        Ok(len)
    }
}

/// Whether a sidecar sits at `spelling` — the probe's presence step,
/// failures in the spelling's probe-context sentence.
pub(super) fn sidecar_present(vfs: &dyn Vfs, spelling: SidecarSpelling) -> Result<bool> {
    vfs.exists(spelling.manifest())
        .map_err(|err| engine_dir_probe_error(spelling.engine_dir(), &err))
}

/// A folder store's evidence probe — the shape every other codec's
/// evidence row speaks: the sidecar manifest's presence at either
/// spelling, through the canonical existence probe the other rows use.
/// Side-effect-free: no parse, no classification, no refusal — the
/// classification stays the manifest reader's, and the evidence table
/// only counts the store's presence (ADR-0623: an un-adopted legacy
/// store is still markdown evidence). The same probe answers the codec
/// ops table's `has_published_snapshot` row (ADR-0646's no-op
/// checkpoint skip): a sidecar present at either spelling is a
/// published image.
pub(crate) fn has_store_files(target: &StoreTarget) -> Result<bool> {
    for spelling in SidecarSpelling::ALL {
        if crate::snapshot::object_exists(target, spelling.manifest())? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The sidecar's one typed presence answer at a host path (ADR-0623):
/// the same metadata-bounded, fail-closed classification as the VFS
/// probe ([`probe_sidecar`]), at the given spelling — a benign absence
/// is `Absent`, an oversized or unparseable sidecar is `Unparseable`,
/// a parsed one classifies by its codec, and a present-but-unreadable
/// sidecar classifies fail-closed as `Unparseable` (never bypassable
/// as "not a store"). A probe that could not even ask — a stat error
/// that is not a benign absence — is `Err`: the consumers that surface
/// probe failures (the read-only refusals) speak it through the
/// adoption module's probe error, and the ones that must not be
/// bypassed (the reset guard) collapse it to a markdown-store verdict.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn probe_manifest_at(
    dir: &std::path::Path,
    spelling: SidecarSpelling,
) -> Result<ManifestProbe> {
    let sidecar = dir.join(spelling.manifest());
    // The same metadata-first bound as the VFS probe, by the no-follow
    // stat: the probe runs before any lease, over whatever the
    // directory holds, so a sidecar that is not a regular file — a
    // symlink to `/dev/zero`, a FIFO — is refused before it is opened.
    let meta = match std::fs::symlink_metadata(&sidecar) {
        Err(err) if benign_absence(&err) => return Ok(ManifestProbe::Absent),
        Err(err) => return Err(err.into()),
        Ok(meta) => meta,
    };
    if !meta.file_type().is_file() {
        return Ok(ManifestProbe::Unparseable(Unparseable::NotRegular));
    }
    if sidecar_past_bound(meta.len()) {
        return Ok(ManifestProbe::Unparseable(Unparseable::PastBound));
    }
    match read_regular_bounded(&sidecar) {
        Ok(Some(bytes)) => Ok(classify_manifest_bytes(bytes)),
        // The entry the open reached is not the regular file the stat
        // saw: swapped in between.
        Ok(None) => Ok(ManifestProbe::Unparseable(Unparseable::NotRegular)),
        // A benign read absence is a removal race with the stat above:
        // the sidecar is gone.
        Err(err) if benign_absence(&err) => Ok(ManifestProbe::Absent),
        // A present sidecar that cannot be read classifies fail-closed
        // as unparseable: never "not a store".
        Err(_) => Ok(ManifestProbe::Unparseable(Unparseable::Unreadable)),
    }
}

/// The sidecar's bytes at a host path, read through a no-follow,
/// non-blocking open (a FIFO swapped in after the stat never blocks the
/// probe) and capped one byte past the bound (the classifier refuses a
/// buffer past it), or `None` when the opened handle is not a regular
/// file.
#[cfg(not(target_arch = "wasm32"))]
fn read_regular_bounded(path: &std::path::Path) -> std::io::Result<Option<Vec<u8>>> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    relate_core::file_identity::nofollow_nonblocking(&mut opts);
    let file = opts.open(path)?;
    if !file.metadata()?.file_type().is_file() {
        return Ok(None);
    }
    read_capped(file).map(Some)
}

/// The one collapse of both spellings' probes into the folder-store codec
/// a store evidences (ADR-0623, ADR-0834 §2), over either backend's probe:
/// the adopted sidecar's [`ManifestProbe::evidenced_kind`], else the
/// markdown codec when a legacy sidecar is present (only the markdown
/// codec ever wrote the legacy spelling), else `None`. The legacy
/// spelling is probed only when the adopted one is absent, so a store
/// with an adopted sidecar never pays — or fails on — the legacy probe.
fn evidenced_at_either(
    probe: impl Fn(SidecarSpelling) -> Result<ManifestProbe>,
) -> Result<Option<SnapshotCodecKind>> {
    let adopted = probe(SidecarSpelling::Adopted)?;
    if let Some(kind) = adopted.evidenced_kind() {
        return Ok(Some(kind));
    }
    let legacy = probe(SidecarSpelling::Legacy)?;
    Ok((!matches!(legacy, ManifestProbe::Absent)).then_some(SnapshotCodecKind::Markdown))
}

/// The folder-store codec a host path's sidecar evidences at either
/// spelling (ADR-0834 §2), through the one collapse; a probe that could
/// not ask is markdown evidence, fail-closed — the reset refusal and the
/// pre-lease WAL hint must not be bypassable by an unreadable sidecar.
#[cfg(not(target_arch = "wasm32"))]
pub(in crate::codec) fn sidecar_kind_at_either(dir: &std::path::Path) -> Option<SnapshotCodecKind> {
    evidenced_at_either(|spelling| probe_manifest_at(dir, spelling))
        .unwrap_or(Some(SnapshotCodecKind::Markdown))
}

/// The codec a store's sidecar evidences for codec resolution
/// (ADR-0834 §2), through the one collapse over the VFS probe — the
/// classification's refusals stay the manifest reader's, so an
/// un-adopted legacy store counts as markdown evidence here and meets
/// its refusal where it reads.
pub(crate) fn sidecar_evidence(target: &StoreTarget) -> Result<Option<SnapshotCodecKind>> {
    let vfs = target.vfs();
    evidenced_at_either(|spelling| probe_sidecar(&*vfs, spelling))
}

/// The sidecar's pre-read metadata bound (ADR-0648): a past-bound
/// sidecar classifies as unparseable before any byte is fetched — the
/// one home of the bound, consulted by both probes (the VFS probe and
/// the pre-lease path probe), the bytes-level classifier, and the
/// writer.
pub(super) fn sidecar_past_bound(len: u64) -> bool {
    len > MAX_SIDECAR
}

/// The bytes-level classification shared by the VFS probe and the
/// pre-lease path probe, so the policy has exactly one home: the codec
/// keys alone decide — a family member's typed [`SidecarCodec`], another
/// codec, or unparseable. `Absent` is never returned: only the probes'
/// existence checks produce it. The member's whole manifest parses at
/// its reader, from the bytes the classification carries.
fn classify_manifest_bytes(bytes: Vec<u8>) -> ManifestProbe {
    // The handed buffer's own bound — not a second spelling of the
    // probes' metadata bound (which already refused a past-bound
    // sidecar before any byte was fetched), but the growth race's
    // defense: a sidecar that grew past the bound between the
    // metadata pre-check and the read classifies unparseable rather
    // than parsing a buffer past ADR-0648's recorded posture.
    if sidecar_past_bound(bytes.len() as u64) {
        return ManifestProbe::Unparseable(Unparseable::PastBound);
    }
    let Ok(record) = serde_json::from_slice::<CodecRecord>(&bytes) else {
        return ManifestProbe::Unparseable(Unparseable::NotJson);
    };
    match CodecKeys::from(record) {
        CodecKeys::Member(codec) => ManifestProbe::Sidecar { codec, bytes },
        CodecKeys::Other(kind) => ManifestProbe::Other(kind),
        CodecKeys::Unnamed => ManifestProbe::Unparseable(Unparseable::NoCodec),
    }
}

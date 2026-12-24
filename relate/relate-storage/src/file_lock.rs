//! Advisory file locks for the native VFS and store ownership (ADR-0097).
//!
//! Native hosts take `fs4`'s `flock` / `LockFileEx` locks. ESP-IDF
//! (`target_os = "espidf"`) has neither and runs exactly one process, so
//! its locks live in a process-wide registry keyed by the locked file's
//! normalized path (see `registry::normalize`). A take that conflicts with another live
//! holder reports [`TryLockError::WouldBlock`], which the lease code maps to
//! `Error::Locked` exactly as contention on a native host: a second
//! writable open of a store is refused on every target.

use std::fs::File;
use std::io;
use std::path::Path;

/// A non-blocking lock take that did not succeed: contention, or an I/O
/// failure. One crate-owned type on every target (native maps `fs4`'s two
/// outcomes into it), so the lease code's mapping is the same everywhere.
#[derive(Debug)]
pub(crate) enum TryLockError {
    Error(io::Error),
    WouldBlock,
}

/// Which lock a lock taker holds on its file: the typed mode behind every
/// lock call, never a bare `bool`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LockMode {
    /// `LOCK_EX`: the admission half — reset, offline adoption, the
    /// writer lease, and the bundle preflight tests.
    Exclusive,
    /// `LOCK_SH`: the shared identity lock a live opener or a role
    /// preflight holds (ADR-0136).
    Shared,
}

/// Take `mode` on `file` without blocking. `path` is the path `file` was
/// opened at; native hosts lock the open file itself and ignore it, while
/// ESP-IDF keys its registry by it.
pub(crate) fn try_lock(file: &File, mode: LockMode, path: &Path) -> Result<(), TryLockError> {
    #[cfg(not(target_os = "espidf"))]
    {
        use fs4::FileExt;
        let _ = path;
        match mode {
            LockMode::Exclusive => FileExt::try_lock(file),
            LockMode::Shared => FileExt::try_lock_shared(file),
        }
        .map_err(|e| match e {
            fs4::TryLockError::Error(e) => TryLockError::Error(e),
            fs4::TryLockError::WouldBlock => TryLockError::WouldBlock,
        })
    }
    #[cfg(target_os = "espidf")]
    {
        espidf::try_lock(file, mode, path)
    }
}

/// Release whatever lock `file` holds.
pub(crate) fn unlock(file: &File) -> io::Result<()> {
    #[cfg(not(target_os = "espidf"))]
    {
        fs4::FileExt::unlock(file)
    }
    #[cfg(target_os = "espidf")]
    {
        espidf::unlock(file);
        Ok(())
    }
}

#[cfg(target_os = "espidf")]
mod espidf {
    use super::registry::{Contended, Registry};
    use super::{LockMode, TryLockError};
    use std::fs::File;
    use std::os::fd::{AsRawFd, RawFd};
    use std::path::Path;
    use std::sync::{Mutex, OnceLock, PoisonError};

    fn registry() -> &'static Mutex<Registry<RawFd>> {
        static REGISTRY: OnceLock<Mutex<Registry<RawFd>>> = OnceLock::new();
        REGISTRY.get_or_init(|| Mutex::new(Registry::default()))
    }

    /// Whether `fd` is still an open descriptor. A holder whose handle
    /// closed without an explicit unlock (an error path that dropped a
    /// locked `File`) is stale: `flock` would have released it on close,
    /// so the registry drops it too rather than locking the store until
    /// reboot. A closed descriptor whose number was reused by a later open
    /// still reads as live, which refuses the take: the fail-closed side.
    fn is_open(fd: RawFd) -> bool {
        // SAFETY: F_GETFL only queries the descriptor table; an unknown
        // descriptor returns -1 (EBADF) and touches no memory.
        if unsafe { libc::fcntl(fd, libc::F_GETFL) } != -1 {
            return true;
        }
        // Only EBADF says the descriptor is gone; any other failure keeps
        // the holder, the fail-closed side.
        std::io::Error::last_os_error().raw_os_error() != Some(libc::EBADF)
    }

    pub(super) fn try_lock(file: &File, mode: LockMode, path: &Path) -> Result<(), TryLockError> {
        // Normalize against an absolute base: a relative path that cannot
        // be anchored fails the take rather than locking an ambiguous key.
        let absolute = std::path::absolute(path).map_err(TryLockError::Error)?;
        let mut held = registry().lock().unwrap_or_else(PoisonError::into_inner);
        match held.try_lock(file.as_raw_fd(), mode, &absolute, is_open) {
            Ok(()) => Ok(()),
            Err(Contended) => Err(TryLockError::WouldBlock),
        }
    }

    pub(super) fn unlock(file: &File) {
        let mut held = registry().lock().unwrap_or_else(PoisonError::into_inner);
        held.unlock(file.as_raw_fd());
    }
}

/// The ESP-IDF lock table, generic over the handle so the host test suite
/// exercises the same rules the device runs.
#[cfg(any(test, target_os = "espidf"))]
mod registry {
    use super::LockMode;
    use std::collections::HashMap;
    use std::path::{Component, Path, PathBuf};

    /// The registry key for `path`: `.` dropped, `..` resolved against the
    /// components before it, repeated separators collapsed, and ASCII
    /// letters folded to lower case. ESP-IDF's filesystems have no
    /// symlinks, so this lexical form is the canonical one; folding case
    /// matches FAT, which ignores it, and on a case-sensitive filesystem
    /// it can only refuse a take, never admit a second writer. This is the
    /// lexical step only: anchoring a relative path to the working
    /// directory (which can fail) is the caller's, so a relative input keys
    /// relative to itself. `..` above the root stays at the root, as the
    /// kernel resolves it.
    pub(crate) fn normalize(path: &Path) -> PathBuf {
        let mut out = PathBuf::new();
        for component in path.components() {
            match component {
                Component::Prefix(_) | Component::RootDir => out.push(component),
                Component::CurDir => {}
                Component::ParentDir => {
                    out.pop();
                }
                // Fold only what can be folded: a name with non-UTF-8
                // bytes stays byte-identical, so two such names never
                // collapse onto one key.
                Component::Normal(name) => match name.to_str() {
                    Some(text) => out.push(text.to_ascii_lowercase()),
                    None => out.push(name),
                },
            }
        }
        out
    }

    /// A take that conflicts with another live holder.
    #[derive(Debug, PartialEq, Eq)]
    pub(crate) struct Contended;

    /// Who holds a path and in which mode. An `Exclusive` entry has exactly
    /// one holder; a `Shared` one has one or more; an entry with no
    /// holders is removed.
    #[derive(Debug)]
    struct Held<H> {
        mode: LockMode,
        holders: Vec<H>,
    }

    /// Locks by path. `flock` semantics: one lock per handle, and a handle
    /// that takes a lock again converts its own lock rather than conflicting
    /// with itself. An unlock needs only the handle: the table is small (a
    /// handful of store lock files), so it finds the handle's path by a scan
    /// instead of keeping a second table in step.
    #[derive(Debug)]
    pub(crate) struct Registry<H> {
        by_path: HashMap<PathBuf, Held<H>>,
    }

    impl<H> Default for Registry<H> {
        fn default() -> Self {
            Self {
                by_path: HashMap::new(),
            }
        }
    }

    impl<H: Copy + Eq> Registry<H> {
        pub(crate) fn try_lock(
            &mut self,
            handle: H,
            mode: LockMode,
            path: &Path,
            is_open: impl Fn(H) -> bool,
        ) -> Result<(), Contended> {
            let key = normalize(path);
            // Drop holders whose handle closed without an unlock.
            self.retain_holders(&key, |h| is_open(*h));
            if let Some(held) = self.by_path.get(&key) {
                let both_shared = mode == LockMode::Shared && held.mode == LockMode::Shared;
                if !both_shared && held.holders.iter().any(|h| *h != handle) {
                    return Err(Contended);
                }
            }
            // A handle holds one lock: drop any earlier one (a conversion).
            self.unlock(handle);
            self.by_path
                .entry(key)
                .or_insert_with(|| Held {
                    mode,
                    holders: Vec::new(),
                })
                .holders
                .push(handle);
            Ok(())
        }

        /// Release `handle`'s lock; a handle holding none is a no-op, as
        /// `flock(LOCK_UN)` on an unlocked descriptor.
        pub(crate) fn unlock(&mut self, handle: H) {
            let Some(path) = self
                .by_path
                .iter()
                .find(|(_, held)| held.holders.contains(&handle))
                .map(|(path, _)| path.clone())
            else {
                return;
            };
            self.retain_holders(&path, |h| *h != handle);
        }

        /// Keep only the holders of `key` that satisfy `keep`; an entry left
        /// with none is removed (the one empty-entry rule).
        fn retain_holders(&mut self, key: &Path, keep: impl Fn(&H) -> bool) {
            if let Some(held) = self.by_path.get_mut(key) {
                held.holders.retain(keep);
                if held.holders.is_empty() {
                    self.by_path.remove(key);
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn open(_: u32) -> bool {
            true
        }

        #[test]
        fn a_second_exclusive_take_of_one_path_is_contended() {
            let mut r = Registry::default();
            let store = Path::new("/data/graph/.lock");
            assert_eq!(r.try_lock(1, LockMode::Exclusive, store, open), Ok(()));
            assert_eq!(
                r.try_lock(2, LockMode::Exclusive, store, open),
                Err(Contended)
            );
            assert_eq!(r.try_lock(2, LockMode::Shared, store, open), Err(Contended));
        }

        #[test]
        fn shared_takes_coexist_and_block_an_exclusive_take() {
            let mut r = Registry::default();
            let store = Path::new("/data/graph/.lock");
            assert_eq!(r.try_lock(1, LockMode::Shared, store, open), Ok(()));
            assert_eq!(r.try_lock(2, LockMode::Shared, store, open), Ok(()));
            assert_eq!(
                r.try_lock(3, LockMode::Exclusive, store, open),
                Err(Contended)
            );
            r.unlock(1);
            assert_eq!(
                r.try_lock(3, LockMode::Exclusive, store, open),
                Err(Contended)
            );
            r.unlock(2);
            assert_eq!(r.try_lock(3, LockMode::Exclusive, store, open), Ok(()));
        }

        #[test]
        fn an_unlock_releases_the_path_for_the_next_taker() {
            let mut r = Registry::default();
            let store = Path::new("/data/graph/.lock");
            assert_eq!(r.try_lock(1, LockMode::Exclusive, store, open), Ok(()));
            r.unlock(1);
            assert_eq!(r.try_lock(2, LockMode::Exclusive, store, open), Ok(()));
        }

        #[test]
        fn different_paths_do_not_contend() {
            let mut r = Registry::default();
            assert_eq!(
                r.try_lock(1, LockMode::Exclusive, Path::new("/data/a/.lock"), open),
                Ok(())
            );
            assert_eq!(
                r.try_lock(2, LockMode::Exclusive, Path::new("/data/b/.lock"), open),
                Ok(())
            );
        }

        #[test]
        fn a_handle_converts_its_own_lock_instead_of_contending() {
            let mut r = Registry::default();
            let store = Path::new("/data/graph/.lock");
            assert_eq!(r.try_lock(1, LockMode::Shared, store, open), Ok(()));
            assert_eq!(r.try_lock(1, LockMode::Exclusive, store, open), Ok(()));
            assert_eq!(r.try_lock(2, LockMode::Shared, store, open), Err(Contended));
            assert_eq!(r.try_lock(1, LockMode::Shared, store, open), Ok(()));
            assert_eq!(r.try_lock(2, LockMode::Shared, store, open), Ok(()));
        }

        #[test]
        fn a_holder_whose_handle_closed_without_unlock_is_dropped() {
            let mut r = Registry::default();
            let store = Path::new("/data/graph/.lock");
            assert_eq!(r.try_lock(1, LockMode::Exclusive, store, open), Ok(()));
            let only_two_is_open = |h: u32| h == 2;
            assert_eq!(
                r.try_lock(2, LockMode::Exclusive, store, only_two_is_open),
                Ok(())
            );
        }

        #[test]
        fn spellings_of_one_path_contend() {
            let mut r = Registry::default();
            assert_eq!(
                r.try_lock(1, LockMode::Exclusive, Path::new("/data/graph/.lock"), open),
                Ok(())
            );
            for alias in [
                "/data/./graph/.lock",
                "/data//graph/.lock",
                "/data/other/../graph/.lock",
                "/DATA/Graph/.LOCK",
                "/../data/graph/.lock",
            ] {
                assert_eq!(
                    r.try_lock(2, LockMode::Exclusive, Path::new(alias), open),
                    Err(Contended),
                    "{alias} names the locked file"
                );
            }
        }

        #[test]
        fn an_unlock_releases_the_normalized_key() {
            let mut r = Registry::default();
            assert_eq!(
                r.try_lock(
                    1,
                    LockMode::Exclusive,
                    Path::new("/data/Graph/./.lock"),
                    open
                ),
                Ok(())
            );
            r.unlock(1);
            assert_eq!(
                r.try_lock(2, LockMode::Exclusive, Path::new("/data/graph/.lock"), open),
                Ok(())
            );
        }

        #[test]
        fn normalize_resolves_dots_separators_and_case() {
            assert_eq!(
                normalize(Path::new("/a/./B//c/../d")),
                PathBuf::from("/a/b/d")
            );
            assert_eq!(normalize(Path::new("/../x")), PathBuf::from("/x"));
        }

        #[cfg(unix)]
        #[test]
        fn names_with_non_utf8_bytes_stay_distinct_keys() {
            use std::ffi::OsStr;
            use std::os::unix::ffi::OsStrExt;
            let a = Path::new("/d").join(OsStr::from_bytes(b"x\xff"));
            let b = Path::new("/d").join(OsStr::from_bytes(b"x\xfe"));
            assert_ne!(normalize(&a), normalize(&b));
        }

        #[test]
        fn unlocking_a_handle_that_holds_nothing_changes_nothing() {
            let mut r = Registry::default();
            let store = Path::new("/data/graph/.lock");
            assert_eq!(r.try_lock(1, LockMode::Exclusive, store, open), Ok(()));
            r.unlock(9);
            assert_eq!(
                r.try_lock(2, LockMode::Exclusive, store, open),
                Err(Contended)
            );
        }
    }
}

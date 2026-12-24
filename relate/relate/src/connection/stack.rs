//! Calling-thread stack-headroom probe for the cache-hit inline route
//! (ADR-0504, ADR-0663).
//!
//! Foreign FFI hosts (Node.js koffi async fibers, libuv, GCD) and small OS
//! threads (512 KiB macOS pthreads, 1 MiB Windows default threads) can invoke
//! `Connection::query` without enough stack headroom for unoptimized executor
//! frames. Comparing the live stack pointer against the OS thread's measured
//! `[bottom, top]` bounds catches both small OS threads and heap-allocated
//! fibers (whose `sp` falls outside `[bottom, top]`). Unprobed platforms
//! return `None` and fall back to the 64 MiB query worker.

use std::cell::Cell;

/// Minimum remaining stack below the current stack pointer to execute a
/// cached shallow bounded plan inline. 1.5 MiB fits a 2 MiB Rust caller
/// thread (`tests/stack.rs`) while keeping 512 KiB macOS pthreads, 1 MiB
/// Windows default threads, and heap-allocated FFI fibers on the worker.
const MIN_REMAINING_STACK_BYTES: usize = 1536 * 1024;

/// Measured `[bottom, top]` address range of the calling OS thread's stack.
/// `bottom < top` is enforced at construction so callers cannot swap the pair.
#[derive(Clone, Copy)]
struct StackBounds {
    bottom: usize,
    top: usize,
}

impl StackBounds {
    // Only the per-OS probes construct one; other targets (ESP-IDF, the
    // BSDs) always report no bounds.
    #[cfg_attr(
        not(any(target_os = "macos", target_os = "linux", target_os = "windows")),
        allow(dead_code)
    )]
    fn new(bottom: usize, top: usize) -> Option<Self> {
        (bottom < top).then_some(Self { bottom, top })
    }

    /// Remaining bytes below `sp` on this thread's stack, or `None` if `sp`
    /// lies outside `[bottom, top]` (indicating a foreign fiber/coroutine
    /// stack rather than the OS thread's own stack).
    fn headroom_below(self, sp: usize) -> Option<usize> {
        (sp > self.bottom && sp <= self.top).then(|| sp - self.bottom)
    }
}

#[cfg(target_os = "macos")]
#[expect(clippy::multiple_unsafe_ops_per_block, reason = "one pointer contract")]
fn probe_stack_bounds() -> Option<StackBounds> {
    // SAFETY: `pthread_self()` always returns the calling thread's handle,
    // and the `_np` accessors only read its immutable stack bounds.
    let (top, size) = unsafe {
        let t = libc::pthread_self();
        (
            libc::pthread_get_stackaddr_np(t) as usize,
            libc::pthread_get_stacksize_np(t),
        )
    };
    let bottom = top.checked_sub(size)?;
    StackBounds::new(bottom, top)
}

#[cfg(target_os = "linux")]
#[expect(
    clippy::multiple_unsafe_ops_per_block,
    reason = "SIMD intrinsics, one contract"
)]
fn probe_stack_bounds() -> Option<StackBounds> {
    // SAFETY: `pthread_getattr_np` initializes `attr` for the calling
    // thread; `pthread_attr_getstack` reads its `[bottom, bottom + size]`
    // range; `pthread_attr_destroy` releases `attr` before returning.
    unsafe {
        let mut attr: libc::pthread_attr_t = std::mem::zeroed();
        if libc::pthread_getattr_np(libc::pthread_self(), &mut attr) != 0 {
            return None;
        }
        let mut stack_addr: *mut libc::c_void = std::ptr::null_mut();
        let mut stack_size: usize = 0;
        let rc = libc::pthread_attr_getstack(&attr, &mut stack_addr, &mut stack_size);
        let _ = libc::pthread_attr_destroy(&mut attr);
        if rc != 0 || stack_size == 0 {
            return None;
        }
        let bottom = stack_addr as usize;
        let top = bottom.checked_add(stack_size)?;
        StackBounds::new(bottom, top)
    }
}

#[cfg(target_os = "windows")]
fn probe_stack_bounds() -> Option<StackBounds> {
    extern "system" {
        fn GetCurrentThreadStackLimits(low_limit: *mut usize, high_limit: *mut usize);
    }
    let mut low: usize = 0;
    let mut high: usize = 0;
    // SAFETY: `GetCurrentThreadStackLimits` writes the current thread's
    // `[low, high]` stack bounds from the TEB into the two out-pointers.
    unsafe {
        GetCurrentThreadStackLimits(&mut low, &mut high);
    }
    StackBounds::new(low, high)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn probe_stack_bounds() -> Option<StackBounds> {
    None
}

/// Per-OS-thread memo of [`probe_stack_bounds`]. An OS thread's own stack
/// range is fixed for its lifetime, so caching avoids repeating
/// `pthread_getattr_np` on Linux while still catching foreign fibers via the
/// live `sp` check in [`caller_thread_has_inline_stack`].
fn cached_stack_bounds() -> Option<StackBounds> {
    thread_local! {
        static STACK_BOUNDS: Cell<Option<StackBounds>> = const { Cell::new(None) };
    }
    STACK_BOUNDS.with(|cell| {
        if let Some(bounds) = cell.get() {
            return Some(bounds);
        }
        let bounds = probe_stack_bounds();
        if let Some(b) = bounds {
            cell.set(Some(b));
        }
        bounds
    })
}

/// Whether the calling thread is running on its measured OS stack with at
/// least `MIN_REMAINING_STACK_BYTES` of remaining headroom.
pub(super) fn caller_thread_has_inline_stack() -> bool {
    let Some(bounds) = cached_stack_bounds() else {
        return false;
    };
    let marker: usize = 0;
    let sp = std::hint::black_box(&marker as *const usize) as usize;
    bounds
        .headroom_below(sp)
        .is_some_and(|remaining| remaining >= MIN_REMAINING_STACK_BYTES)
}

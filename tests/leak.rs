//! Checks that state transitions and dropping a `Recloser` do not leak memory.
//!
//! Lives in its own integration test binary so that the counting global allocator
//! only observes this test.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicIsize, Ordering::Relaxed};
use std::time::Duration;

use recloser::{Error, Recloser};

struct CountingAlloc;

static LIVE_BYTES: AtomicIsize = AtomicIsize::new(0);

#[expect(unsafe_code, reason = "a global allocator requires unsafe")]
// SAFETY: delegates to `System`, only counting the requested sizes.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LIVE_BYTES.fetch_add(size(layout), Relaxed);
        // SAFETY: same contract as `GlobalAlloc::alloc`, upheld by the caller.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE_BYTES.fetch_sub(size(layout), Relaxed);
        // SAFETY: same contract as `GlobalAlloc::dealloc`, upheld by the caller.
        unsafe { System.dealloc(ptr, layout) }
    }
}

/// `Layout` guarantees `size <= isize::MAX`, so this never saturates.
fn size(layout: Layout) -> isize {
    isize::try_from(layout.size()).unwrap_or(isize::MAX)
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

/// Repeatedly pins and flushes so the epoch advances and deferred garbage runs.
fn collect_garbage() {
    for _ in 0..1_000 {
        crossbeam_epoch::pin().flush();
    }
}

#[test]
fn no_leak_on_transitions_and_drop() {
    // Warm up crossbeam-epoch's thread-local and global structures.
    collect_garbage();
    let baseline = LIVE_BYTES.load(Relaxed);

    let recl = Recloser::custom()
        .closed_len(100)
        .half_open_len(100)
        .error_rate(0.01)
        .open_wait(Duration::ZERO)
        .build();

    // Each cycle goes Closed -> Open -> HalfOpen -> Open -> HalfOpen ...,
    // allocating a fresh 100-slot ring buffer on every HalfOpen transition.
    let cycles = 10_000;
    for _ in 0..cycles {
        for _ in 0..101 {
            match recl.call(|| Err::<(), ()>(())) {
                Ok(_) | Err(Error::Inner(_)) | Err(Error::Rejected) => {}
            }
        }
    }

    collect_garbage();
    let after_cycles = LIVE_BYTES.load(Relaxed).saturating_sub(baseline);

    drop(recl);
    collect_garbage();
    let after_drop = LIVE_BYTES.load(Relaxed).saturating_sub(baseline);

    // A leak would retain at least ~100 bytes per cycle (> 1 MB in total).
    assert!(
        after_cycles < 64 * 1024,
        "{after_cycles} bytes still live after {cycles} cycles"
    );
    assert!(
        after_drop < 16 * 1024,
        "{after_drop} bytes still live after dropping the recloser"
    );
}

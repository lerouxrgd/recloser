use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::Mutex;
use std::sync::atomic::{AtomicIsize, Ordering};

use recloser::{AsyncRecloser, Recloser};

struct CountingAllocator;

static LIVE_BYTES: AtomicIsize = AtomicIsize::new(0);

// Serialize tests when run in-process (e.g. `cargo test`) so concurrent tests
// do not perturb each other's allocator snapshots.
static TEST_LOCK: Mutex<()> = Mutex::new(());

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            LIVE_BYTES.fetch_add(layout.size() as isize, Ordering::SeqCst);
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            LIVE_BYTES.fetch_add(layout.size() as isize, Ordering::SeqCst);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE_BYTES.fetch_sub(layout.size() as isize, Ordering::SeqCst);
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() {
            LIVE_BYTES.fetch_add(new_size as isize - layout.size() as isize, Ordering::SeqCst);
        }
        new_ptr
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

#[test]
fn drop_recloser_reclaims_state() {
    let _guard = TEST_LOCK.lock().unwrap();

    // Warm up one-time allocator/epoch state.
    drop(Recloser::custom().closed_len(1024).build());

    let before = LIVE_BYTES.load(Ordering::SeqCst);
    for _ in 0..2_000 {
        let recloser = Recloser::custom().closed_len(1024).build();
        drop(recloser);
    }
    let delta = LIVE_BYTES.load(Ordering::SeqCst) - before;

    assert!(
        delta < 64 * 1024,
        "dropping 2,000 Recloser instances leaked {delta} bytes"
    );
}

#[test]
fn drop_async_recloser_reclaims_state() {
    let _guard = TEST_LOCK.lock().unwrap();

    drop(AsyncRecloser::from(
        Recloser::custom().closed_len(1024).build(),
    ));

    let before = LIVE_BYTES.load(Ordering::SeqCst);
    for _ in 0..2_000 {
        let recloser = AsyncRecloser::from(Recloser::custom().closed_len(1024).build());
        drop(recloser);
    }
    let delta = LIVE_BYTES.load(Ordering::SeqCst) - before;

    assert!(
        delta < 64 * 1024,
        "dropping 2,000 AsyncRecloser instances leaked {delta} bytes"
    );
}

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use recloser::{AsyncRecloser, Error, Recloser};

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

#[test]
fn state_transitions_reclaim_old_states() {
    let _guard = TEST_LOCK.lock().unwrap();

    let recloser = Recloser::custom()
        .closed_len(128)
        .half_open_len(128)
        .error_rate(0.5)
        .open_wait(Duration::ZERO)
        .build();

    // Warm up epoch collector on this thread.
    let _ = recloser.call(|| Ok::<(), ()>(()));

    let before = LIVE_BYTES.load(Ordering::SeqCst);

    for _ in 0..1_000 {
        // Closed -> Open (128 calls fill the ring buffer, 129th trips it).
        for _ in 0..129 {
            let _ = recloser.call(|| Err::<(), ()>(()));
        }

        // Open -> HalfOpen (wait for monotonic clock tick past `until`, if any).
        loop {
            match recloser.call(|| Ok::<(), ()>(())) {
                Ok(()) => break,
                Err(Error::Rejected) => thread::yield_now(),
                Err(Error::Inner(())) => unreachable!(),
            }
        }

        // HalfOpen -> Closed (1st Ok already recorded above; 128 more complete it).
        for _ in 0..128 {
            let _ = recloser.call(|| Ok::<(), ()>(()));
        }
    }

    drop(recloser);

    let delta = LIVE_BYTES.load(Ordering::SeqCst) - before;
    assert!(
        delta < 64 * 1024,
        "1,000 Closed->Open->HalfOpen->Closed cycles leaked {delta} bytes"
    );
}

#[test]
fn concurrent_transitions_reclaim_safely() {
    let _guard = TEST_LOCK.lock().unwrap();

    let recloser = Arc::new(
        Recloser::custom()
            .closed_len(8)
            .half_open_len(8)
            .error_rate(0.5)
            .open_wait(Duration::ZERO)
            .build(),
    );

    let handles: Vec<_> = (0..4)
        .map(|tid| {
            let r = Arc::clone(&recloser);
            thread::spawn(move || {
                for i in 0..5_000usize {
                    if (i + tid) % 2 == 0 {
                        let _ = r.call(|| Err::<(), ()>(()));
                    } else {
                        let _ = r.call(|| Ok::<(), ()>(()));
                    }
                }
            })
        })
        .collect();

    for h in handles {
        h.join().unwrap();
    }

    drop(recloser);
}

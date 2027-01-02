//! The Epoch 1 write path pays nothing for an attached but idle Epoch 2 commit observer:
//! no callback, and not one extra allocation per write.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use tmate_storage::Store;

struct Counting;

thread_local! {
    static ALLOCS: Cell<usize> = const { Cell::new(0) };
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.with(|c| c.set(c.get() + 1));
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// Allocations made by the same warmed-up writes on `store`.
fn write_allocs(store: &Store) -> usize {
    let write = |i: usize| {
        store
            .set_meta("team_report:k", if i.is_multiple_of(2) { "a" } else { "b" })
            .unwrap();
        store.set_meta("counter", "1").unwrap();
    };
    for i in 0..8 {
        write(i);
    }
    let before = ALLOCS.with(Cell::get);
    for i in 0..64 {
        write(i);
    }
    ALLOCS.with(Cell::get) - before
}

#[test]
fn an_idle_observer_adds_no_allocation_or_callback_to_writes() {
    let plain = Store::open_in_memory().unwrap();
    let baseline = write_allocs(&plain);

    let observed = Store::open_in_memory().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let sink = calls.clone();
    observed
        .set_commit_observer(
            Arc::new(AtomicBool::new(false)),
            Arc::new(move |_| {
                sink.fetch_add(1, Ordering::SeqCst);
            }),
        )
        .unwrap();
    assert_eq!(write_allocs(&observed), baseline);
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // The same writes once the gate opens are observed (and do allocate).
    observed.load_observed().unwrap();
    assert!(write_allocs(&observed) > baseline);
    assert_eq!(calls.load(Ordering::SeqCst), 2 * (8 + 64));
}

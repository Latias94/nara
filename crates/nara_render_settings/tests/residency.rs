use nara_render_settings::{GpuAllocation, ResidencyCache};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};

thread_local! {
    static ALLOCATIONS: Cell<Option<usize>> = const { Cell::new(None) };
}

#[global_allocator]
static ALLOCATOR: Counter = Counter;
struct Counter;

// SAFETY: All requests and matching deallocations are forwarded to System unchanged.
unsafe impl GlobalAlloc for Counter {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|count| count.set(count.get().map(|n| n + 1)));
        // SAFETY: The caller supplies a valid layout.
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: The pointer was allocated by System with this layout.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[test]
fn borrowed_and_default_hits_allocate_nothing() {
    let token = GpuAllocation::default();
    let ids = [token.id()];
    let entries = [(0, 42), (1, 17)];
    let mut cache = ResidencyCache::default();
    let mut exact = ResidencyCache::default();
    cache.get_or_create(&1, &ids, || 1);
    exact.get_or_create_borrowed(&2, &entries, [Some(token.id())], || 2);
    ALLOCATIONS.set(Some(0));
    for _ in 0..100 {
        assert_eq!(cache.get_or_create(&1, &ids, || 0), 1);
        assert_eq!(
            exact.get_or_create_borrowed(&2, &entries, [Some(token.id())], || 0),
            2
        );
    }
    assert_eq!(ALLOCATIONS.replace(None), Some(0));
}

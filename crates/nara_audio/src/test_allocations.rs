use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};

thread_local! {
    pub(crate) static CALLBACK_ALLOCATIONS: Cell<Option<usize>> = const { Cell::new(None) };
}

struct CountingAllocator;

// SAFETY: All allocation requests and matching deallocations are forwarded to System.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count_callback_allocation();
        // SAFETY: The caller provides a valid layout.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        count_callback_allocation();
        // SAFETY: The caller provides the pointer and layout from System above.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

fn count_callback_allocation() {
    let _ = CALLBACK_ALLOCATIONS.try_with(|count| {
        if let Some(counted) = count.get() {
            count.set(Some(counted.saturating_add(1)));
        }
    });
}

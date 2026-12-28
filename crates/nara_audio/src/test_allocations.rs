use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CallbackCounts {
    pub allocations: usize,
    pub deallocations: usize,
    pub reallocations: usize,
}
thread_local! {
    pub(crate) static COUNTS: Cell<Option<CallbackCounts>> = const { Cell::new(None) };
    pub(crate) static CALLBACK_ALLOCATIONS: Cell<Option<usize>> = const { Cell::new(None) };
}

struct CountingAllocator;

// SAFETY: All allocation requests and matching deallocations are forwarded to System.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count_callback_allocation(|c| c.allocations += 1);
        // SAFETY: The caller provides a valid layout.
        unsafe { System.alloc(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count_callback_allocation(|c| c.reallocations += 1);
        // SAFETY: Forward the original allocation and requested size unchanged to System.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        count_callback_allocation(|c| c.deallocations += 1);
        // SAFETY: The caller provides the pointer and layout from System above.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

pub(crate) fn measure_callback(f: impl FnOnce()) -> CallbackCounts {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            COUNTS.set(None)
        }
    }
    assert!(COUNTS.replace(Some(CallbackCounts::default())).is_none());
    let _reset = Reset;
    f();
    COUNTS.get().unwrap()
}
fn count_callback_allocation(increment: impl FnOnce(&mut CallbackCounts)) {
    let _ = COUNTS.try_with(|cell| {
        if let Some(mut counts) = cell.get() {
            increment(&mut counts);
            cell.set(Some(counts));
        }
    });
    // Existing tests intentionally count all heap operations together.
    let _ = CALLBACK_ALLOCATIONS.try_with(|count| {
        if let Some(counted) = count.get() {
            count.set(Some(counted.saturating_add(1)));
        }
    });
}

#[test]
fn allocation_audit_distinguishes_all_three_heap_operations() {
    let counts = measure_callback(|| {
        let mut bytes = std::hint::black_box(Vec::<u8>::with_capacity(64));
        bytes.reserve_exact(128);
        drop(std::hint::black_box(bytes));
    });
    assert_eq!(
        counts,
        CallbackCounts {
            allocations: 1,
            reallocations: 1,
            deallocations: 1
        }
    );
}

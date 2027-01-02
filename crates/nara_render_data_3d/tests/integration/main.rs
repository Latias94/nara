use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};

thread_local! {
    pub(crate) static FAIL_NEXT_RESERVATION: Cell<bool> = const { Cell::new(false) };
    pub(crate) static DECODE_ALLOCATIONS: Cell<Option<usize>> = const { Cell::new(None) };
}

struct CountingAllocator;

// SAFETY: A thread may opt into a single null allocation result. All other
// requests, including all deallocations, are forwarded unchanged to System.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if FAIL_NEXT_RESERVATION
            .try_with(|fail| fail.replace(false))
            .unwrap_or(false)
        {
            return std::ptr::null_mut();
        }
        let _ = DECODE_ALLOCATIONS.try_with(|allocations| {
            if let Some(count) = allocations.get() {
                allocations.set(Some(count.saturating_add(1)));
            }
        });
        // SAFETY: The caller supplies a valid layout for this allocation.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: The pointer and layout came from the allocator above.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

mod assembly;
mod camera_foundation;
mod cloud_authoring;
mod culling_launch_criteria;
mod environment_3d;
mod ergonomics;
mod gi3d;
mod hydrology3d;
mod lighting3d;
mod meshlet;
#[cfg(feature = "model-scene")]
mod model_scene_auto_spring;
#[cfg(feature = "model-scene")]
mod model_scene_vrm_skeletal;
mod multi_mesh_3d;
mod multi_mesh_history;
mod reflection_capture3d;
mod surface_accumulation;
mod visibility;

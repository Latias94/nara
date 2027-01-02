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

#[test]
fn independent_pool_and_history_rings_reuse_bindings_until_retirement() {
    let mut cache = ResidencyCache::rotating(12);
    let pool = [GpuAllocation::default(), GpuAllocation::default()];
    let history = std::array::from_fn::<_, 3, _>(|_| GpuAllocation::default());
    let mut misses = 0;
    for frame in 0..24 {
        cache.begin_frame();
        let key = [pool[frame % 2].id(), history[frame % 3].id()];
        cache.get(key, &key, || misses += 1);
    }
    assert_eq!(misses, 6);
    drop(history);
    cache.begin_frame();
    assert!(cache.is_empty());
}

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

#[test]
fn degradation_and_recovery_allocate_nothing() {
    use nara_core::MemoryPressureLevel::{Critical, Elevated, Nominal};
    use nara_render_settings::{
        EffectDegradationConfig, EffectDegradationController, PlatformTier, RuntimeRenderProfile,
    };

    let profile = RuntimeRenderProfile::for_tier(PlatformTier::Desktop).resolve();
    let config = EffectDegradationConfig::default();
    let mut controller = EffectDegradationController::default();
    ALLOCATIONS.set(Some(0));
    for (pressure, scale, frames) in [
        (Nominal, Some(7_500), config.step_down_frames),
        (Elevated, None, config.step_down_frames),
        (Critical, None, 1),
        (Nominal, Some(10_000), 4 * config.cooldown_frames),
    ] {
        for _ in 0..frames {
            std::hint::black_box(controller.observe(&config, &profile, pressure, scale, true));
        }
    }
    assert_eq!(ALLOCATIONS.replace(None), Some(0));
    assert_eq!(controller.current_level(), 0);
}

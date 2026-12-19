//! Synchronous CPU workloads. Thread-local counters exclude libtest's worker
//! startup, reporting and output capture on other threads.
#![cfg(not(target_arch = "wasm32"))]

use nara_app::{App, FixedTime};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    sync::Mutex,
    time::Instant,
};

#[path = "perf_soak/animation.rs"]
mod animation;

#[path = "perf_soak/assets.rs"]
mod assets;

#[path = "perf_soak/audio.rs"]
mod audio;

#[path = "perf_soak/navigation.rs"]
mod navigation;

#[path = "perf_soak/network.rs"]
mod network;

#[path = "perf_soak/render.rs"]
mod render;

#[path = "perf_soak/simulation.rs"]
mod simulation;

#[derive(Default, Debug, Copy, Clone)]
struct AllocSnapshot {
    alloc_count: usize,
    dealloc_count: usize,
    realloc_count: usize,
    alloc_bytes: usize,
    dealloc_bytes: usize,
    live_bytes_delta: i64,
}

thread_local! {
    static COUNTERS: Cell<Option<AllocSnapshot>> = const { Cell::new(None) };
}

static MEASUREMENT: Mutex<()> = Mutex::new(());

struct CountingAllocator;

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

// Successful reallocations count once and charge both layouts.
fn record(new: usize, old: usize) {
    let _ = COUNTERS.try_with(|cell| {
        if let Some(mut m) = cell.get() {
            if old == 0 {
                m.alloc_count += 1;
            } else if new == 0 {
                m.dealloc_count += 1;
            } else {
                m.realloc_count += 1;
            }
            m.alloc_bytes += new;
            m.dealloc_bytes += old;
            m.live_bytes_delta += new as i64 - old as i64;
            cell.set(Some(m));
        }
    });
}

// SAFETY: System receives the original pointers, layouts and sizes unchanged.
// Accounting uses const-initialized, destructor-free TLS and never touches storage.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            record(layout.size(), 0);
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            record(layout.size(), 0);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        record(0, layout.size());
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !ptr.is_null() {
            record(new_size, layout.size());
        }
        ptr
    }
}

fn measure_allocs(f: impl FnOnce()) -> AllocSnapshot {
    let _lock = MEASUREMENT.lock().unwrap_or_else(|e| e.into_inner());
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            COUNTERS.set(None);
        }
    }
    let _reset = Reset;
    COUNTERS.set(Some(AllocSnapshot::default()));
    f();
    COUNTERS.take().unwrap()
}

#[track_caller]
fn steady(name: &str, ticks: usize, allocs: usize, reallocs: usize, mut tick: impl FnMut()) {
    let mut elapsed = std::time::Duration::ZERO;
    let m = measure_allocs(|| {
        let start = Instant::now();
        for _ in 0..ticks {
            tick()
        }
        elapsed = start.elapsed();
    });
    println!("{name} steady x{ticks} {elapsed:?} {m:?}");
    assert!(
        m.alloc_count <= allocs && m.realloc_count <= reallocs,
        "{name} exceeded {allocs} allocations / {reallocs} reallocations: {m:?}"
    );
    assert_eq!(m.live_bytes_delta, 0, "{name} retained memory: {m:?}");
}

#[track_caller]
fn soak(name: &str, cycles: usize, mut cycle: impl FnMut()) {
    cycle();
    cycle(); // Populate free lists and both sides of double-buffered queues.
    let mut live = 0;
    let mut peak = 0;
    for _ in 0..cycles {
        live += measure_allocs(&mut cycle).live_bytes_delta;
        peak = peak.max(live);
    }
    println!("{name} soak x{cycles} peak={peak} final={live} B");
    assert_eq!((peak, live), (0, 0), "{name} retained memory");
}

fn step(app: &mut App) {
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
}

use std::{
    collections::HashSet,
    sync::{
        LazyLock, RwLock,
        atomic::{AtomicU64, Ordering},
    },
};

static NEXT_ALLOCATION: AtomicU64 = AtomicU64::new(1);
static LIVE_ALLOCATIONS: LazyLock<RwLock<HashSet<GpuAllocationId>>> =
    LazyLock::new(|| RwLock::new(HashSet::new()));

/// Monotonic identity of a physical GPU allocation, including across device epochs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GpuAllocationId(u64);

impl GpuAllocationId {
    /// A resource outside the renderer's allocation registry.
    pub const UNTRACKED: Self = Self(0);

    /// Whether the renderer still owns the allocation. A cached binding does not keep it live.
    pub fn is_live(self) -> bool {
        LIVE_ALLOCATIONS.read().unwrap().contains(&self)
    }
}

/// Owns an identity for as long as the renderer retains the corresponding resource.
#[derive(Debug)]
pub struct GpuAllocation(GpuAllocationId);

impl Default for GpuAllocation {
    fn default() -> Self {
        let id = GpuAllocationId(
            NEXT_ALLOCATION
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                    next.checked_add(1)
                })
                .expect("GPU allocation ID space exhausted"),
        );
        LIVE_ALLOCATIONS.write().unwrap().insert(id);
        Self(id)
    }
}

impl GpuAllocation {
    pub const fn id(&self) -> GpuAllocationId {
        self.0
    }
}

impl Drop for GpuAllocation {
    fn drop(&mut self) {
        LIVE_ALLOCATIONS.write().unwrap().remove(&self.0);
    }
}

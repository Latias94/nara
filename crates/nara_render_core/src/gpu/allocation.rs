use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, LazyLock, PoisonError, RwLock,
        atomic::{AtomicU64, Ordering},
    },
};

static NEXT_ALLOCATION: AtomicU64 = AtomicU64::new(1);
static RETIREMENTS: AtomicU64 = AtomicU64::new(0);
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
        LIVE_ALLOCATIONS
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&self)
    }
}

/// Owns an identity for as long as the renderer retains the corresponding resource.
#[derive(Debug)]
pub struct GpuAllocation(GpuAllocationId);

impl Default for GpuAllocation {
    fn default() -> Self {
        let id = GpuAllocationId(
            NEXT_ALLOCATION
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                    next.checked_add(1)
                })
                .expect("GPU allocation ID space exhausted"),
        );
        LIVE_ALLOCATIONS
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id);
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
        LIVE_ALLOCATIONS
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.0);
        RETIREMENTS.fetch_add(1, Ordering::Release);
    }
}

/// Logical backing bytes reserved by resident allocations and encoded GPU work.
pub struct GpuByteBudget {
    limit: u64,
    used: Arc<AtomicU64>,
}

impl GpuByteBudget {
    pub fn new(limit: u64) -> Self {
        Self {
            limit,
            used: Arc::default(),
        }
    }

    pub const fn limit(&self) -> u64 {
        self.limit
    }

    pub fn used(&self) -> u64 {
        self.used.load(Ordering::Relaxed)
    }

    pub fn reserve(&self, bytes: u64) -> Option<GpuByteReservation> {
        self.used
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(bytes).filter(|&next| next <= self.limit)
            })
            .ok()?;
        Some(GpuByteReservation(Arc::new(ReservedBytes {
            bytes,
            used: self.used.clone(),
        })))
    }
}

/// Clones keep one reservation charged until its last owner, including submitted work, releases it.
#[derive(Clone)]
pub struct GpuByteReservation(Arc<ReservedBytes>);

impl GpuByteReservation {
    pub fn bytes(&self) -> u64 {
        self.0.bytes
    }
}

struct ReservedBytes {
    bytes: u64,
    used: Arc<AtomicU64>,
}

impl Drop for ReservedBytes {
    fn drop(&mut self) {
        self.used.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

/// Reuses bind groups while every bound allocation remains resident.
///
/// A layout and its sequence of allocation IDs identify the bindings. Include every resource
/// that can vary, in binding order, and use a dedicated layout for a different subresource,
/// buffer region, or binding configuration with the same IDs. A request with an untracked
/// allocation is created without caching.
#[derive(Default)]
pub struct ResidencyBindGroupCache {
    layouts: HashMap<wgpu::BindGroupLayout, HashMap<Vec<GpuAllocationId>, wgpu::BindGroup>>,
    retirements: u64,
}

impl ResidencyBindGroupCache {
    pub fn get_or_create(
        &mut self,
        layout: &wgpu::BindGroupLayout,
        allocations: &[GpuAllocationId],
        create: impl FnOnce() -> wgpu::BindGroup,
    ) -> wgpu::BindGroup {
        self.prune();
        if allocations.is_empty() || !allocations.iter().all(|id| id.is_live()) {
            return create();
        }
        if let Some(group) = self
            .layouts
            .get(layout)
            .and_then(|groups| groups.get(allocations))
        {
            return group.clone();
        }
        let group = create();
        self.layouts
            .entry(layout.clone())
            .or_default()
            .insert(allocations.to_vec(), group.clone());
        group
    }

    pub(super) fn prune(&mut self) {
        let retirements = RETIREMENTS.load(Ordering::Acquire);
        if self.retirements != retirements {
            let live = LIVE_ALLOCATIONS
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            self.layouts.retain(|_, groups| {
                groups.retain(|ids, _| ids.iter().all(|id| live.contains(id)));
                !groups.is_empty()
            });
            self.retirements = retirements;
        }
    }

    /// Releases all cached bind groups.
    pub fn clear(&mut self) {
        self.layouts.clear();
    }
}

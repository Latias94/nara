use std::{
    collections::{HashMap, HashSet},
    sync::{
        LazyLock, PoisonError, RwLock,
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

pub use nara_render_settings::{GpuByteBudget, GpuByteReservation};

/// Renderer-owned submission clock, independent of simulation and packet frame indices.
#[derive(Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct SubmissionSequence(u64);
impl SubmissionSequence {
    pub fn advance(&mut self) -> u64 {
        self.0 = self.0.saturating_add(1);
        self.0
    }
    pub fn current(self) -> u64 {
        self.0
    }
}

type ResidentBinding<V> = (Vec<Option<GpuAllocationId>>, V, u64);

/// One entry per exact layout/resource key. Tokens guard residency independently of handles.
/// Use `begin_frame` once per submission, including while an effect is idle.
pub struct ResidencyBindGroupCache<
    K = (wgpu::BindGroupLayout, Vec<GpuAllocationId>),
    V = wgpu::BindGroup,
> {
    entries: HashMap<K, ResidentBinding<V>>,
    clock: SubmissionSequence,
    retirements: u64,
    capacity: usize,
    ttl: u64,
}
impl<K, V> Default for ResidencyBindGroupCache<K, V> {
    fn default() -> Self {
        Self::new(64, 3)
    }
}
impl<K, V> ResidencyBindGroupCache<K, V> {
    pub fn new(capacity: usize, ttl: u64) -> Self {
        Self {
            entries: HashMap::new(),
            clock: Default::default(),
            retirements: 0,
            capacity,
            ttl,
        }
    }
    pub fn clear(&mut self) {
        self.entries.clear();
    }
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    pub fn binds(&self, id: GpuAllocationId) -> bool {
        self.entries
            .values()
            .any(|(ids, ..)| ids.contains(&Some(id)))
    }
    pub fn begin_frame(&mut self) {
        self.clock.advance();
        self.prune(true);
    }
    fn prune(&mut self, age: bool) {
        let retired = RETIREMENTS.load(Ordering::Acquire);
        if retired != self.retirements || age {
            // Release the registry read lock before dropping any user-owned key or value.
            self.entries.retain(|_, (ids, _, used)| {
                self.clock.current() - *used <= self.ttl
                    && (self.retirements == retired || ids.iter().flatten().all(|id| id.is_live()))
            });
            self.retirements = retired;
        }
    }
}
impl<K: Eq + std::hash::Hash + Clone, V: Clone> ResidencyBindGroupCache<K, V> {
    /// Exact keys include any varying texture views, binding ranges, samplers and variants.
    /// An empty token list is suitable for resources owned directly by the pass.
    pub fn get(&mut self, key: K, ids: &[GpuAllocationId], create: impl FnOnce() -> V) -> V {
        self.lookup(key, ids.iter().copied().map(Some), create)
    }
    pub fn optional<const N: usize>(
        &mut self,
        key: K,
        ids: [Option<GpuAllocationId>; N],
        create: impl FnOnce() -> V,
    ) -> V {
        self.lookup(key, ids.into_iter(), create)
    }
    fn lookup(
        &mut self,
        key: K,
        ids: impl Iterator<Item = Option<GpuAllocationId>> + Clone,
        create: impl FnOnce() -> V,
    ) -> V {
        self.prune(false);
        let now = self.clock.current();
        if let Some((tokens, value, used)) = self.entries.get_mut(&key)
            && ids.clone().eq(tokens.iter().copied())
        {
            *used = now;
            return value.clone();
        }
        let value = create();
        if self.capacity > 0 && ids.clone().flatten().all(GpuAllocationId::is_live) {
            if self.entries.len() >= self.capacity
                && !self.entries.contains_key(&key)
                && let Some(oldest) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, (_, _, used))| *used)
                    .map(|(key, _)| key.clone())
            {
                self.entries.remove(&oldest);
            }
            self.entries
                .insert(key, (ids.collect(), value.clone(), now));
        }
        value
    }
}
impl ResidencyBindGroupCache {
    pub fn get_or_create(
        &mut self,
        layout: &wgpu::BindGroupLayout,
        ids: &[GpuAllocationId],
        create: impl FnOnce() -> wgpu::BindGroup,
    ) -> wgpu::BindGroup {
        if ids.is_empty() {
            return create();
        }
        self.get((layout.clone(), ids.to_vec()), ids, create)
    }
}

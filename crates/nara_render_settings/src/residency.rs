//! Allocation identities and bounded cache policy shared across renderer submissions.

use std::{
    borrow::Borrow,
    collections::{HashMap, HashSet},
    hash::{Hash, Hasher},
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

    /// Monotonic counter incremented whenever any [`GpuAllocation`] is dropped.
    pub fn retirement_epoch() -> u64 {
        RETIREMENTS.load(Ordering::Acquire)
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
pub struct ResidencyCache<K, V> {
    entries: HashMap<K, ResidentBinding<V>>,
    clock: SubmissionSequence,
    retirements: u64,
    capacity: usize,
    ttl: u64,
}
impl<K, V> Default for ResidencyCache<K, V> {
    fn default() -> Self {
        Self::new(64, 4)
    }
}
impl<K, V> ResidencyCache<K, V> {
    pub fn new(capacity: usize, ttl: u64) -> Self {
        Self {
            entries: HashMap::new(),
            clock: Default::default(),
            retirements: 0,
            capacity,
            ttl,
        }
    }
    /// A history ring can rotate independently of pooled textures and upload pages.
    /// Allow one full cache turnover between visits, still evicting retired allocations immediately.
    pub fn rotating(capacity: usize) -> Self {
        Self::new(capacity, capacity as u64)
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
    /// Evicts entries backed by retired allocations without advancing this cache's frame clock.
    pub fn prune_retired(&mut self) {
        self.prune(false);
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
impl<K: Eq + Hash, V: Clone> ResidencyCache<K, V> {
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
        if let Some(value) = self.hit(&key, ids.clone()) {
            return value;
        }
        self.insert(key, ids, create())
    }

    fn hit<Q: Hash + Eq + ?Sized>(
        &mut self,
        key: &Q,
        ids: impl Iterator<Item = Option<GpuAllocationId>>,
    ) -> Option<V>
    where
        K: Borrow<Q>,
    {
        self.prune(false);
        if let Some((tokens, value, used)) = self.entries.get_mut(key)
            && ids.eq(tokens.iter().copied())
        {
            *used = self.clock.current();
            return Some(value.clone());
        }
        None
    }

    fn insert(
        &mut self,
        key: K,
        ids: impl Iterator<Item = Option<GpuAllocationId>> + Clone,
        value: V,
    ) -> V {
        let now = self.clock.current();
        if self.capacity > 0 && ids.clone().flatten().all(GpuAllocationId::is_live) {
            let mut tokens = Vec::new();
            if tokens.try_reserve_exact(ids.size_hint().0).is_err() {
                return value;
            }
            for id in ids {
                if tokens.try_reserve(1).is_err() {
                    return value;
                }
                tokens.push(id);
            }
            if self.entries.len() >= self.capacity
                && !self.entries.contains_key(&key)
                && let Some(oldest) = self.entries.values().map(|(_, _, used)| *used).min()
            {
                self.entries
                    .extract_if(|_, (_, _, used)| *used == oldest)
                    .next();
            }
            if self.entries.try_reserve(1).is_err() {
                return value;
            }
            self.entries.insert(key, (tokens, value.clone(), now));
        }
        value
    }
}
impl<L: Clone + Eq + Hash, V: Clone> ResidencyCache<(L, Vec<GpuAllocationId>), V> {
    pub fn get_or_create(
        &mut self,
        layout: &L,
        ids: &[GpuAllocationId],
        create: impl FnOnce() -> V,
    ) -> V {
        if ids.is_empty() {
            return create();
        }
        self.get_or_create_borrowed(layout, ids, ids.iter().copied().map(Some), create)
    }
}

// A tuple of references cannot be borrowed directly from an owned tuple. Both representations
// expose the same layout and slice to HashMap, preserving tuple hashing and exact equality.
trait BindingKey<L, R> {
    fn parts(&self) -> (&L, &[R]);
}
impl<L, R> BindingKey<L, R> for (L, Vec<R>) {
    fn parts(&self) -> (&L, &[R]) {
        (&self.0, &self.1)
    }
}
impl<L, R> BindingKey<L, R> for (&L, &[R]) {
    fn parts(&self) -> (&L, &[R]) {
        *self
    }
}
impl<'a, L: 'a, R: 'a> Borrow<dyn BindingKey<L, R> + 'a> for (L, Vec<R>) {
    fn borrow(&self) -> &(dyn BindingKey<L, R> + 'a) {
        self
    }
}
impl<L: Hash, R: Hash> Hash for dyn BindingKey<L, R> + '_ {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.parts().hash(state);
    }
}
impl<L: Eq, R: Eq> PartialEq for dyn BindingKey<L, R> + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.parts() == other.parts()
    }
}
impl<L: Eq, R: Eq> Eq for dyn BindingKey<L, R> + '_ {}

impl<L: Clone + Eq + Hash, R: Clone + Eq + Hash, V: Clone> ResidencyCache<(L, Vec<R>), V> {
    /// Looks up a stack slice without allocating an owned key or token list on hits.
    /// Pass an empty iterator for resources wholly owned by the caller.
    pub fn get_or_create_borrowed(
        &mut self,
        layout: &L,
        resources: &[R],
        ids: impl IntoIterator<Item = Option<GpuAllocationId>, IntoIter: Clone>,
        create: impl FnOnce() -> V,
    ) -> V {
        let ids = ids.into_iter();
        let query = (layout, resources);
        if let Some(value) = self.hit(&query as &dyn BindingKey<L, R>, ids.clone()) {
            return value;
        }
        let value = create();
        if self.capacity == 0 {
            return value;
        }
        let mut owned = Vec::new();
        if owned.try_reserve_exact(resources.len()).is_err() {
            return value;
        }
        owned.extend_from_slice(resources);
        self.insert((layout.clone(), owned), ids, value)
    }
}

//! Typed asset dependency graph and RAII [`AssetLease`] residency pins.

use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    sync::{Arc, PoisonError, RwLock},
};

use crate::{AssetProductRef, NpakEntryKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AssetDependencyKind {
    /// The owner requires this product while it is in use.
    Hard,
    /// An optional link that can be loaded on demand and does not pin its target.
    Weak,
    /// The product is required during preparation and remains pinned with the owner.
    Preload,
}

impl AssetDependencyKind {
    #[must_use]
    pub const fn is_required(self) -> bool {
        matches!(self, Self::Hard | Self::Preload)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AssetDependencyEdge {
    pub target: AssetProductRef,
    pub expected_kind: Option<NpakEntryKind>,
    pub kind: AssetDependencyKind,
    embedded: bool,
}

impl AssetDependencyEdge {
    #[must_use]
    pub const fn new(
        target: AssetProductRef,
        expected_kind: Option<NpakEntryKind>,
        kind: AssetDependencyKind,
    ) -> Self {
        Self {
            target,
            expected_kind,
            kind,
            embedded: false,
        }
    }

    /// True when the loader or importer depends on the product's bytes. These dependencies
    /// require resident source bytes without a separate typed asset slot.
    #[must_use]
    pub const fn is_embedded(self) -> bool {
        self.embedded
    }

    #[cfg(feature = "runtime")]
    pub const fn embedded(target: AssetProductRef, expected_kind: Option<NpakEntryKind>) -> Self {
        Self {
            embedded: true,
            ..Self::new(target, expected_kind, AssetDependencyKind::Hard)
        }
    }
}

pub fn normalize_edges(edges: &mut Vec<AssetDependencyEdge>) {
    edges.sort_unstable_by_key(|edge| {
        let tag = edge.expected_kind.map(|kind| match kind {
            NpakEntryKind::Custom(tag) => (true, tag),
            kind => (false, kind.to_wire()),
        });
        (edge.target, edge.kind, tag, edge.embedded)
    });
    edges.dedup();
}

/// Product dependencies and their reverse index. Mutation takes an exclusive borrow, so ECS
/// readers always see both indices at the same revision when accessed through [`crate::AssetServer`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AssetDependencyGraph {
    forward: BTreeMap<AssetProductRef, Vec<AssetDependencyEdge>>,
    reverse: BTreeMap<AssetProductRef, BTreeSet<AssetProductRef>>,
    revision: u64,
}

impl AssetDependencyGraph {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Advances whenever a product's outgoing edges change.
    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    pub fn set_dependencies(
        &mut self,
        owner: AssetProductRef,
        edges: impl IntoIterator<Item = AssetDependencyEdge>,
    ) {
        let mut edges: Vec<_> = edges.into_iter().collect();
        normalize_edges(&mut edges);
        if self.dependencies_of(owner) == edges {
            return;
        }
        self.remove_edges(owner);
        if !edges.is_empty() {
            for edge in &edges {
                self.reverse.entry(edge.target).or_default().insert(owner);
            }
            self.forward.insert(owner, edges);
        }
        self.revision = self.revision.saturating_add(1);
    }

    #[must_use]
    pub fn dependencies_of(&self, owner: AssetProductRef) -> &[AssetDependencyEdge] {
        self.forward.get(&owner).map_or(&[], Vec::as_slice)
    }

    #[must_use]
    pub fn dependents_of(&self, target: AssetProductRef) -> Vec<AssetProductRef> {
        self.reverse
            .get(&target)
            .into_iter()
            .flatten()
            .copied()
            .collect()
    }

    /// Returns all reachable dependencies, sorted by product key and excluding the root.
    #[must_use]
    pub fn transitive_dependencies(&self, root: AssetProductRef) -> Vec<AssetProductRef> {
        self.walk_dependencies(root, |_| true).into_iter().collect()
    }

    /// Returns all reachable dependents, sorted by product key and excluding the target.
    #[must_use]
    pub fn transitive_dependents(&self, target: AssetProductRef) -> Vec<AssetProductRef> {
        walk(target, |product| {
            self.reverse.get(&product).into_iter().flatten().copied()
        })
        .into_iter()
        .collect()
    }

    /// Removes the owner's outgoing edges. Other owners' links to this product remain valid.
    pub fn remove_owner(&mut self, owner: AssetProductRef) {
        if self.remove_edges(owner) {
            self.revision = self.revision.saturating_add(1);
        }
    }

    fn remove_edges(&mut self, owner: AssetProductRef) -> bool {
        let Some(edges) = self.forward.remove(&owner) else {
            return false;
        };
        for edge in edges {
            if let Entry::Occupied(mut entry) = self.reverse.entry(edge.target) {
                entry.get_mut().remove(&owner);
                if entry.get().is_empty() {
                    entry.remove();
                }
            }
        }
        true
    }

    fn walk_dependencies(
        &self,
        root: AssetProductRef,
        follow: impl Fn(AssetDependencyKind) -> bool,
    ) -> BTreeSet<AssetProductRef> {
        walk(root, |product| {
            self.dependencies_of(product)
                .iter()
                .filter(|edge| follow(edge.kind))
                .map(|edge| edge.target)
        })
    }
}

fn walk<I: IntoIterator<Item = AssetProductRef>>(
    root: AssetProductRef,
    neighbors: impl Fn(AssetProductRef) -> I,
) -> BTreeSet<AssetProductRef> {
    let mut visited = BTreeSet::from([root]);
    let mut pending = vec![root];
    while let Some(product) = pending.pop() {
        pending.extend(
            neighbors(product)
                .into_iter()
                .filter(|&next| visited.insert(next)),
        );
    }
    visited.remove(&root);
    visited
}

pub(crate) type LeaseCounts = RwLock<BTreeMap<AssetProductRef, usize>>;

/// Shared reference counts for one asset server. Cloning the registry shares its pins.
#[derive(Debug, Default, Clone)]
pub struct AssetLeaseRegistry(pub(crate) Arc<LeaseCounts>);

/// Holds the participating registries read-locked until resident removal is complete.
/// Release this guard before dropping retired values or acquiring any leases.
pub struct AssetLeaseReadGuard<'a>(
    Vec<std::sync::RwLockReadGuard<'a, BTreeMap<AssetProductRef, usize>>>,
);

impl AssetLeaseReadGuard<'_> {
    pub fn products(&self) -> impl Iterator<Item = AssetProductRef> + '_ {
        self.0.iter().flat_map(|pins| pins.keys().copied())
    }
}

impl AssetLeaseRegistry {
    /// Acquire after the storage mutex, in allocation order across all mounts.
    pub fn read_for_eviction(mounts: &[Arc<Self>]) -> AssetLeaseReadGuard<'_> {
        let mut counts: Vec<_> = mounts.iter().map(|mount| &mount.0).collect();
        counts.sort_unstable_by_key(|pins| Arc::as_ptr(pins));
        counts.dedup_by(|a, b| Arc::ptr_eq(a, b));
        AssetLeaseReadGuard(
            counts
                .into_iter()
                .map(|pins| {
                    pins.read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                })
                .collect(),
        )
    }

    /// A point-in-time snapshot for reporting only.
    #[must_use]
    pub fn pinned_products(mounts: Vec<Arc<Self>>) -> BTreeSet<AssetProductRef> {
        Self::read_for_eviction(&mounts).products().collect()
    }

    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn acquire(&self, target: AssetProductRef) -> AssetLease {
        self.pin(Arc::new([target]))
    }

    pub fn acquire_closure(
        &self,
        root: AssetProductRef,
        graph: &AssetDependencyGraph,
    ) -> AssetLease {
        let mut products = graph.walk_dependencies(root, AssetDependencyKind::is_required);
        products.insert(root);
        self.pin(products.into_iter().collect())
    }

    /// Pins a prepared snapshot's root and direct products, following the current required edges
    /// below those products. A cycle back to the root keeps using the snapshot's direct links.
    pub fn acquire_closure_with_dependencies(
        &self,
        root: AssetProductRef,
        direct: &[AssetProductRef],
        graph: &AssetDependencyGraph,
    ) -> AssetLease {
        let mut products = walk(root, |owner| {
            let (direct, edges): (&[_], &[_]) = if owner == root {
                (direct, &[])
            } else {
                (&[], graph.dependencies_of(owner))
            };
            direct.iter().copied().chain(
                edges
                    .iter()
                    .filter(|edge| edge.kind.is_required())
                    .map(|edge| edge.target),
            )
        });
        products.insert(root);
        self.pin(products.into_iter().collect())
    }

    /// Pins a set of already resolved products once each.
    pub fn acquire_products(
        &self,
        products: impl IntoIterator<Item = AssetProductRef>,
    ) -> AssetLease {
        let mut products = products.into_iter().peekable();
        let Some(first) = products.next() else {
            return self.pin(Arc::default());
        };
        if products.peek().is_none() {
            return self.acquire(first);
        }
        let mut products: Vec<_> = std::iter::once(first).chain(products).collect();
        products.sort_unstable();
        products.dedup();
        self.pin(products.into())
    }

    #[must_use]
    pub fn lease_count(&self, target: AssetProductRef) -> usize {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&target)
            .copied()
            .unwrap_or_default()
    }

    #[must_use]
    pub fn is_leased(&self, target: AssetProductRef) -> bool {
        self.lease_count(target) != 0
    }

    #[must_use]
    pub fn leased_products(&self) -> Vec<AssetProductRef> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .copied()
            .collect()
    }

    /// Returns a sorted snapshot of unpinned resident products. Eviction must recheck the pins
    /// when it removes a candidate.
    #[must_use]
    pub fn evictable_candidates(
        &self,
        resident: impl IntoIterator<Item = AssetProductRef>,
    ) -> Vec<AssetProductRef> {
        let mut resident: Vec<_> = resident.into_iter().collect();
        resident.sort_unstable();
        resident.dedup();
        let counts = self.0.read().unwrap_or_else(PoisonError::into_inner);
        resident.retain(|reference| !counts.contains_key(reference));
        resident
    }

    #[cfg(feature = "runtime")]
    pub fn take_unleased<T: crate::Asset>(
        &self,
        target: AssetProductRef,
        store: &mut crate::Assets<T>,
        handle: crate::Handle<T>,
    ) -> Option<T> {
        let counts = self.0.read().unwrap_or_else(PoisonError::into_inner);
        if counts.contains_key(&target) {
            return None;
        }
        // Move the slot out atomically. Destructors, state events and graph
        // updates run only after this guard has been released.
        store.remove(handle)
    }

    fn pin(&self, products: Arc<[AssetProductRef]>) -> AssetLease {
        let mut counts = self.0.write().unwrap_or_else(PoisonError::into_inner);
        for &product in &*products {
            *counts.entry(product).or_default() += 1;
        }
        AssetLease {
            registry: self.clone(),
            products,
        }
    }
}

/// Pins the exact products selected at acquisition. Each clone holds an independent reference.
#[derive(Debug)]
#[must_use = "dropping the lease immediately releases its residency pins"]
pub struct AssetLease {
    registry: AssetLeaseRegistry,
    products: Arc<[AssetProductRef]>,
}

impl AssetLease {
    #[must_use]
    pub fn products(&self) -> &[AssetProductRef] {
        &self.products
    }
}

impl Clone for AssetLease {
    fn clone(&self) -> Self {
        self.registry.pin(self.products.clone())
    }
}

impl Drop for AssetLease {
    fn drop(&mut self) {
        let mut counts = self
            .registry
            .0
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        for &product in &*self.products {
            if let Entry::Occupied(mut entry) = counts.entry(product) {
                if *entry.get() > 1 {
                    *entry.get_mut() -= 1;
                } else {
                    entry.remove();
                }
            }
        }
    }
}

//! Caller-polled readiness and residency pins for groups of asset products.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use AssetDependencyImportance::{Ignored, OptionalDeferred};
use AssetSetBlockingReason as Reason;
use nara_ecs::World;

use crate::{
    AssetDependencyEdge, AssetDependencyKind, AssetId, AssetLease, AssetProductRef, AssetResidency,
    AssetServer, AssetStates, AssetVersion, LoadState, NpakEntryKind, RuntimeAssetMode,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AssetDependencyImportance {
    #[default]
    Required,
    OptionalDeferred,
    Ignored,
}

/// Source-specific rules take precedence over dependency kind, then entry kind.
/// By default even weak links are required. Roots are always required.
#[derive(Clone, Debug, Default)]
pub struct AssetSetDependencyFilter {
    pub assets: BTreeMap<AssetId, AssetDependencyImportance>,
    pub dependency_kinds: BTreeMap<AssetDependencyKind, AssetDependencyImportance>,
    pub entry_kinds: HashMap<NpakEntryKind, AssetDependencyImportance>,
}

impl AssetSetDependencyFilter {
    pub fn classify(&self, edge: &AssetDependencyEdge) -> AssetDependencyImportance {
        let entry_kind = edge
            .expected_kind
            .and_then(|kind| self.entry_kinds.get(&kind));
        self.assets
            .get(&edge.target.source_id())
            .or_else(|| self.dependency_kinds.get(&edge.kind))
            .or(entry_kind)
            .copied()
            .unwrap_or_default()
    }
}

#[derive(Clone, Debug, Default)]
#[must_use]
pub struct AssetSetRequest {
    pub roots: Vec<AssetProductRef>,
    pub dependency_filter: AssetSetDependencyFilter,
    pub expected_kinds: BTreeMap<AssetProductRef, NpakEntryKind>,
    /// When specified, only this AssetServer mount may publish a generation.
    pub source_generation: Option<u64>,
}

impl AssetSetRequest {
    pub fn from_sources(roots: impl IntoIterator<Item = AssetId>) -> Self {
        Self::from_products(roots.into_iter().map(AssetProductRef::primary))
    }

    pub fn from_products(roots: impl IntoIterator<Item = AssetProductRef>) -> Self {
        let roots: BTreeSet<_> = roots.into_iter().collect();
        Self {
            roots: roots.into_iter().collect(),
            ..Self::default()
        }
    }

    pub fn with_filter(mut self, filter: AssetSetDependencyFilter) -> Self {
        self.dependency_filter = filter;
        self
    }

    pub fn with_optional_asset(mut self, id: AssetId) -> Self {
        self.dependency_filter.assets.insert(id, OptionalDeferred);
        self
    }

    pub fn with_optional_dependency_kind(mut self, kind: AssetDependencyKind) -> Self {
        self.dependency_filter
            .dependency_kinds
            .insert(kind, OptionalDeferred);
        self
    }

    pub fn with_optional_entry_kind(mut self, kind: NpakEntryKind) -> Self {
        self.dependency_filter
            .entry_kinds
            .insert(kind, OptionalDeferred);
        self
    }

    pub fn with_expected_kind(mut self, id: AssetProductRef, kind: NpakEntryKind) -> Self {
        self.expected_kinds.insert(id, kind);
        self
    }

    pub fn with_source_generation(mut self, generation: impl Into<Option<u64>>) -> Self {
        self.source_generation = generation.into();
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AssetSetBlockingReason {
    Pending,
    MissingSegment {
        segment_id: Option<String>,
    },
    Failed {
        message: String,
    },
    ConflictingKinds {
        first: NpakEntryKind,
        second: NpakEntryKind,
    },
    KindMismatch {
        expected: NpakEntryKind,
        actual: NpakEntryKind,
    },
    MissingProduct,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssetSetBlockingPath {
    pub chain: Vec<AssetProductRef>,
    pub reason: AssetSetBlockingReason,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AssetSetAttempt {
    Ready {
        revision: u64,
    },
    #[default]
    Pending,
    Failed,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AssetSetStatus {
    pub usable_revision: Option<u64>,
    pub latest_attempt: AssetSetAttempt,
    blocking_paths: Vec<AssetSetBlockingPath>,
    pending: Vec<AssetProductRef>,
    failed: Vec<AssetProductRef>,
    pub optional_missing: Vec<AssetProductRef>,
    pub stale: bool,
}

impl AssetSetStatus {
    pub fn pending_products(&self) -> &[AssetProductRef] {
        &self.pending
    }

    pub fn failed_products(&self) -> &[AssetProductRef] {
        &self.failed
    }

    pub fn blocking_paths(&self) -> &[AssetSetBlockingPath] {
        &self.blocking_paths
    }

    pub fn pending_sources(&self) -> Vec<AssetId> {
        let mut sources: Vec<_> = self.pending.iter().map(|p| p.source_id()).collect();
        sources.dedup();
        sources
    }

    pub fn is_usable(&self) -> bool {
        self.usable_revision.is_some()
    }

    pub fn is_up_to_date(&self) -> bool {
        matches!(self.latest_attempt, AssetSetAttempt::Ready { .. })
    }

    fn block(&mut self, chain: Vec<AssetProductRef>, reason: AssetSetBlockingReason) {
        let id = *chain.last().expect("a blocking path includes its root");
        match &reason {
            Reason::Pending | Reason::MissingSegment { .. } => self.pending.push(id),
            _ => self.failed.push(id),
        }
        self.blocking_paths
            .push(AssetSetBlockingPath { chain, reason });
    }
}

/// A subscription holds one pin per exact required product, including auxiliary products.
#[derive(Debug)]
pub struct AssetSetLease {
    pub products: Vec<AssetProductRef>,
    pub generation: u64,
    pins: AssetLease,
    versions: Vec<Option<AssetVersion>>,
    mount: u64,
    removal_epoch: u64,
}

struct Member {
    parent: Option<AssetProductRef>,
    expected: Option<NpakEntryKind>,
    required: bool,
    typed: bool,
    conflict: Option<NpakEntryKind>,
}

impl Member {
    fn require_kind(&mut self, kind: Option<NpakEntryKind>) {
        if let Some(kind) = kind {
            let first = *self.expected.get_or_insert(kind);
            if first != kind {
                self.conflict = Some(kind);
            }
        }
    }
}

#[derive(Default)]
struct Closure {
    key: Option<(u64, u64)>,
    members: BTreeMap<AssetProductRef, Member>,
    required: Vec<AssetProductRef>,
}

impl Closure {
    fn refresh(&mut self, request: &AssetSetRequest, server: &AssetServer) {
        let graph = server.dependency_graph();
        let key = (graph.revision(), server.runtime_source_generation());
        if self.key == Some(key) {
            return;
        }
        self.members.clear();
        let filter = &request.dependency_filter;
        let expected = |key| request.expected_kinds.get(&key).copied();
        let indexed_kind = |key| {
            let backend = server.runtime_source()?.backend();
            if filter.entry_kinds.is_empty() || backend.mode() != RuntimeAssetMode::Cooked {
                return None;
            }
            backend.product_kind(key).ok().flatten()
        };
        let mut queue = VecDeque::new();
        for &root in &request.roots {
            queue.push_back((root, None, None, true));
        }
        let mut deferred = VecDeque::new();
        for required in [true, false] {
            while let Some((product, parent, expected_kind, typed)) = queue.pop_front() {
                if let Some(member) = self.members.get_mut(&product) {
                    if member.required == required {
                        member.typed |= typed;
                        member.require_kind(expected_kind);
                    }
                    continue;
                }
                let mut member = Member {
                    parent,
                    expected: expected(product),
                    required,
                    typed,
                    conflict: None,
                };
                member.require_kind(expected_kind);
                self.members.insert(product, member);
                for mut edge in graph.dependencies_of(product).iter().copied() {
                    let next = (
                        edge.target,
                        Some(product),
                        edge.expected_kind,
                        !edge.is_embedded(),
                    );
                    edge.expected_kind = expected(edge.target)
                        .or(edge.expected_kind)
                        .or_else(|| indexed_kind(edge.target));
                    match filter.classify(&edge) {
                        Ignored => {}
                        OptionalDeferred if required => deferred.push_back(next),
                        _ => queue.push_back(next),
                    }
                }
            }
            std::mem::swap(&mut queue, &mut deferred);
        }
        let required = self.members.iter().filter(|(_, member)| member.required);
        self.required = required.map(|(&product, _)| product).collect();
        self.key = Some(key);
    }

    fn chain(&self, product: AssetProductRef) -> Vec<AssetProductRef> {
        let parents = |key: &AssetProductRef| self.members[key].parent;
        let mut chain: Vec<_> = std::iter::successors(Some(product), parents).collect();
        chain.reverse();
        chain
    }
}

fn live_version(world: &World, id: crate::AssetHandleId) -> Option<AssetVersion> {
    let states = world.resource::<AssetStates>();
    let slot = states.published_slot_revision(id)?;
    if crate::runtime_asset_slot_revision(world, id)? != *slot {
        return None;
    }
    states.version(id)
}

fn probe(
    world: &World,
    product: AssetProductRef,
    member: &Member,
    generation: Option<u64>,
) -> Result<Option<AssetVersion>, Reason> {
    let expected = member.expected;
    if let (Some(first), Some(second)) = (expected, member.conflict) {
        return Err(Reason::ConflictingKinds { first, second });
    }
    let server = world.resource::<AssetServer>();
    let source = server.runtime_source();
    if let (Some(expected), Some(source)) = (expected, source)
        && let Ok(Some(actual)) = source.backend().product_kind(product)
        && actual != expected
    {
        return Err(Reason::KindMismatch { expected, actual });
    }
    let handle = server.product_handle_id(product).filter(|_| member.typed);
    let state = handle.and_then(|id| world.resource::<AssetStates>().state(id));
    let cold = |_key: AssetProductRef| Reason::MissingSegment {
        #[cfg(feature = "cooked-portable")]
        segment_id: source
            .and_then(|s| s.backend().segment_id(_key))
            .map(|id| id.0.to_string()),
        #[cfg(not(feature = "cooked-portable"))]
        segment_id: None,
    };
    match state.map(|s| s.load_state()) {
        Some(LoadState::Loading) => return Err(Reason::Pending),
        Some(LoadState::NotResident { reference }) => return Err(cold(*reference)),
        Some(LoadState::Failed { message }) => {
            return Err(Reason::Failed {
                message: message.clone(),
            });
        }
        Some(LoadState::Removed) => return Err(Reason::MissingProduct),
        _ => {}
    }
    let residency = source.map(|s| s.residency(product, expected));
    match residency {
        Some(AssetResidency::Cold(key)) => Err(cold(key)),
        Some(AssetResidency::Missing(_)) => Err(Reason::MissingProduct),
        Some(AssetResidency::Error(error)) => Err(match error.kind_mismatch() {
            Some((expected, actual)) => Reason::KindMismatch { expected, actual },
            None => Reason::Failed {
                message: error.to_string(),
            },
        }),
        Some(AssetResidency::Resident) if !member.typed => Ok(None),
        _ => state
            .filter(|s| generation.is_none_or(|g| g == s.published_source_generation))
            .and_then(|_| live_version(world, handle?))
            .map(Some)
            .ok_or(Reason::Pending),
    }
}

#[derive(Default)]
struct Subscription {
    request: AssetSetRequest,
    closure: Closure,
    status: AssetSetStatus,
    lease: Option<AssetSetLease>,
    revision: u64,
}

impl Subscription {
    fn poll(&mut self, world: &World) -> &AssetSetStatus {
        let server = world.resource::<AssetServer>();
        let states = world.resource::<AssetStates>();
        let mount = server.runtime_source_generation();
        // A failed refresh can retain its slot. Explicit removal ends the old lease even
        // when the replacement graph or mount no longer includes the removed member.
        if self.lease.as_ref().is_some_and(|lease| {
            let mut members = lease.pins.products().iter().zip(&lease.versions);
            members.any(|(&product, version)| {
                version.is_some()
                    && server.product_handle_id(product).is_none_or(|id| {
                        !states.request_is_current(id, lease.removal_epoch)
                            || live_version(world, id).is_none()
                    })
            })
        }) {
            self.lease = None;
        }
        let mut status = AssetSetStatus {
            usable_revision: self.lease.as_ref().map(|lease| lease.generation),
            ..Default::default()
        };
        let mut versions = Vec::new();
        let old = self.lease.as_ref();
        let mount_matches = self.request.source_generation.is_none_or(|g| g == mount);
        let candidate = if !mount_matches {
            for &root in &self.request.roots {
                status.block(vec![root], Reason::Pending);
            }
            None
        } else {
            self.closure.refresh(&self.request, server);
            let products = &self.closure.required;
            let needs_pins = old.is_none_or(|lease| lease.pins.products() != products.as_slice());
            let pins = (needs_pins || self.status.stale)
                .then(|| server.leases().acquire_products(products.iter().copied()));
            for (&product, member) in &self.closure.members {
                let generation = self.request.source_generation;
                match probe(world, product, member, generation) {
                    Ok(version) if member.required => versions.push(version),
                    Ok(_) => {}
                    Err(reason) if member.required => {
                        status.block(self.closure.chain(product), reason)
                    }
                    Err(_) => status.optional_missing.push(product),
                }
            }
            pins
        };
        if !status.failed.is_empty() {
            status.latest_attempt = AssetSetAttempt::Failed;
        } else if mount_matches && status.pending.is_empty() {
            let changed =
                old.is_none_or(|lease| lease.mount != mount || lease.versions != versions);
            if changed || candidate.is_some() {
                let pins = candidate.unwrap_or_else(|| old.unwrap().pins.clone());
                let products = pins.products().to_vec();
                self.revision += 1;
                let generation = self.revision;
                self.lease = Some(AssetSetLease {
                    products,
                    generation,
                    pins,
                    versions,
                    mount,
                    removal_epoch: AssetStates::removal_epoch(),
                });
                status.usable_revision = Some(generation);
            }
            status.latest_attempt = AssetSetAttempt::Ready {
                revision: status.usable_revision.unwrap(),
            };
        }
        status.stale = status.is_usable() && !status.is_up_to_date();
        self.status = status;
        &self.status
    }
}

/// Poll against one asset server and its states. Dropping the tracker releases all pins.
#[derive(Default)]
pub struct AssetSetTracker {
    subscriptions: BTreeMap<u64, Subscription>,
    next: u64,
}

impl AssetSetTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn subscribe(&mut self, mut request: AssetSetRequest) -> u64 {
        request.roots.sort_unstable();
        request.roots.dedup();
        self.next += 1;
        self.subscriptions.entry(self.next).or_default().request = request;
        self.next
    }

    pub fn poll(&mut self, id: u64, world: &World) -> Option<&AssetSetStatus> {
        Some(self.subscriptions.get_mut(&id)?.poll(world))
    }

    pub fn poll_all(&mut self, world: &World) {
        for subscription in self.subscriptions.values_mut() {
            subscription.poll(world);
        }
    }

    pub fn status(&self, id: u64) -> Option<&AssetSetStatus> {
        Some(&self.subscriptions.get(&id)?.status)
    }

    pub fn lease(&self, id: u64) -> Option<&AssetSetLease> {
        self.subscriptions.get(&id)?.lease.as_ref()
    }

    pub fn cancel(&mut self, id: u64) -> bool {
        self.subscriptions.remove(&id).is_some()
    }
}

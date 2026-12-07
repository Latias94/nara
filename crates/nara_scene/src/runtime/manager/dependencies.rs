use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    sync::{Mutex, PoisonError},
    task::{Context, Poll, Waker},
};

use bevy_ecs::prelude::World;
use nara_asset::{
    AssetDependencyEdge, AssetDependencyKind, AssetError, AssetHandleId, AssetLease,
    AssetLoadError, AssetProductRef, AssetServer, AssetStates, LoadState, NpakEntryKind,
    RuntimeAssetRequest, RuntimeAssetSource, SegmentCancellation, is_runtime_asset_resident,
    load_product_dependency_sync,
};
use nara_core::AssetId;

use super::SceneError;

#[derive(Default)]
pub(super) struct Prefetches {
    generation: u64,
    jobs: Mutex<BTreeMap<AssetProductRef, RuntimeAssetRequest<'static>>>,
    pins: BTreeMap<AssetProductRef, AssetLease>,
}

impl Prefetches {
    /// Polls at the scene update boundary on both native and Wasm. Dropping the future releases
    /// this request's subscription to the backend's shared fetch.
    pub(super) fn advance(
        &mut self,
        world: &World,
        reference: AssetProductRef,
    ) -> Result<bool, AssetLoadError> {
        let server = world.resource::<AssetServer>();
        let jobs = self.jobs.get_mut().unwrap_or_else(PoisonError::into_inner);
        let generation = server.runtime_source_generation();
        if self.generation != generation {
            self.generation = generation;
            jobs.clear();
            self.pins.clear();
        }
        let job = jobs.entry(reference).or_insert_with(|| {
            self.pins
                .entry(reference)
                .or_insert_with(|| server.acquire_lease(reference));
            Box::pin(server.prefetch_product(reference, SegmentCancellation::default()))
        });
        match job.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(result) => {
                jobs.remove(&reference);
                result.map(|()| true)
            }
            Poll::Pending => Ok(false),
        }
    }
}

#[derive(Default)]
struct Requirement {
    expected: Option<NpakEntryKind>,
    linked: bool,
    handle: Option<AssetHandleId>,
    skipped: Option<NpakEntryKind>,
    expanded: Option<Vec<AssetDependencyEdge>>,
}

/// Required products from one scene snapshot and the successful versions of its linked assets.
pub(super) struct SceneDependencies {
    root: AssetProductRef,
    required: BTreeMap<AssetProductRef, Requirement>,
    pins: Vec<AssetLease>,
    skip_unregistered: bool,
}

impl SceneDependencies {
    pub(super) fn new(
        world: &World,
        root: AssetProductRef,
        direct: &[AssetProductRef],
        include_published_root: bool,
        skip_unregistered: bool,
        root_pin: AssetLease,
    ) -> Result<Self, SceneError> {
        let server = world.resource::<AssetServer>();
        let mut dependencies = Self {
            root,
            required: BTreeMap::new(),
            pins: vec![root_pin],
            skip_unregistered,
        };
        let recorded = if include_published_root {
            server.dependency_graph().dependencies_of(root)
        } else {
            &[]
        };
        for edge in
            recorded
                .iter()
                .copied()
                .chain(direct.iter().map(|&reference| {
                    AssetDependencyEdge::new(reference, None, AssetDependencyKind::Hard)
                }))
        {
            dependencies.add_edge(world, edge)?;
        }
        Ok(dependencies)
    }

    fn add_edge(&mut self, world: &World, edge: AssetDependencyEdge) -> Result<bool, SceneError> {
        if !edge.kind.is_required() {
            return Ok(false);
        }
        if edge.target == self.root {
            validate_kind(world, edge.target, edge.expected_kind)?;
            return Ok(false);
        }
        let new_link = !edge.is_embedded();
        match self.required.entry(edge.target) {
            Entry::Vacant(entry) => {
                entry.insert(Requirement {
                    expected: edge.expected_kind,
                    linked: new_link,
                    ..Requirement::default()
                });
                self.pins
                    .push(world.resource::<AssetServer>().acquire_lease(edge.target));
                Ok(true)
            }
            Entry::Occupied(mut entry) => {
                let requirement = entry.get_mut();
                if let (Some(first), Some(second)) = (requirement.expected, edge.expected_kind)
                    && first != second
                {
                    return Err(SceneError::ConflictingDependencyKinds {
                        reference: edge.target,
                        first,
                        second,
                    });
                }
                let expected = requirement.expected.or(edge.expected_kind);
                let linked = requirement.linked || new_link;
                let changed = requirement.expected != expected || requirement.linked != linked;
                requirement.expected = expected;
                requirement.linked = linked;
                Ok(changed)
            }
        }
    }

    /// `prefetches` is supplied for frame-driven loading. Synchronous callers only use
    /// already accessible source bytes.
    pub(super) fn advance(
        &mut self,
        world: &mut World,
        mut prefetches: Option<&mut Prefetches>,
    ) -> Result<(usize, usize), SceneError> {
        let scene_id = self.root.source_id();
        let mut pending: BTreeSet<_> = self.required.keys().copied().collect();
        let mut ready = BTreeSet::new();
        while let Some(reference) = pending.pop_first() {
            let requirement = self
                .required
                .get_mut(&reference)
                .expect("tracked dependency");
            if !requirement.advance(
                world,
                reference,
                scene_id,
                self.skip_unregistered,
                prefetches.as_deref_mut(),
            )? {
                ready.remove(&reference);
                continue;
            }
            ready.insert(reference);
            if requirement.skipped.is_none() && requirement.expanded.is_none() {
                let edges = world
                    .resource::<AssetServer>()
                    .dependency_graph()
                    .dependencies_of(reference)
                    .iter()
                    .copied()
                    .filter(|edge| edge.kind.is_required())
                    .collect::<Vec<_>>();
                requirement.expanded = Some(edges.clone());
                for edge in edges {
                    if self.add_edge(world, edge)? {
                        pending.insert(edge.target);
                    }
                }
            }
        }
        Ok((ready.len(), self.required.len()))
    }

    pub(super) fn validate_ready(&self, world: &World) -> Result<(), SceneError> {
        let scene_id = self.root.source_id();
        let graph = world.resource::<AssetServer>().dependency_graph();
        for (&reference, requirement) in &self.required {
            validate_kind(world, reference, requirement.expected)?;
            if requirement.skipped.is_some() {
                continue;
            }
            let resident = if requirement.linked {
                requirement
                    .handle
                    .is_some_and(|handle| is_runtime_asset_resident(world, handle))
            } else {
                let source = world
                    .get_resource::<RuntimeAssetSource>()
                    .ok_or(AssetError::MissingRuntimeSource)?;
                source.is_resident(reference, requirement.expected)
            };
            if !resident {
                return Err(SceneError::DependencyNotResident {
                    scene_id,
                    reference,
                });
            }
            let current = graph
                .dependencies_of(reference)
                .iter()
                .filter(|edge| edge.kind.is_required());
            if !requirement
                .expanded
                .as_ref()
                .is_some_and(|edges| edges.iter().eq(current))
            {
                return Err(SceneError::DependencyChanged {
                    scene_id,
                    reference,
                });
            }
        }
        Ok(())
    }

    pub(super) fn take_lease(&mut self, world: &World) -> AssetLease {
        let lease = world
            .resource::<AssetServer>()
            .leases()
            .acquire_products(std::iter::once(self.root).chain(self.required.keys().copied()));
        self.pins.clear();
        lease
    }

    pub(super) fn progress_total(&self) -> usize {
        self.required.len() + 1
    }

    pub(super) fn skipped(&self) -> Vec<(AssetProductRef, NpakEntryKind)> {
        self.required
            .iter()
            .filter_map(|(&reference, requirement)| {
                requirement.skipped.map(|kind| (reference, kind))
            })
            .collect()
    }
}

impl Requirement {
    fn advance(
        &mut self,
        world: &mut World,
        reference: AssetProductRef,
        scene_id: AssetId,
        skip_unregistered: bool,
        prefetches: Option<&mut Prefetches>,
    ) -> Result<bool, SceneError> {
        validate_kind(world, reference, self.expected)?;
        if !self.linked {
            let source = world
                .get_resource::<RuntimeAssetSource>()
                .ok_or(AssetError::MissingRuntimeSource)?;
            return match (
                source.backend().probe_resident(reference, self.expected),
                prefetches,
            ) {
                (Err(AssetLoadError::NotResident { reference }), Some(prefetches)) => {
                    if prefetches.advance(world, reference)? {
                        source.backend().probe_resident(reference, self.expected)?;
                        Ok(true)
                    } else {
                        Ok(false)
                    }
                }
                (result, _) => {
                    result?;
                    Ok(true)
                }
            };
        }
        if self.skipped.is_some() {
            return Ok(true);
        }

        let just_requested = self.handle.is_none();
        let handle = match self.handle {
            Some(handle) => handle,
            None => {
                let result = if prefetches.is_some() {
                    world
                        .resource_mut::<AssetServer>()
                        .load_product_dependency(reference)
                        .map_err(AssetLoadError::from)
                } else {
                    load_product_dependency_sync(world, reference)
                };
                let handle = match result {
                    Err(AssetLoadError::Request(AssetError::MissingKindLoader(kind)))
                        if skip_unregistered =>
                    {
                        self.skipped = Some(kind);
                        return Ok(true);
                    }
                    result => result?,
                };
                self.handle = Some(handle);
                handle
            }
        };
        if is_runtime_asset_resident(world, handle) {
            return Ok(true);
        }
        match load_state(world, reference, handle)? {
            Some(LoadState::Loaded | LoadState::Removed) if !just_requested => {
                return Err(SceneError::DependencyNotResident {
                    scene_id,
                    reference,
                });
            }
            Some(LoadState::NotResident { reference: cold }) => {
                let cold = *cold;
                if let Some(prefetches) = prefetches
                    && prefetches.advance(world, cold)?
                {
                    world
                        .resource_mut::<AssetServer>()
                        .load_product_dependency(reference)?;
                }
            }
            _ => {}
        }
        Ok(false)
    }
}

fn validate_kind(
    world: &World,
    reference: AssetProductRef,
    expected: Option<NpakEntryKind>,
) -> Result<(), SceneError> {
    if let Some(expected) = expected {
        world
            .get_resource::<RuntimeAssetSource>()
            .ok_or(AssetError::MissingRuntimeSource)?
            .backend()
            .validate_product_kind(reference, expected)?;
    }
    Ok(())
}

pub(super) fn load_state(
    world: &World,
    reference: AssetProductRef,
    handle: AssetHandleId,
) -> Result<Option<&LoadState>, SceneError> {
    match world
        .resource::<AssetStates>()
        .state(handle)
        .map(|state| state.load_state())
    {
        Some(LoadState::Failed { message }) => Err(SceneError::LoadFailed {
            reference,
            message: message.clone(),
        }),
        state => Ok(state),
    }
}

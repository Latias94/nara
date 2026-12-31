use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};

#[cfg(all(feature = "hot-reload", any(unix, windows)))]
use nara_asset::ProjectReloadBatch;
use nara_asset::{
    AssetDependencyEdge, AssetDependencyKind, AssetError, AssetHandleId, AssetLease,
    AssetLoadError, AssetPrefetches as Prefetches, AssetProductRef, AssetResidency, AssetServer,
    AssetSlotRevision, AssetStates, LoadState, NpakEntryKind, RuntimeAssetSource,
    is_runtime_asset_resident, load_product_dependency_sync, runtime_asset_slot_revision,
};
use nara_core::AssetId;
use nara_ecs::World;

use crate::runtime::dependency_validation::OptionalProducts;

use super::SceneError;

#[derive(Default)]
struct Requirement {
    expected: Option<NpakEntryKind>,
    linked: bool,
    embedded_checked: bool,
    handle: Option<AssetHandleId>,
    slot_revision: Option<AssetSlotRevision>,
    skipped: Option<NpakEntryKind>,
    expanded: Option<Vec<AssetDependencyEdge>>,
}

/// Required products from one scene snapshot and the successful versions of its linked assets.
pub(super) struct SceneDependencies {
    root: AssetProductRef,
    pub(super) blocking: AssetProductRef,
    direct: Vec<AssetProductRef>,
    required: BTreeMap<AssetProductRef, Requirement>,
    pins: Vec<AssetLease>,
    skip_unregistered: bool,
    optional: OptionalProducts,
}

impl SceneDependencies {
    pub(super) fn new(
        world: &World,
        root: AssetProductRef,
        direct: &[AssetProductRef],
        include_published_root: bool,
        skip_unregistered: bool,
        root_pin: AssetLease,
        optional: OptionalProducts,
    ) -> Result<Self, SceneError> {
        let recorded = if include_published_root {
            world
                .resource::<AssetServer>()
                .dependency_graph()
                .dependencies_of(root)
        } else {
            &[]
        };
        Self::from_edges(
            world,
            root,
            direct,
            recorded,
            skip_unregistered,
            root_pin,
            optional,
        )
    }

    pub(super) fn from_edges(
        world: &World,
        root: AssetProductRef,
        direct: &[AssetProductRef],
        recorded: &[AssetDependencyEdge],
        skip_unregistered: bool,
        root_pin: AssetLease,
        optional: OptionalProducts,
    ) -> Result<Self, SceneError> {
        let mut dependencies = Self {
            root,
            blocking: root,
            direct: Vec::new(),
            required: BTreeMap::new(),
            pins: vec![root_pin],
            skip_unregistered,
            optional,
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
        dependencies
            .direct
            .extend(dependencies.required.keys().copied());
        Ok(dependencies)
    }

    #[cfg(all(feature = "hot-reload", any(unix, windows)))]
    pub(super) fn stage_reload(
        world: &mut World,
        batch: &mut ProjectReloadBatch,
        root: AssetProductRef,
        direct: &[AssetProductRef],
        include_published_root: bool,
        skip_unregistered: bool,
        optional: OptionalProducts,
    ) -> Result<Self, SceneError> {
        let recorded = if include_published_root {
            batch.dependency_edges(world, root)
        } else {
            &[]
        };
        let root_pin = world.resource::<AssetServer>().acquire_lease(root);
        let mut dependencies = Self::from_edges(
            world,
            root,
            direct,
            recorded,
            skip_unregistered,
            root_pin,
            optional,
        )?;
        let mut pending = dependencies
            .required
            .keys()
            .copied()
            .collect::<BTreeSet<_>>();
        while let Some(reference) = pending.pop_first() {
            let requirement = &dependencies.required[&reference];
            validate_kind(world, reference, requirement.expected)?;
            if requirement.linked {
                match batch.stage_dependency(world, reference) {
                    Err(AssetLoadError::Request(AssetError::MissingKindLoader(kind)))
                        if skip_unregistered
                            || dependencies.optional.contains(&(reference, kind)) =>
                    {
                        continue;
                    }
                    result => result?,
                }
            } else {
                world
                    .resource::<RuntimeAssetSource>()
                    .require_resident(reference, requirement.expected)?;
            }
            // A dependency can be visited again if an embedded edge acquires a typed link.
            let edges = batch.dependency_edges(world, reference).to_vec();
            for edge in edges {
                if dependencies.add_edge(world, edge)? {
                    pending.insert(edge.target);
                }
            }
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
                if !requirement.linked && linked {
                    // Publishing a typed load can add outgoing edges. Take the typed snapshot
                    // after the loader finishes, even if the bytes were already visited.
                    requirement.expanded = None;
                } else if requirement.expected != expected {
                    requirement.embedded_checked = false;
                }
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
            self.blocking = reference;
            let requirement = self
                .required
                .get_mut(&reference)
                .expect("tracked dependency");
            requirement.validate_snapshot(world, scene_id, reference)?;
            if !requirement.advance(
                world,
                reference,
                scene_id,
                |kind| self.skip_unregistered || self.optional.contains(&(reference, kind)),
                prefetches.as_deref_mut(),
                &mut self.blocking,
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
        for (&reference, requirement) in &self.required {
            validate_kind(world, reference, requirement.expected)?;
            if requirement.skipped.is_some() {
                continue;
            }
            if requirement.linked {
                let Some(handle) = requirement.handle else {
                    return Err(SceneError::DependencyNotResident {
                        scene_id,
                        reference,
                    });
                };
                if runtime_asset_slot_revision(world, handle).is_none() {
                    return Err(SceneError::DependencyNotResident {
                        scene_id,
                        reference,
                    });
                }
                requirement.validate_snapshot(world, scene_id, reference)?;
                if !is_runtime_asset_resident(world, handle) {
                    return Err(SceneError::DependencyNotResident {
                        scene_id,
                        reference,
                    });
                }
            } else {
                let source = world
                    .get_resource::<RuntimeAssetSource>()
                    .ok_or(AssetError::MissingRuntimeSource)?;
                if !matches!(
                    source.residency(reference, requirement.expected),
                    AssetResidency::Resident | AssetResidency::Unknown
                ) {
                    return Err(SceneError::DependencyNotResident {
                        scene_id,
                        reference,
                    });
                }
                requirement.validate_snapshot(world, scene_id, reference)?;
            }
        }
        Ok(())
    }

    pub(super) fn expanded_products(&self) -> impl Iterator<Item = AssetProductRef> + '_ {
        std::iter::once(self.root).chain(
            self.required
                .iter()
                .filter_map(|(&product, req)| req.expanded.as_ref().map(|_| product)),
        )
    }

    pub(super) fn resident_handles(&self) -> impl Iterator<Item = AssetHandleId> + '_ {
        self.required
            .values()
            .filter(|requirement| requirement.slot_revision.is_some())
            .filter_map(|requirement| requirement.handle)
    }

    pub(super) fn handles(&self) -> impl Iterator<Item = AssetHandleId> + '_ {
        self.required
            .values()
            .filter_map(|requirement| requirement.handle)
    }

    pub(super) fn build_lease(&self, world: &World) -> SceneLease {
        let server = world.resource::<AssetServer>();
        let lease = server
            .leases()
            .acquire_products(std::iter::once(self.root).chain(self.required.keys().copied()));
        SceneLease {
            lease,
            root: self.root,
            direct: self.direct.clone(),
            graph_revision: server.dependency_graph().revision(),
        }
    }

    pub(super) fn take_lease(&mut self, world: &World) -> SceneLease {
        let server = world.resource::<AssetServer>();
        let lease = server
            .leases()
            .acquire_products(std::iter::once(self.root).chain(self.required.keys().copied()));
        self.pins.clear();
        SceneLease {
            lease,
            root: self.root,
            direct: std::mem::take(&mut self.direct),
            graph_revision: server.dependency_graph().revision(),
        }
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

pub(super) struct SceneLease {
    pub(super) lease: AssetLease,
    root: AssetProductRef,
    direct: Vec<AssetProductRef>,
    graph_revision: u64,
}

impl SceneLease {
    pub(super) fn acquire_closure(
        server: &AssetServer,
        root: AssetProductRef,
        direct: Vec<AssetProductRef>,
    ) -> Self {
        let graph = server.dependency_graph();
        let lease = server
            .leases()
            .acquire_closure_with_dependencies(root, &direct, graph);
        Self {
            lease,
            root,
            direct,
            graph_revision: graph.revision(),
        }
    }

    pub(super) fn clone_lease(&self, server: &AssetServer) -> Self {
        let products = self.lease.products().iter().copied();
        let lease = server.leases().acquire_products(products);
        let mut cloned = Self {
            lease,
            root: self.root,
            direct: self.direct.clone(),
            graph_revision: self.graph_revision,
        };
        cloned.refresh(server);
        cloned
    }

    pub(super) fn refresh(&mut self, server: &AssetServer) {
        let graph = server.dependency_graph();
        if self.graph_revision != graph.revision() {
            // The current scene still has the direct links from its instantiated snapshot.
            let next =
                server
                    .leases()
                    .acquire_closure_with_dependencies(self.root, &self.direct, graph);
            self.lease = next;
            self.graph_revision = graph.revision();
        }
    }
}

impl Requirement {
    fn validate_snapshot(
        &self,
        world: &World,
        scene_id: AssetId,
        reference: AssetProductRef,
    ) -> Result<(), SceneError> {
        let Some(edges) = &self.expanded else {
            return Ok(());
        };
        let slot_changed =
            self.handle
                .zip(self.slot_revision.as_ref())
                .is_some_and(|(handle, slot)| {
                    runtime_asset_slot_revision(world, handle).as_ref() != Some(slot)
                });
        let graph = world.resource::<AssetServer>().dependency_graph();
        let current = graph
            .dependencies_of(reference)
            .iter()
            .filter(|edge| edge.kind.is_required());
        if slot_changed || !edges.iter().eq(current) {
            Err(SceneError::DependencyChanged {
                scene_id,
                reference,
            })
        } else {
            Ok(())
        }
    }

    fn advance(
        &mut self,
        world: &mut World,
        reference: AssetProductRef,
        scene_id: AssetId,
        may_skip: impl FnOnce(NpakEntryKind) -> bool,
        prefetches: Option<&mut Prefetches>,
        blocking: &mut AssetProductRef,
    ) -> Result<bool, SceneError> {
        validate_kind(world, reference, self.expected)?;
        if !self.linked {
            let source = world
                .get_resource::<RuntimeAssetSource>()
                .ok_or(AssetError::MissingRuntimeSource)?;
            return match (source.residency(reference, self.expected), prefetches) {
                (nara_asset::AssetResidency::Cold(reference), Some(prefetches)) => {
                    *blocking = reference;
                    if prefetches.advance(world, reference)? {
                        source.require_resident(reference, self.expected)?;
                        Ok(true)
                    } else {
                        Ok(false)
                    }
                }
                (nara_asset::AssetResidency::Unknown, _) => {
                    if !self.embedded_checked {
                        source.require_resident(reference, self.expected)?;
                        self.embedded_checked = true;
                    }
                    Ok(true)
                }
                (result, _) => {
                    result.into_result(reference)?;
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
                        if may_skip(kind) =>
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
            self.slot_revision = runtime_asset_slot_revision(world, handle);
            return Ok(self.slot_revision.is_some());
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
                *blocking = cold;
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
    let states = world.resource::<AssetStates>();
    match states.state(handle).map(|state| state.load_state()) {
        Some(LoadState::Failed { message }) => Err(match states.load_error(handle) {
            Some(source) => SceneError::DependencyLoad {
                reference: source.blocking_product().unwrap_or(reference),
                source,
            },
            None => SceneError::LoadFailed {
                reference,
                message: message.clone(),
            },
        }),
        state => Ok(state),
    }
}

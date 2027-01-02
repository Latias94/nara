use crate::AssetStateError;
use std::{
    collections::{BTreeMap, BTreeSet},
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    sync::Arc,
};

use nara_core::AssetId;
use nara_ecs::{World, bevy_ecs, bevy_ecs::event::Event};

use crate::{
    Asset, AssetDependencyEdge, AssetEvents, AssetHandleId, AssetProductRef, AssetServer,
    AssetSlotRevision, AssetSourcePath, AssetStates, AssetVersion, Assets, Handle, LoadState,
    RuntimeAssetMode, RuntimeAssetSource, importer::project_dependencies::DependencyManifest,
    is_runtime_asset_resident, source::ProjectInput,
};

use super::{
    AssetLoadError, AssetLoaderRegistry, PreparedAsset, ProjectImport, ProjectImportInputs,
    PublishedProjectImports, RegisteredLoader, publication_states,
};

/// A watched project product was replaced in its existing runtime slot.
/// Observers see the new value, dependency edges, and usable version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Event)]
pub struct AssetReloaded {
    pub reference: AssetProductRef,
    pub handle: AssetHandleId,
    pub version: AssetVersion,
}

/// Stages a consumer replacement and commits the batch at its publication boundary.
pub type ProjectReloadCommit =
    Box<dyn FnOnce(&mut World, &mut ProjectReloadBatch) -> Result<(), AssetLoadError>>;

/// Sources that a live consumer reads together. `id` identifies that consumer for its lifetime.
pub struct ProjectReloadConsumer {
    pub id: u64,
    pub sources: BTreeSet<AssetId>,
    /// Hold edits during replacement and discard them if all original consumers retire.
    pub defer: bool,
}

/// Lets a runtime consumer defer publication and check a watched batch before it commits.
#[derive(Clone, Copy, bevy_ecs::resource::Resource)]
pub struct ProjectReloadValidation {
    pub(crate) consumers: fn(&World) -> Vec<ProjectReloadConsumer>,
    product_filter: Option<fn(&World, u64, AssetProductRef) -> bool>,
    validate: fn(
        &mut World,
        &mut ProjectReloadBatch,
    ) -> Result<Option<ProjectReloadCommit>, AssetLoadError>,
}

impl ProjectReloadValidation {
    pub const fn new(
        consumers: fn(&World) -> Vec<ProjectReloadConsumer>,
        validate: fn(
            &mut World,
            &mut ProjectReloadBatch,
        ) -> Result<Option<ProjectReloadCommit>, AssetLoadError>,
    ) -> Self {
        Self {
            consumers,
            validate,
            product_filter: None,
        }
    }

    /// Refine source subscriptions to the exact products each consumer reads.
    /// Source-only consumers subscribe to the primary product by default.
    pub const fn with_product_filter(
        mut self,
        filter: fn(&World, u64, AssetProductRef) -> bool,
    ) -> Self {
        self.product_filter = Some(filter);
        self
    }

    pub(crate) fn subscribes(
        &self,
        world: &World,
        consumer: &ProjectReloadConsumer,
        product: AssetProductRef,
    ) -> bool {
        consumer.sources.contains(&product.source_id())
            && self.product_filter.map_or_else(
                || product.is_primary(),
                |filter| filter(world, consumer.id, product),
            )
    }
}

#[derive(Clone, Default)]
pub(super) struct ProjectImportObservations {
    pub(super) root: Option<ProductFingerprint>,
    pub(super) watched: BTreeSet<AssetId>,
    pub(super) raw_products: BTreeMap<AssetProductRef, RawProductFingerprint>,
    pub(super) imports: BTreeMap<AssetId, Arc<ProjectImportInputs>>,
    pub(super) incomplete_import_inputs: bool,
}

// Only published inputs participate in equivalence checks. The most recent failed
// candidate remains a separate source of wakeups until the next successful publication.
#[derive(Clone, Default)]
pub(super) struct WatchedInputs {
    pub(super) published: Arc<ProjectImportObservations>,
    failed: Option<Arc<ProjectImportObservations>>,
}

impl WatchedInputs {
    fn observations(&self) -> impl Iterator<Item = &ProjectImportObservations> {
        std::iter::once(self.published.as_ref()).chain(self.failed.as_deref())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct ProductFingerprint {
    pub(super) mode: RuntimeAssetMode,
    pub(super) content: blake3::Hash,
    pub(super) in_project: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct RawProductFingerprint {
    pub(super) content: blake3::Hash,
    pub(super) sidecar: blake3::Hash,
}

#[derive(Clone)]
pub(super) struct ProjectLoad {
    source: RuntimeAssetSource,
    stamp: u64,
    reference: AssetProductRef,
    pub(super) inputs: Arc<ProjectImportObservations>,
}

impl ProjectLoad {
    pub(super) fn new(
        source: RuntimeAssetSource,
        stamp: u64,
        reference: AssetProductRef,
        inputs: ProjectImportObservations,
    ) -> Self {
        Self {
            source,
            stamp,
            reference,
            inputs: Arc::new(inputs),
        }
    }

    pub(super) fn check_current(&self) -> Result<(), AssetLoadError> {
        if self
            .source
            .project_inputs_changed(self.stamp, |input| self.inputs.watches(input))
        {
            return Err(AssetLoadError::ProjectInputsChanged {
                reference: self.reference,
            });
        }
        Ok(())
    }

    pub(super) fn is_pending(&self, world: &World) -> bool {
        crate::watch::project_inputs_pending(world, &self.source, |input| {
            self.inputs.watches(input)
        })
    }
}

impl ProjectImportObservations {
    pub(super) fn tracks_import(&self, root: AssetId) -> bool {
        !self.incomplete_import_inputs
            && self.root.is_some_and(|root| root.in_project)
            && self.imports.contains_key(&root)
            && self
                .imports
                .values()
                .all(|inputs| inputs.dependencies.is_some())
    }

    pub(super) fn same_inputs(&self, current: &Self) -> bool {
        !self.incomplete_import_inputs
            && !current.incomplete_import_inputs
            && self.root == current.root
            && self.watched == current.watched
            && self.raw_products == current.raw_products
            && self.imports.len() == current.imports.len()
            && self
                .imports
                .iter()
                .all(|(id, old)| current.imports.get(id).is_some_and(|new| old.matches(new)))
    }

    fn watches(&self, input: &ProjectInput) -> bool {
        self.incomplete_import_inputs
            || self
                .imports
                .values()
                .any(|inputs| inputs.dependencies.is_none())
            || self.watches_known(input)
    }

    fn watches_known(&self, input: &ProjectInput) -> bool {
        matches!(input, ProjectInput::Source(id) if self.watched.contains(id) || self.raw_products.keys().any(|reference| reference.source_id() == *id))
            || self
                .imports
                .values()
                .flat_map(|inputs| inputs.observed_manifests())
                .any(|manifest| match input {
                    ProjectInput::Source(id) => manifest
                        .files()
                        .values()
                        .any(|dependency| dependency.id == *id),
                    ProjectInput::Path(path) => {
                        manifest.catalogue.is_some() || observes_path(manifest, path)
                    }
                })
    }
}

fn observes_path(manifest: &DependencyManifest, path: &AssetSourcePath) -> bool {
    let contains = |entry: &AssetSourcePath| {
        entry == path
            || entry
                .as_str()
                .strip_prefix(path.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
    };
    manifest.missing.iter().any(contains)
        || manifest.files().keys().any(contains)
        || manifest.stem_resolutions().any(|(stem, extensions, _)| {
            // A new registered file can change a stem lookup without sharing a known UUID.
            contains(stem)
                || path
                    .as_str()
                    .strip_prefix(stem.as_str())
                    .and_then(|suffix| suffix.strip_prefix('.'))
                    .is_some_and(|suffix| {
                        extensions
                            .iter()
                            .any(|ext| suffix.eq_ignore_ascii_case(ext))
                    })
        })
}

pub(super) struct ReloadInput<'a> {
    pub(super) imports: &'a mut BTreeMap<AssetId, Arc<ProjectImport>>,
    pub(super) registry: &'a AssetLoaderRegistry,
    pub(super) previous: &'a Arc<ProjectImportObservations>,
    pub(super) was_loaded: bool,
}

pub(super) fn record_project_import_observations(
    world: &mut World,
    handle: AssetHandleId,
    project: Option<ProjectLoad>,
    failed: bool,
) {
    let mounted_root = world
        .get_resource::<AssetServer>()
        .and_then(|server| server.runtime.source.as_ref())
        .and_then(RuntimeAssetSource::project_import_watch_root);
    let project =
        project.filter(|project| project.source.project_import_watch_root() == mounted_root);
    let slot = world
        .resource::<AssetStates>()
        .published_slot_revision(handle)
        .copied();
    if let Some(mut imports) = world.get_resource_mut::<PublishedProjectImports>() {
        match project {
            Some(project) if failed => {
                let entry = imports
                    .entries
                    .entry(handle)
                    .or_insert_with(|| (slot, Arc::default()));
                if entry.0 != slot {
                    *entry = (slot, Arc::default());
                }
                Arc::make_mut(&mut entry.1).failed = Some(project.inputs);
            }
            Some(project) => {
                let inputs = WatchedInputs {
                    published: project.inputs,
                    failed: None,
                };
                imports.entries.insert(handle, (slot, Arc::new(inputs)));
            }
            None if !failed => {
                imports.entries.remove(&handle);
            }
            None => {}
        }
    }
}

pub(super) enum StagedProjectReload {
    Publish(AssetReloaded, Box<dyn ReloadAsset>),
    Retain {
        handle: AssetHandleId,
        project: Option<ProjectLoad>,
        candidate: Box<dyn Asset>,
    },
}

pub(super) trait ReloadAsset {
    fn prepared_edges(&self) -> &[AssetDependencyEdge];
    fn inputs(&self) -> Option<&ProjectLoad>;
    fn version(&self) -> AssetVersion;
    fn validate_commit(&self, states: &AssetStates) -> Result<(), AssetStateError>;
    fn preview(&mut self, world: &mut World);
    fn end_preview(&mut self, world: &mut World);
    fn publish(
        self: Box<Self>,
        world: &mut World,
        event: AssetReloaded,
    ) -> Result<Option<Box<dyn Asset>>, AssetLoadError>;
}

pub(super) struct ReloadValue<T: Asset> {
    ticket: nara_asset_core::AssetCommit<T>,
    prepared: PreparedAsset<Option<T>>,
}

impl<T: Asset> ReloadValue<T> {
    pub(super) fn new(
        handle: Handle<T>,
        prepared: PreparedAsset<T>,
        states: &AssetStates,
    ) -> Result<Box<Self>, AssetStateError> {
        Ok(Box::new(Self {
            ticket: states.prepare_commit(handle)?,
            prepared: prepared.map(Some),
        }))
    }
}

impl<T: Asset> ReloadAsset for ReloadValue<T> {
    fn prepared_edges(&self) -> &[AssetDependencyEdge] {
        self.prepared.dependency_edges()
    }

    fn inputs(&self) -> Option<&ProjectLoad> {
        self.prepared.project.as_ref()
    }

    fn version(&self) -> AssetVersion {
        self.ticket.version()
    }

    fn validate_commit(&self, states: &AssetStates) -> Result<(), AssetStateError> {
        states.validate_commit(&self.ticket)
    }

    fn preview(&mut self, world: &mut World) {
        world
            .resource_mut::<Assets<T>>()
            .preview(self.ticket.handle(), self.prepared.value.take().unwrap());
    }

    fn end_preview(&mut self, world: &mut World) {
        self.prepared.value = world
            .resource_mut::<Assets<T>>()
            .end_preview(self.ticket.handle());
    }

    fn publish(
        self: Box<Self>,
        world: &mut World,
        event: AssetReloaded,
    ) -> Result<Option<Box<dyn Asset>>, AssetLoadError> {
        let prepared = self.prepared.map(Option::unwrap);
        // Keep this commit free of resource hooks and observer callbacks. All values in the batch
        // must be in place before the watcher notifies consumers.
        let ticket = self.ticket;
        let handle = ticket.handle();
        let previous = crate::plugin::with_publication(world, None, |publication| {
            publication.replace(
                ticket,
                prepared.value,
                crate::plugin::Dependencies {
                    products: prepared.dependencies,
                    edges: prepared.dependency_edges,
                },
            )
        })?;
        let slot = world.resource::<Assets<T>>().slot_revision(handle);
        record_project_import_observations(world, event.handle, prepared.project, false);
        if let Some(server) = world.get_resource::<AssetServer>()
            && !server.is_typed_residency_externally_governed::<T>()
        {
            let generation = server.runtime_source_generation();
            crate::residency::record(
                world,
                event.handle,
                slot,
                generation,
                prepared.estimated_bytes,
            );
        }
        Ok(previous.map(|value| Box::new(value) as Box<dyn Asset>))
    }
}

type StageProjectReload =
    Box<dyn FnOnce(&World) -> Result<StagedProjectReload, AssetLoadError> + Send + Sync>;

pub(super) struct ProjectReloadCandidate {
    pub(super) dependencies: BTreeSet<AssetId>,
    pub(super) stage: StageProjectReload,
}

struct ProjectReloadProduct {
    reference: AssetProductRef,
    handle: AssetHandleId,
    slot: Option<AssetSlotRevision>,
    version: AssetVersion,
    was_loaded: bool,
    loader: RegisteredLoader,
    previous: Arc<WatchedInputs>,
}

pub(crate) struct ProjectReload {
    registry: AssetLoaderRegistry,
    products: Vec<ProjectReloadProduct>,
}

pub(crate) struct PreparedProjectReload {
    request: ProjectReload,
    attempts: Vec<(AssetHandleId, ProjectLoad)>,
    result: Result<ReloadCandidates, AssetLoadError>,
}

#[derive(Default)]
struct ReloadCandidates {
    decoded: Vec<ProjectReloadCandidate>,
    removed: Vec<(AssetHandleId, AssetProductRef)>,
}

/// The unpublished values and dependency edges for a project reload.
#[derive(Default)]
pub struct ProjectReloadBatch {
    values: BTreeMap<AssetProductRef, (AssetReloaded, Box<dyn ReloadAsset>)>,
    removed: BTreeMap<AssetProductRef, AssetHandleId>,
    reloaded: Vec<AssetReloaded>,
    retired: Vec<Box<dyn Asset>>,
}

impl ProjectReloadBatch {
    pub fn contains(&self, reference: AssetProductRef) -> bool {
        self.values.contains_key(&reference) || self.removed.contains_key(&reference)
    }

    pub fn event(&self, reference: AssetProductRef) -> Option<AssetReloaded> {
        self.values.get(&reference).map(|(event, _)| *event)
    }

    pub fn dependency_edges<'a>(
        &'a self,
        world: &'a World,
        reference: AssetProductRef,
    ) -> &'a [AssetDependencyEdge] {
        self.values.get(&reference).map_or_else(
            || {
                world
                    .resource::<AssetServer>()
                    .dependency_graph()
                    .dependencies_of(reference)
            },
            |(_, asset)| asset.prepared_edges(),
        )
    }

    /// Adds an unpublished linked value if the candidate needs a product that is not loaded yet.
    pub fn stage_dependency(
        &mut self,
        world: &mut World,
        reference: AssetProductRef,
    ) -> Result<(), AssetLoadError> {
        if self.removed.contains_key(&reference) {
            return Err(AssetLoadError::NotFound { reference });
        }
        if self.values.contains_key(&reference) {
            return Ok(());
        }
        let server = world.resource::<AssetServer>();
        let loader = server.dependency_loader(reference)?;
        let source = server
            .runtime
            .source
            .clone()
            .ok_or(crate::AssetError::MissingRuntimeSource)?;
        let registry = server.runtime.registry.clone();
        let handle = loader
            .0
            .reserve_reload_dependency(&mut world.resource_mut::<AssetServer>(), reference)?;
        if !is_runtime_asset_resident(world, handle) {
            let value = loader
                .0
                .prepare_reload_dependency(reference, handle, world, &source, &registry)?;
            if value
                .inputs()
                .is_some_and(|inputs| inputs.is_pending(world))
            {
                return Err(AssetLoadError::ProjectInputsChanged { reference });
            }
            let version = value.version();
            self.values.insert(
                reference,
                (
                    AssetReloaded {
                        reference,
                        handle,
                        version,
                    },
                    value,
                ),
            );
        }
        Ok(())
    }

    /// Makes candidate values available through typed asset lookups for a read-only check.
    /// Published slot revisions, load state and graph edges keep their live values throughout.
    pub fn inspect<T>(&mut self, world: &mut World, inspect: impl FnOnce(&World) -> T) -> T {
        for (_, asset) in self.values.values_mut() {
            asset.preview(world);
        }
        let result = catch_unwind(AssertUnwindSafe(|| inspect(world)));
        for (_, asset) in self.values.values_mut() {
            asset.end_preview(world);
        }
        result.unwrap_or_else(|panic| resume_unwind(panic))
    }

    /// Commits checked values and their edges together. Reload observers run only after the
    /// consumer has also committed its replacement.
    pub fn commit(&mut self, world: &mut World) -> Result<(), AssetLoadError> {
        for (event, asset) in self.values.values() {
            if let Some(inputs) = asset.inputs() {
                inputs.check_current()?;
                if inputs.is_pending(world) {
                    return Err(AssetLoadError::ProjectInputsChanged {
                        reference: event.reference,
                    });
                }
            }
            if asset
                .validate_commit(world.resource::<AssetStates>())
                .is_err()
            {
                return Err(AssetLoadError::ProjectInputsChanged {
                    reference: event.reference,
                });
            }
        }
        for (event, asset) in std::mem::take(&mut self.values).into_values() {
            self.retired.extend(asset.publish(world, event)?);
            self.reloaded.push(event);
        }
        for (reference, handle) in std::mem::take(&mut self.removed) {
            record_project_reload_failure(
                world,
                handle,
                &AssetLoadError::NotFound { reference }.to_string(),
            );
        }
        Ok(())
    }
}

pub(crate) fn resident_project_import_sources(
    world: &World,
    changed: Option<&BTreeSet<ProjectInput>>,
) -> BTreeSet<AssetId> {
    world
        .get_resource::<PublishedProjectImports>()
        .into_iter()
        .flat_map(|imports| &imports.entries)
        .filter_map(|(&handle, (slot, observed))| {
            let (reference, _) = watched_project_product(world, handle, slot.as_ref())?;
            let source = reference.source_id();
            changed
                .is_none_or(|changed| {
                    observed
                        .observations()
                        .any(|inputs| changed.iter().any(|input| inputs.watches(input)))
                })
                .then_some(source)
        })
        .collect()
}

pub(crate) fn prune_project_imports(world: &mut World, now: std::time::Instant) {
    let removal_epoch = AssetStates::removal_epoch();
    if !world
        .get_resource::<PublishedProjectImports>()
        .is_some_and(|imports| {
            !imports.entries.is_empty()
                && (imports.removal_epoch != removal_epoch
                    || imports.next_prune.is_none_or(|due| now >= due))
        })
    {
        return;
    }
    world.resource_scope(
        |world, mut imports: nara_ecs::Mut<PublishedProjectImports>| {
            imports.entries.retain(|&handle, (slot, _)| {
                watched_project_product(world, handle, slot.as_ref()).is_some()
            });
            imports.removal_epoch = removal_epoch;
            // Direct edits to a typed store have no AssetStates event or removal epoch.
            imports.next_prune = Some(now + std::time::Duration::from_secs(1));
        },
    );
}

fn watched_project_product<'w>(
    world: &'w World,
    handle: AssetHandleId,
    slot: Option<&AssetSlotRevision>,
) -> Option<(AssetProductRef, &'w RegisteredLoader)> {
    let server = world.get_resource::<AssetServer>()?;
    let reference = server.product(handle)?;
    let loader = super::loader_for_handle(world, handle)?;
    let states = world.get_resource::<AssetStates>()?;
    if states.published_slot_revision(handle) != slot {
        return None;
    }
    let current = match slot {
        Some(_) => is_runtime_asset_resident(world, handle),
        None => {
            matches!(states.state(handle)?.load_state(), LoadState::Failed { .. })
                && loader.0.slot_revision(world, handle).is_none()
        }
    };
    current.then_some((reference, loader))
}

impl ProjectReload {
    pub(crate) fn is_watched(world: &World, reference: AssetProductRef) -> bool {
        let Some(handle) = world.resource::<AssetServer>().product_handle_id(reference) else {
            return false;
        };
        world
            .resource::<PublishedProjectImports>()
            .entries
            .get(&handle)
            .is_some_and(|(slot, _)| {
                watched_project_product(world, handle, slot.as_ref()).is_some()
            })
    }

    /// Freeze the watched slots and their versions before asynchronous work can replace them.
    pub(crate) fn sync_targets(
        world: &World,
        source: &RuntimeAssetSource,
        changed: Option<&BTreeSet<ProjectInput>>,
    ) -> (
        BTreeMap<AssetId, crate::sync::SourceTargets>,
        Vec<AssetProductRef>,
    ) {
        let mut targets = BTreeMap::<_, crate::sync::SourceTargets>::new();
        let mut overrides = Vec::new();
        let sources = resident_project_import_sources(world, changed);
        let server = world.resource::<AssetServer>();
        let imports = world.resource::<PublishedProjectImports>();
        for (handle, state) in world.resource::<AssetStates>().iter() {
            let Some(reference) = server.product(handle) else {
                continue;
            };
            let id = reference.source_id();
            // Overlays deliberately bypass project load observations.
            if source.has_product_override(reference) {
                if is_runtime_asset_resident(world, handle)
                    && changed.is_none_or(|inputs| inputs.contains(&ProjectInput::Source(id)))
                {
                    overrides.push(reference);
                }
            } else if sources.contains(&id)
                && let Some((slot, _)) = imports.entries.get(&handle)
                && watched_project_product(world, handle, slot.as_ref()).is_some()
            {
                targets
                    .entry(id)
                    .or_default()
                    .products
                    .insert(reference, state.version());
            }
        }
        (targets, overrides)
    }

    pub(crate) fn observe(world: &World, source: &RuntimeAssetSource, id: AssetId) -> Option<Self> {
        let states = world.get_resource::<AssetStates>()?;
        let products: Vec<_> = world
            .get_resource::<PublishedProjectImports>()?
            .entries
            .iter()
            .filter_map(|(&handle, (slot, previous))| {
                let (reference, loader) = watched_project_product(world, handle, slot.as_ref())?;
                let state = states.state(handle)?;
                (reference.source_id() == id && !source.has_product_override(reference)).then(
                    || ProjectReloadProduct {
                        reference,
                        handle,
                        slot: *slot,
                        version: state.version(),
                        was_loaded: state.load_state() == &LoadState::Loaded,
                        loader: loader.clone(),
                        previous: Arc::clone(previous),
                    },
                )
            })
            .collect();
        (!products.is_empty()).then_some(Self {
            registry: world.resource::<AssetServer>().runtime.registry.clone(),
            products,
        })
    }

    pub(crate) fn is_pending(&self, world: &World, source: &RuntimeAssetSource) -> bool {
        crate::watch::project_inputs_pending(world, source, |input| {
            self.products
                .iter()
                .flat_map(|product| product.previous.observations())
                .any(|inputs| inputs.watches_known(input))
        })
    }

    pub(crate) fn prepare(self, source: &RuntimeAssetSource) -> PreparedProjectReload {
        let mut attempts = Vec::new();
        let mut imports = BTreeMap::new();
        let result = (|| {
            let mut candidates = ReloadCandidates::default();
            for product in &self.products {
                let outcome = Arc::clone(&product.loader.0).prepare_project_reload(
                    product.reference,
                    product.handle,
                    source,
                    ReloadInput {
                        imports: &mut imports,
                        registry: &self.registry,
                        previous: &product.previous.published,
                        was_loaded: product.was_loaded,
                    },
                );
                if let Some(project) = outcome.project {
                    attempts.push((product.handle, project));
                }
                match outcome.result {
                    Ok(candidate) => candidates.decoded.push(candidate),
                    Err(AssetLoadError::NotFound { reference })
                        if reference == product.reference =>
                    {
                        candidates.removed.push((product.handle, product.reference));
                    }
                    Err(error) => return Err(error),
                }
            }
            Ok(candidates)
        })();
        PreparedProjectReload {
            request: self,
            attempts,
            result,
        }
    }

    fn is_current(&self, world: &World) -> bool {
        let Some(observations) = world.get_resource::<PublishedProjectImports>() else {
            return false;
        };
        let Some(states) = world.get_resource::<AssetStates>() else {
            return false;
        };
        self.products.iter().all(|product| {
            observations
                .entries
                .get(&product.handle)
                .is_some_and(|(slot, inputs)| {
                    slot == &product.slot && Arc::ptr_eq(inputs, &product.previous)
                })
                && watched_project_product(world, product.handle, product.slot.as_ref()).is_some()
                && states.state(product.handle).is_some_and(|state| {
                    state.version() == product.version
                        && (state.load_state() == &LoadState::Loaded) == product.was_loaded
                })
        })
    }
}

impl PreparedProjectReload {
    pub(crate) fn join(mut self, other: Self) -> Self {
        self.request.products.extend(other.request.products);
        self.attempts.extend(other.attempts);
        self.result = self.result.and_then(|mut candidates| {
            let other = other.result?;
            candidates.decoded.extend(other.decoded);
            candidates.removed.extend(other.removed);
            Ok(candidates)
        });
        self
    }

    pub(crate) fn dependency_sources(&self) -> impl Iterator<Item = AssetId> + '_ {
        self.result
            .iter()
            .flat_map(|candidates| &candidates.decoded)
            .flat_map(|candidate| candidate.dependencies.iter().copied())
    }

    pub(crate) fn inputs_pending(&self, world: &World) -> bool {
        self.attempts
            .iter()
            .any(|(_, project)| project.is_pending(world))
    }

    /// A stale result is discarded as a unit, including any diagnostics from that attempt.
    pub(crate) fn publish(self, world: &mut World) -> Option<Result<(), AssetLoadError>> {
        if !self.request.is_current(world)
            || self
                .attempts
                .iter()
                .any(|(_, project)| project.check_current().is_err())
        {
            return None;
        }
        let result = self.result.and_then(|candidates| candidates.publish(world));
        if matches!(result, Err(AssetLoadError::ProjectInputsChanged { .. })) {
            return None;
        }
        if let Err(error) = &result {
            let message = error.to_string();
            for (handle, attempt) in self.attempts {
                record_project_import_observations(world, handle, Some(attempt), true);
            }
            for product in self.request.products {
                record_project_reload_failure(world, product.handle, &message);
            }
        }
        Some(result)
    }
}

impl ReloadCandidates {
    fn publish(self, world: &mut World) -> Result<(), AssetLoadError> {
        publication_states(world)?;
        let mut batch = ProjectReloadBatch {
            removed: self
                .removed
                .into_iter()
                .map(|(handle, reference)| (reference, handle))
                .collect(),
            ..ProjectReloadBatch::default()
        };
        let mut retained = Vec::new();
        for candidate in self.decoded {
            match (candidate.stage)(world)? {
                StagedProjectReload::Publish(event, asset) => {
                    batch.values.insert(event.reference, (event, asset));
                }
                StagedProjectReload::Retain {
                    handle,
                    project,
                    candidate,
                } => {
                    retained.push((handle, project, candidate));
                }
            }
        }
        let commit = world
            .get_resource::<ProjectReloadValidation>()
            .copied()
            .map(|validation| (validation.validate)(world, &mut batch))
            .transpose()?
            .flatten();
        match commit {
            Some(commit) => commit(world, &mut batch)?,
            None => batch.commit(world)?,
        }
        for (handle, project, _candidate) in &retained {
            record_project_import_observations(world, *handle, project.clone(), false);
            world
                .resource_mut::<AssetStates>()
                .finish_unchanged_reload(*handle);
        }
        for event in batch.reloaded {
            let current = world.get_resource::<AssetStates>().is_some_and(|states| {
                states.version(event.handle) == Some(event.version)
                    && states
                        .published_slot_revision(event.handle)
                        .is_some_and(|slot| {
                            watched_project_product(world, event.handle, Some(slot)).is_some()
                        })
            });
            if current {
                world.trigger(event);
            }
        }
        Ok(())
    }
}

fn record_project_reload_failure(world: &mut World, handle: AssetHandleId, message: &str) {
    world.resource_scope(|world, mut states: nara_ecs::Mut<AssetStates>| {
        if matches!(states.state(handle).map(|state| state.load_state()), Some(LoadState::Failed { message: previous }) if previous == message) {
            return;
        }
        states.fail_loading(
            handle,
            message.to_owned(),
            &mut world.resource_mut::<AssetEvents>(),
        );
    });
}

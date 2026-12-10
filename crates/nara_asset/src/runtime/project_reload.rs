use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use nara_core::AssetId;
use nara_ecs::{World, bevy_ecs, bevy_ecs::event::Event};

use crate::{
    Asset, AssetEvents, AssetHandleId, AssetProductRef, AssetServer, AssetSlotRevision,
    AssetSourcePath, AssetStates, AssetVersion, LoadState, RuntimeAssetMode, RuntimeAssetSource,
    importer::project_dependencies::DependencyManifest, source::ProjectInput,
};

use super::{
    AssetLoadError, AssetLoaderRegistry, DecodedAsset, ProjectImport, ProjectImportInputs,
    PublishedProjectImports, RegisteredLoader, publication_states,
};

impl ProjectImportInputs {
    fn matches(&self, current: &Self) -> bool {
        current.dependencies.is_some() && (std::ptr::eq(self, current) || self == current)
    }
}

/// A watched project product was replaced in its existing runtime slot.
/// Observers see the new value, dependency edges, and usable version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Event)]
pub struct AssetReloaded {
    pub reference: AssetProductRef,
    pub handle: AssetHandleId,
    pub version: AssetVersion,
}

#[derive(Clone, Default)]
pub(super) struct ProjectImportObservations {
    pub(super) root: Option<ProductFingerprint>,
    pub(super) watched: BTreeSet<AssetId>,
    pub(super) raw_products: BTreeMap<AssetProductRef, RawProductFingerprint>,
    pub(super) imports: BTreeMap<AssetId, Arc<ProjectImportInputs>>,
    pub(super) incomplete_import_inputs: bool,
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
        matches!(input, ProjectInput::Source(id) if self.watched.contains(id))
            || self.imports.values().any(|inputs| {
                inputs
                    .dependencies
                    .as_ref()
                    .is_some_and(|manifest| match input {
                        ProjectInput::Source(id) => manifest
                            .files()
                            .values()
                            .any(|dependency| dependency.id == *id),
                        ProjectInput::Path(path) => observes_path(manifest, path),
                    })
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
    manifest.files().keys().any(contains)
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
        .cloned();
    if let Some(mut imports) = world.get_resource_mut::<PublishedProjectImports>() {
        match project {
            Some(project) if failed => {
                let entry = imports
                    .entries
                    .entry(handle)
                    .or_insert_with(|| (slot.clone(), Arc::clone(&project.inputs)));
                if entry.0 != slot {
                    *entry = (slot, project.inputs);
                } else {
                    let previous = Arc::make_mut(&mut entry.1);
                    previous.incomplete_import_inputs |= project.inputs.incomplete_import_inputs;
                    previous
                        .watched
                        .extend(project.inputs.watched.iter().copied());
                    for (&id, inputs) in &project.inputs.imports {
                        previous
                            .imports
                            .entry(id)
                            .or_insert_with(|| Arc::clone(inputs));
                        if let Some(manifest) = &inputs.dependencies {
                            previous
                                .watched
                                .extend(manifest.files().values().map(|dependency| dependency.id));
                        }
                    }
                }
            }
            Some(project) => {
                imports.entries.insert(handle, (slot, project.inputs));
            }
            None if !failed => {
                imports.entries.remove(&handle);
            }
            None => {}
        }
    }
}

pub(super) enum StagedProjectReload {
    Publish(AssetReloaded, DecodedAsset),
    Retain {
        handle: AssetHandleId,
        project: Option<ProjectLoad>,
        candidate: Box<dyn Asset>,
    },
}

pub(super) type ProjectReloadCandidate =
    Box<dyn FnOnce(&World) -> Result<StagedProjectReload, AssetLoadError> + Send + Sync>;

struct ProjectReloadProduct {
    reference: AssetProductRef,
    handle: AssetHandleId,
    slot: Option<AssetSlotRevision>,
    version: AssetVersion,
    was_loaded: bool,
    loader: RegisteredLoader,
    previous: Arc<ProjectImportObservations>,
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
                .is_none_or(|changed| changed.iter().any(|input| observed.watches(input)))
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
    let asset_type = server.claimed_type(handle)?;
    let loader = server.runtime.registry.loaders.get(&asset_type)?;
    let states = world.get_resource::<AssetStates>()?;
    if states.published_slot_revision(handle) != slot {
        return None;
    }
    let current = match slot {
        Some(slot) => loader.0.published_slot_matches(world, handle, slot),
        None => {
            matches!(states.state(handle)?.load_state(), LoadState::Failed { .. })
                && !loader.0.is_resident(world, handle)
        }
    };
    current.then_some((reference, loader))
}

impl ProjectReload {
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
                        slot: slot.clone(),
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
                .any(|product| product.previous.watches_known(input))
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
                        previous: &product.previous,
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
        let staged = self
            .decoded
            .into_iter()
            .map(|stage| stage(world))
            .collect::<Result<Vec<_>, _>>()?;
        // Hold replaced values and discarded candidates until the whole batch is published.
        let mut retired = Vec::with_capacity(staged.len());
        let mut reloaded = Vec::with_capacity(staged.len());
        for reload in staged {
            match reload {
                StagedProjectReload::Publish(event, publish) => {
                    if let Some(previous) = publish(world, event.version) {
                        retired.push(previous);
                        reloaded.push(event);
                    }
                }
                StagedProjectReload::Retain {
                    handle,
                    project,
                    candidate,
                } => {
                    record_project_import_observations(world, handle, project, false);
                    if let Some(state) = world.resource_mut::<AssetStates>().state_mut(handle) {
                        state.set_load_state(LoadState::Loaded);
                    }
                    retired.push(candidate);
                }
            }
        }
        for (handle, reference) in self.removed {
            record_project_reload_failure(
                world,
                handle,
                &AssetLoadError::NotFound { reference }.to_string(),
            );
        }
        for event in reloaded {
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

#[cfg(test)]
pub(super) fn refresh_project_import(
    world: &mut World,
    source: &RuntimeAssetSource,
    id: AssetId,
) -> Result<(), AssetLoadError> {
    if let Some(reload) = ProjectReload::observe(world, source, id) {
        reload.prepare(source).publish(world).unwrap_or(Ok(()))?;
    }
    Ok(())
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

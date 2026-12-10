use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use nara_core::AssetId;
use nara_ecs::{World, bevy_ecs, bevy_ecs::event::Event};

use crate::{
    Asset, AssetEvents, AssetHandleId, AssetProductRef, AssetServer, AssetSlotRevision,
    AssetStates, AssetVersion, LoadState, NpakEntryKind, RuntimeAssetMode, RuntimeAssetPayload,
    RuntimeAssetSource,
};

use super::{
    AssetLoadError, DecodedAsset, ProjectImport, ProjectImportInputs, PublishedProjectImports,
    RegisteredLoader, catch_asset_load, publication_states,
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

#[derive(Default)]
pub(super) struct ProjectImportObservations {
    pub(super) root: Option<(std::path::PathBuf, String)>,
    pub(super) raw_products: BTreeMap<AssetProductRef, RawProductFingerprint>,
    pub(super) linked_products: BTreeMap<AssetProductRef, Option<NpakEntryKind>>,
    pub(super) imports: BTreeMap<AssetId, Arc<ProjectImportInputs>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct RawProductFingerprint {
    content: blake3::Hash,
    sidecar: Option<blake3::Hash>,
}

impl RawProductFingerprint {
    pub(super) fn new(
        source: &RuntimeAssetSource,
        reference: AssetProductRef,
        bytes: &[u8],
    ) -> Self {
        Self {
            content: blake3::hash(bytes),
            sidecar: source
                .backend()
                .meta(reference.source_id())
                .map(|meta| blake3::hash(meta.as_ron().as_bytes())),
        }
    }
}

impl ProjectImportObservations {
    pub(super) fn tracks_import(&self, root: AssetId) -> bool {
        self.imports.contains_key(&root)
            && self
                .imports
                .values()
                .all(|inputs| inputs.dependencies.is_some())
    }

    fn affected_by(&self, changed: &BTreeSet<AssetId>) -> bool {
        self.raw_products
            .keys()
            .chain(self.linked_products.keys())
            .any(|target| changed.contains(&target.source_id()))
            || self.imports.iter().any(|(id, inputs)| {
                changed.contains(id)
                    || inputs.dependencies.as_ref().is_none_or(|manifest| {
                        manifest
                            .files()
                            .values()
                            .any(|dependency| changed.contains(&dependency.id))
                    })
            })
    }
}

pub(super) struct ReloadInput<'a> {
    pub(super) imports: &'a mut BTreeMap<AssetId, Arc<ProjectImport>>,
    pub(super) raw: Option<RuntimeAssetPayload>,
}

pub(super) fn record_project_import_observations(
    world: &mut World,
    handle: AssetHandleId,
    inputs: ProjectImportObservations,
) {
    let mounted_root = world
        .get_resource::<AssetServer>()
        .and_then(|server| server.runtime.source.as_ref())
        .and_then(RuntimeAssetSource::project_import_watch_root);
    let observed_root = inputs
        .root
        .as_ref()
        .map(|(directory, prefix)| (directory.as_path(), prefix.as_str()));
    let belongs_to_mount = observed_root.is_some() && observed_root == mounted_root;
    if let Some(slot) = world
        .resource::<AssetStates>()
        .published_slot_revision(handle)
        .cloned()
        && let Some(mut imports) = world.get_resource_mut::<PublishedProjectImports>()
    {
        if !belongs_to_mount || (inputs.imports.is_empty() && inputs.raw_products.is_empty()) {
            imports.entries.remove(&handle);
        } else {
            imports.entries.insert(handle, (slot, Arc::new(inputs)));
        }
    }
}

pub(super) enum StagedProjectReload {
    Publish(AssetReloaded, DecodedAsset),
    Retain {
        handle: AssetHandleId,
        inputs: ProjectImportObservations,
        candidate: Box<dyn Asset>,
    },
}

pub(super) type ProjectReloadCandidate =
    Box<dyn FnOnce(&World) -> Result<StagedProjectReload, AssetLoadError> + Send + Sync>;

struct ProjectReloadProduct {
    reference: AssetProductRef,
    handle: AssetHandleId,
    slot: AssetSlotRevision,
    version: AssetVersion,
    was_loaded: bool,
    loader: RegisteredLoader,
    previous: Arc<ProjectImportObservations>,
}

pub(crate) struct ProjectReload {
    id: AssetId,
    products: Vec<ProjectReloadProduct>,
}

pub(crate) struct PreparedProjectReload {
    request: ProjectReload,
    result: Result<ReloadCandidates, AssetLoadError>,
}

#[derive(Default)]
struct ReloadCandidates {
    decoded: Vec<ProjectReloadCandidate>,
    removed: Vec<(AssetHandleId, AssetProductRef)>,
}

pub(crate) fn resident_project_import_sources(
    world: &World,
    changed: Option<&BTreeSet<AssetId>>,
) -> BTreeSet<AssetId> {
    world
        .get_resource::<PublishedProjectImports>()
        .into_iter()
        .flat_map(|imports| &imports.entries)
        .filter_map(|(&handle, (slot, observed))| {
            let (reference, _) = published_project_product(world, handle, slot)?;
            let source = reference.source_id();
            let failed = world
                .resource::<AssetStates>()
                .state(handle)
                .is_some_and(|state| matches!(state.load_state(), LoadState::Failed { .. }));
            (failed
                || changed.is_none_or(|changed| {
                    changed.contains(&source) || observed.affected_by(changed)
                }))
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
                published_project_product(world, handle, slot).is_some()
            });
            imports.removal_epoch = removal_epoch;
            // Direct edits to a typed store have no AssetStates event or removal epoch.
            imports.next_prune = Some(now + std::time::Duration::from_secs(1));
        },
    );
}

fn published_project_product<'w>(
    world: &'w World,
    handle: AssetHandleId,
    slot: &crate::AssetSlotRevision,
) -> Option<(AssetProductRef, &'w RegisteredLoader)> {
    let server = world.get_resource::<AssetServer>()?;
    let reference = server.product(handle)?;
    let asset_type = server.claimed_type(handle)?;
    let loader = server.runtime.registry.loaders.get(&asset_type)?;
    (world
        .get_resource::<AssetStates>()?
        .published_slot_revision(handle)
        == Some(slot)
        && loader.0.published_slot_matches(world, handle, slot))
    .then_some((reference, loader))
}

impl ProjectReload {
    pub(crate) fn observe(world: &World, source: &RuntimeAssetSource, id: AssetId) -> Option<Self> {
        let states = world.get_resource::<AssetStates>()?;
        let products: Vec<_> = world
            .get_resource::<PublishedProjectImports>()?
            .entries
            .iter()
            .filter_map(|(&handle, (slot, previous))| {
                let (reference, loader) = published_project_product(world, handle, slot)?;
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
        (!products.is_empty()).then_some(Self { id, products })
    }

    pub(crate) fn prepare(self, source: &RuntimeAssetSource) -> PreparedProjectReload {
        let result = catch_asset_load(AssetProductRef::primary(self.id), || self.decode(source));
        PreparedProjectReload {
            request: self,
            result,
        }
    }

    fn decode(&self, source: &RuntimeAssetSource) -> Result<ReloadCandidates, AssetLoadError> {
        let id = self.id;
        let mut imports = BTreeMap::new();
        if let Some(import) = source.project_import(AssetProductRef::primary(id))? {
            imports.insert(id, import);
        }
        let mut candidates = ReloadCandidates::default();
        for product in &self.products {
            let ProjectReloadProduct {
                reference,
                handle,
                loader,
                previous,
                was_loaded,
                ..
            } = product;
            let raw = match imports.get(&id) {
                Some(import) => {
                    if import.bundle.get(*reference).is_none() {
                        candidates.removed.push((*handle, *reference));
                        continue;
                    }
                    None
                }
                None => Some(
                    source
                        .backend()
                        .read_product(*reference, loader.0.cooked_kind())?,
                ),
            };
            let root_unchanged = match imports.get(&id) {
                Some(import) => previous
                    .imports
                    .get(&id)
                    .is_some_and(|old| old.matches(&import.inputs)),
                None => raw.as_ref().is_some_and(|payload| {
                    previous.raw_products.get(reference)
                        == Some(&RawProductFingerprint::new(
                            source,
                            *reference,
                            &payload.bytes,
                        ))
                }),
            };
            if root_unchanged
                && *was_loaded
                && project_dependencies_match(source, id, &previous.imports, &mut imports)
                && raw_dependencies_match(source, *reference, &previous.raw_products)
            {
                for (&target, &expected) in &previous.linked_products {
                    source.backend().probe_resident(target, expected)?;
                }
                continue;
            }
            candidates
                .decoded
                .push(Arc::clone(&loader.0).prepare_project_reload(
                    *reference,
                    *handle,
                    source,
                    ReloadInput {
                        imports: &mut imports,
                        raw,
                    },
                    *was_loaded && previous.tracks_import(id),
                )?);
        }
        Ok(candidates)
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
                && published_project_product(world, product.handle, &product.slot).is_some()
                && states.state(product.handle).is_some_and(|state| {
                    state.version() == product.version
                        && (state.load_state() == &LoadState::Loaded) == product.was_loaded
                })
        })
    }
}

impl PreparedProjectReload {
    /// A stale result is discarded as a unit, including any diagnostics from that attempt.
    pub(crate) fn publish(self, world: &mut World) -> Option<Result<(), AssetLoadError>> {
        if !self.request.is_current(world) {
            return None;
        }
        let result = self.result.and_then(|candidates| candidates.publish(world));
        if let Err(error) = &result {
            let message = error.to_string();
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
                    inputs,
                    candidate,
                } => {
                    record_project_import_observations(world, handle, inputs);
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
                            published_project_product(world, event.handle, slot).is_some()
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

fn raw_dependencies_match(
    source: &RuntimeAssetSource,
    root: AssetProductRef,
    previous: &BTreeMap<AssetProductRef, RawProductFingerprint>,
) -> bool {
    previous.iter().all(|(&reference, fingerprint)| {
        reference == root
            || source
                .backend()
                .read_product(reference, None)
                .is_ok_and(|payload| {
                    payload.mode == RuntimeAssetMode::Source
                        && RawProductFingerprint::new(source, reference, &payload.bytes)
                            == *fingerprint
                })
    })
}

fn project_dependencies_match(
    source: &RuntimeAssetSource,
    root: AssetId,
    previous: &BTreeMap<AssetId, Arc<ProjectImportInputs>>,
    current: &mut BTreeMap<AssetId, Arc<ProjectImport>>,
) -> bool {
    for (&id, old) in previous {
        if id == root {
            continue;
        }
        let import = match current.entry(id) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                let Ok(Some(import)) = source.project_import(AssetProductRef::primary(id)) else {
                    // The new product may have dropped this dependency. Let its loader decide.
                    return false;
                };
                entry.insert(import)
            }
        };
        if !old.matches(&import.inputs) {
            return false;
        }
    }
    true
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

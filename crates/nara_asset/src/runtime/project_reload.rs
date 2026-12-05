use std::{collections::BTreeMap, sync::Arc};

use nara_core::AssetId;
use nara_ecs::World;

use crate::{
    Asset, AssetEvents, AssetHandleId, AssetProductRef, AssetServer, AssetStates, AssetVersion,
    LoadState, RuntimeAssetMode, RuntimeAssetPayload, RuntimeAssetSource,
};

use super::{
    AssetLoadError, DecodedAsset, ProjectImport, ProjectImportInputs, PublishedProjectImports,
    RegisteredLoader, publication_states,
};

impl ProjectImportInputs {
    fn matches(&self, current: &Self) -> bool {
        current.dependencies.is_some() && (std::ptr::eq(self, current) || self == current)
    }
}

#[derive(Default)]
pub(super) struct ProjectImportObservations {
    pub(super) root: Option<(std::path::PathBuf, String)>,
    pub(super) raw_products: BTreeMap<AssetProductRef, blake3::Hash>,
    pub(super) imports: BTreeMap<AssetId, Arc<ProjectImportInputs>>,
}

impl ProjectImportObservations {
    pub(super) fn tracks_import(&self, root: AssetId) -> bool {
        self.imports.contains_key(&root)
            && self
                .imports
                .values()
                .all(|inputs| inputs.dependencies.is_some())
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
    Publish(AssetVersion, DecodedAsset),
    Retain {
        handle: AssetHandleId,
        inputs: ProjectImportObservations,
        candidate: Box<dyn Asset>,
    },
}

pub(crate) fn resident_project_import_sources(
    world: &World,
) -> std::collections::BTreeSet<AssetId> {
    world
        .get_resource::<PublishedProjectImports>()
        .into_iter()
        .flat_map(|imports| &imports.entries)
        .filter_map(|(&handle, (slot, _))| {
            published_project_product(world, handle, slot)
                .map(|(reference, _)| reference.source_id())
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

pub(crate) fn refresh_project_import(
    world: &mut World,
    source: &RuntimeAssetSource,
    id: AssetId,
) -> Result<(), AssetLoadError> {
    let states = publication_states(world)?;
    let Some(observations) = world.get_resource::<PublishedProjectImports>() else {
        return Ok(());
    };
    let products: Vec<_> = observations
        .entries
        .iter()
        .filter_map(|(&handle, (slot, inputs))| {
            let (reference, loader) = published_project_product(world, handle, slot)?;
            (reference.source_id() == id && !source.has_product_override(reference))
                .then(|| (reference, handle, loader.clone(), Arc::clone(inputs)))
        })
        .collect();
    if products.is_empty() {
        return Ok(());
    }

    let staged = (|| -> Result<_, AssetLoadError> {
        let mut imports = BTreeMap::new();
        if let Some(import) = source.project_import(AssetProductRef::primary(id))? {
            imports.insert(id, import);
        }
        let mut removed = Vec::new();
        let mut staged = Vec::new();
        for (reference, handle, loader, previous) in &products {
            let raw = match imports.get(&id) {
                Some(import) => {
                    if import.bundle.get(*reference).is_none() {
                        removed.push((*handle, *reference));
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
                    previous.raw_products.get(reference) == Some(&blake3::hash(&payload.bytes))
                }),
            };
            if root_unchanged
                && states
                    .state(*handle)
                    .is_some_and(|state| state.load_state() == &LoadState::Loaded)
                && project_dependencies_match(source, id, &previous.imports, &mut imports)
                && raw_dependencies_match(source, *reference, &previous.raw_products)
            {
                continue;
            }
            staged.push(loader.0.stage_project_reload(
                world,
                *reference,
                *handle,
                source,
                ReloadInput {
                    imports: &mut imports,
                    raw,
                },
                previous,
            )?);
        }
        Ok((staged, removed))
    })();
    let (staged, removed) = match staged {
        Ok(batch) => batch,
        Err(error) => {
            let message = error.to_string();
            for (_, handle, _, _) in products {
                record_project_reload_failure(world, handle, &message);
            }
            return Err(error);
        }
    };

    // Hold replaced values and discarded candidates until the whole batch is published.
    let mut retired = Vec::with_capacity(staged.len());
    for reload in staged {
        match reload {
            StagedProjectReload::Publish(version, publish) => {
                retired.extend(publish(world, version));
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
    for (handle, reference) in removed {
        record_project_reload_failure(
            world,
            handle,
            &AssetLoadError::NotFound { reference }.to_string(),
        );
    }
    Ok(())
}

fn raw_dependencies_match(
    source: &RuntimeAssetSource,
    root: AssetProductRef,
    previous: &BTreeMap<AssetProductRef, blake3::Hash>,
) -> bool {
    previous.iter().all(|(&reference, hash)| {
        reference == root
            || source
                .backend()
                .read_product(reference, None)
                .is_ok_and(|payload| {
                    payload.mode == RuntimeAssetMode::Source
                        && blake3::hash(&payload.bytes) == *hash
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
        states.fail_loading(
            handle,
            message.to_owned(),
            &mut world.resource_mut::<AssetEvents>(),
        );
    });
}

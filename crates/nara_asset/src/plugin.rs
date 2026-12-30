use nara_app::{
    App, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId, RollbackCompatibility,
};
use nara_asset_core::{AssetCommit, AssetRemovalEpoch};
use nara_ecs::{Mut, ResMut, SystemParam, World};

use crate::{
    Asset, AssetError, AssetEvents, AssetServer, AssetStateError, AssetStates, Assets, Handle,
};

#[derive(Debug, Default, Clone, Copy)]
pub struct AssetPlugin;

pub const ASSET_PLUGIN_ID: PluginId = PluginId::new("nara.asset");
pub const ASSET_PLUGIN_DECLARATION: PluginDeclaration =
    PluginDeclaration::new(ASSET_PLUGIN_ID, PluginCategory::Asset).with_rollback_compatibility(
        RollbackCompatibility::Incompatible {
            reason: "Asset publication depends on I/O completion outside fixed-tick replay",
        },
    );

impl Plugin for AssetPlugin {
    fn declaration() -> &'static PluginDeclaration {
        &ASSET_PLUGIN_DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.init_resource::<AssetServer>()?;
        app.init_resource::<AssetStates>()?;
        app.init_resource::<AssetEvents>()?;
        crate::runtime::install(app)?;
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AddAssetError {
    #[error("install AssetPlugin before adding a runtime asset")]
    MissingAssetPlugin,
    #[error(transparent)]
    Reserve(#[from] AssetError),
    #[error(transparent)]
    Publish(#[from] AssetStateError),
}

/// Typed asset access for ECS systems. Install [`AssetPlugin`] and initialize `Assets<T>`
/// (asset loader plugins do this) before scheduling systems that use this parameter.
#[derive(SystemParam)]
pub struct AssetStore<'w, T: Asset> {
    server: ResMut<'w, AssetServer>,
    assets: ResMut<'w, Assets<T>>,
    states: ResMut<'w, AssetStates>,
    events: ResMut<'w, AssetEvents>,
}

impl<T: Asset> AssetStore<'_, T> {
    /// Allocates a procedural asset and publishes its first usable version immediately.
    pub fn add(&mut self, value: T) -> Result<Handle<T>, AddAssetError> {
        let handle = self.server.reserve_anonymous::<T>()?;
        self.insert(handle, value)?;
        Ok(handle)
    }

    #[must_use]
    pub fn get(&self, handle: Handle<T>) -> Option<&T> {
        self.assets.get(handle)
    }

    /// Marks the asset modified when borrowing it mutably, even if the caller makes no edits.
    pub fn get_mut(&mut self, handle: Handle<T>) -> Result<Option<&mut T>, AddAssetError> {
        Ok(self
            .assets
            .get_mut_loaded(handle, &mut self.states, &mut self.events)?)
    }

    /// Publishes a new value at an existing handle and returns the previous value, if any.
    pub fn insert(&mut self, handle: Handle<T>, value: T) -> Result<Option<T>, AddAssetError> {
        self.server.claim::<T>(handle.id())?;
        let ticket = self.states.prepare_commit(handle)?;
        let previous =
            self.assets
                .commit_prepared(ticket, value, &mut self.states, &mut self.events)?;
        if let Some(owner) = self.server.product(handle.id()) {
            self.server.set_dependencies(owner, Vec::new());
        }
        Ok(previous)
    }

    /// Permanently releases an anonymous procedural asset. Use `remove` to retain its
    /// identity for later insertion. Product-backed assets remain untouched.
    pub fn retire(&mut self, handle: Handle<T>) -> Result<Option<T>, AddAssetError> {
        Ok(self
            .assets
            .retire(handle, &mut self.server, &mut self.states, &mut self.events)?)
    }

    /// Removes a resident asset unless a product lease still pins it.
    pub fn remove(&mut self, handle: Handle<T>) -> Result<Option<T>, AddAssetError> {
        if !self.assets.contains_id(handle.id()) {
            return Ok(None);
        }
        let Some(product) = self.server.product(handle.id()) else {
            return Ok(self.assets.remove_with_state(
                handle,
                &mut self.states,
                &mut self.events,
            )?);
        };
        let leases = self.server.leases().clone();
        let ticket = self.states.prepare_commit(handle)?;
        let epoch = AssetStates::reserve_removal_epoch()?;
        let Some(removed) = leases.take_unleased(product, &mut self.assets, handle) else {
            return Ok(None);
        };
        self.states
            .commit_removal(ticket, epoch, &mut self.events)?;
        self.server.dependency_graph_mut().remove_owner(product);
        Ok(Some(removed))
    }
}

/// Publishes a heterogeneous set of replacements and removals in one exclusive world scope.
/// Each handle has one final operation. Validation errors leave all stores and events intact.
#[derive(Default)]
pub struct AssetBatch {
    edits: std::collections::BTreeMap<crate::AssetHandleId, BatchEdit>,
}

type ApplyEdit = Box<
    dyn FnOnce(
        &mut World,
        Option<AssetRemovalEpoch>,
    ) -> Result<Option<Box<dyn Asset>>, AssetStateError>,
>;
type PrepareEdit = Box<dyn FnOnce(&AssetStates) -> Result<ApplyEdit, AssetStateError>>;

struct BatchEdit {
    initialize: Option<fn(&mut World)>,
    prepare: PrepareEdit,
}

impl AssetBatch {
    /// The last operation for a repeated handle wins.
    pub fn stage<T: Asset>(&mut self, handle: Handle<T>, value: Option<T>) {
        self.edits.insert(
            handle.id(),
            BatchEdit {
                initialize: value
                    .as_ref()
                    .map(|_| init_asset_store::<T> as fn(&mut World)),
                prepare: Box::new(move |states| {
                    let ticket = states.prepare_commit(handle)?;
                    Ok(Box::new(move |world, epoch| match value {
                        Some(value) => {
                            commit_resident_asset(world, ticket, value).map(|previous| {
                                previous.map(|value| Box::new(value) as Box<dyn Asset>)
                            })
                        }
                        None => {
                            let (mut states, mut events) = publication_resources(world);
                            states.commit_removal(
                                ticket,
                                epoch.expect("batch has a removal"),
                                &mut events,
                            )?;
                            Ok(world
                                .get_resource_mut::<Assets<T>>()
                                .and_then(|mut assets| assets.remove(handle))
                                .map(|value| Box::new(value) as Box<dyn Asset>))
                        }
                    }))
                }),
            },
        );
    }

    /// Requires the resources installed by AssetPlugin.
    pub fn commit(self, world: &mut World) -> Result<(), AssetStateError> {
        for &id in self.edits.keys() {
            world.resource::<AssetStates>().next_version(id)?;
        }
        let epoch = self
            .edits
            .values()
            .any(|edit| edit.initialize.is_none())
            .then(AssetStates::reserve_removal_epoch)
            .transpose()?;
        // Store initialization can run lifecycle hooks. Complete it before taking tickets.
        for edit in self.edits.values() {
            if let Some(initialize) = edit.initialize {
                initialize(world);
            }
        }
        let states = world.resource::<AssetStates>();
        let edits = self
            .edits
            .into_values()
            .map(|edit| (edit.prepare)(states))
            .collect::<Result<Vec<_>, _>>()?;
        let mut retired = Vec::new();
        for edit in edits {
            retired.extend(edit(world, epoch)?);
        }
        Ok(())
    }
}

fn init_asset_store<T: Asset>(world: &mut World) {
    world.init_resource::<Assets<T>>();
}

/// Makes a procedural asset ready for immediate use by the game and renderer.
pub fn add_asset<T: Asset>(world: &mut World, value: T) -> Result<Handle<T>, AddAssetError> {
    ensure_asset_plugin(world)?;
    let handle = world
        .resource_mut::<AssetServer>()
        .reserve_anonymous::<T>()?;
    publish_asset(world, handle, value)?;
    Ok(handle)
}

pub(crate) fn ensure_asset_plugin(world: &World) -> Result<(), AddAssetError> {
    if !world.contains_resource::<AssetServer>()
        || !world.contains_resource::<AssetStates>()
        || !world.contains_resource::<AssetEvents>()
    {
        return Err(AddAssetError::MissingAssetPlugin);
    }
    Ok(())
}

pub(crate) fn publish_asset<T: Asset>(
    world: &mut World,
    handle: Handle<T>,
    value: T,
) -> Result<(), AssetStateError> {
    let ticket = world.resource::<AssetStates>().prepare_commit(handle)?;
    world.init_resource::<Assets<T>>();
    match commit_resident_asset(world, ticket, value) {
        Ok(_) | Err(AssetStateError::StaleCommit { .. }) => Ok(()),
        Err(error) => Err(error),
    }
}

/// Borrows publication resources in place, without flushing commands or running lifecycle hooks.
pub(crate) fn publication_resources(
    world: &mut World,
) -> (Mut<'_, AssetStates>, Mut<'_, AssetEvents>) {
    let entities = [
        world.resource_entity::<AssetStates>().unwrap(),
        world.resource_entity::<AssetEvents>().unwrap(),
    ];
    let [states, events] = world.get_entity_mut(entities).unwrap();
    (
        states.into_mut::<AssetStates>().unwrap(),
        events.into_mut::<AssetEvents>().unwrap(),
    )
}

pub(crate) fn commit_resident_asset<T: Asset>(
    world: &mut World,
    ticket: AssetCommit<T>,
    value: T,
) -> Result<Option<T>, AssetStateError> {
    let entities = [
        world.resource_entity::<Assets<T>>().unwrap(),
        world.resource_entity::<AssetStates>().unwrap(),
        world.resource_entity::<AssetEvents>().unwrap(),
    ];
    let [assets, states, events] = world.get_entity_mut(entities).unwrap();
    let mut assets = assets.into_mut::<Assets<T>>().unwrap();
    let mut states = states.into_mut::<AssetStates>().unwrap();
    let mut events = events.into_mut::<AssetEvents>().unwrap();
    assets.commit_prepared(ticket, value, &mut states, &mut events)
}

#[cfg(test)]
#[path = "../tests/unit/asset_store.rs"]
mod tests;

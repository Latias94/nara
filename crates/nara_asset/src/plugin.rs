use nara_app::{
    App, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId, RollbackCompatibility,
};
use nara_asset_core::{AssetCommit, AssetRemovalEpoch};
use nara_ecs::{ResMut, SystemParam, World};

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
        Ok(self
            .publication()
            .replace(ticket, value, Default::default())?)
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
        let ticket = self.states.prepare_commit(handle)?;
        Ok(self
            .publication()
            .revoke(ticket, AssetStates::reserve_removal_epoch()?, false)?)
    }

    fn publication(&mut self) -> Publication<'_, T> {
        Publication {
            server: Some(&mut self.server),
            assets: Some(&mut self.assets),
            states: &mut self.states,
            events: &mut self.events,
        }
    }
}

#[derive(Default)]
pub(crate) struct Dependencies {
    pub products: Vec<crate::AssetProductRef>,
    pub edges: Vec<crate::AssetDependencyEdge>,
}

pub(crate) struct Publication<'a, T: Asset> {
    server: Option<&'a mut AssetServer>,
    assets: Option<&'a mut Assets<T>>,
    states: &'a mut AssetStates,
    events: &'a mut AssetEvents,
}

impl<T: Asset> Publication<'_, T> {
    pub(crate) fn replace(
        self,
        ticket: AssetCommit<T>,
        value: T,
        deps: Dependencies,
    ) -> Result<Option<T>, AssetStateError> {
        let id = ticket.handle().id();
        let previous = self.assets.expect("initialized store").commit_prepared(
            ticket,
            value,
            self.states,
            self.events,
        )?;
        self.states.set_dependencies(id, deps.products);
        if let Some(server) = self.server
            && let Some(owner) = server.product(id)
        {
            server.set_dependencies(owner, deps.edges);
        }
        Ok(previous)
    }

    fn revoke(
        self,
        ticket: AssetCommit<T>,
        epoch: AssetRemovalEpoch,
        explicit: bool,
    ) -> Result<Option<T>, AssetStateError> {
        self.states.validate_commit(&ticket)?;
        let handle = ticket.handle();
        let owner = self
            .server
            .as_deref()
            .and_then(|server| server.product(handle.id()));
        let removed =
            if !explicit && let (Some(server), Some(owner)) = (self.server.as_deref(), owner) {
                let Some(value) = server.leases().take_unleased(
                    owner,
                    self.assets.expect("resident store"),
                    handle,
                ) else {
                    return Ok(None);
                };
                Some(value)
            } else {
                self.assets.and_then(|assets| assets.remove(handle))
            };
        self.states.commit_removal(ticket, epoch, self.events)?;
        if let (Some(server), Some(owner)) = (self.server, owner) {
            server.dependency_graph_mut().remove_owner(owner);
        }
        Ok(removed)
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
                    Ok(Box::new(move |world, epoch| {
                        let previous = with_publication(world, None, |publication| match value {
                            Some(value) => publication.replace(ticket, value, Default::default()),
                            None => publication.revoke(
                                ticket,
                                epoch.expect("batch has a removal"),
                                true,
                            ),
                        })?;
                        Ok(previous.map(|value| Box::new(value) as Box<dyn Asset>))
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
        world.flush();
        for &id in self.edits.keys() {
            check_claim(world, id)?;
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
    world.flush();
    if superseded(world, &ticket)? {
        return Ok(());
    }
    with_publication(world, None, |publication| {
        publication.replace(ticket, value, Default::default())
    })?;
    Ok(())
}

fn check_claim(world: &World, id: crate::AssetHandleId) -> Result<(), AssetStateError> {
    if id.is_server_anonymous()
        && world
            .get_resource::<AssetServer>()
            .and_then(|server| server.claimed_type(id))
            .is_none()
    {
        return Err(AssetStateError::UnknownAsset { id });
    }
    Ok(())
}

pub(crate) fn superseded<T>(
    world: &World,
    ticket: &AssetCommit<T>,
) -> Result<bool, AssetStateError> {
    let states = world.resource::<AssetStates>();
    let id = ticket.handle().id();
    check_claim(world, id)?;
    match states.validate_commit(ticket) {
        Ok(()) => Ok(false),
        Err(AssetStateError::StaleCommit { .. })
            if states
                .published_version_in(world, id)
                .is_some_and(|version| version >= ticket.version()) =>
        {
            Ok(true)
        }
        Err(error) => Err(error),
    }
}

// Keep the store detached only for callers whose lifecycle hooks require reinsertion.
pub(crate) fn with_publication<T: Asset, R>(
    world: &mut World,
    detached: Option<&mut Assets<T>>,
    apply: impl FnOnce(Publication<'_, T>) -> R,
) -> R {
    // A resource entity survives resource_scope even while its value is detached.
    let server = world
        .resource_entity::<AssetServer>()
        .filter(|_| world.contains_resource::<AssetServer>());
    let assets = world
        .resource_entity::<Assets<T>>()
        .filter(|_| detached.is_none() && world.contains_resource::<Assets<T>>());
    let ids = [
        world.resource_entity::<AssetStates>(),
        world.resource_entity::<AssetEvents>(),
        server,
        assets,
    ];
    let ids = ids.into_iter().flatten().collect::<Vec<_>>();
    let mut entities = world.get_entity_mut(ids.as_slice()).unwrap().into_iter();
    let mut states = entities.next().unwrap().into_mut::<AssetStates>().unwrap();
    let mut events = entities.next().unwrap().into_mut::<AssetEvents>().unwrap();
    let mut server = server.map(|_| entities.next().unwrap().into_mut::<AssetServer>().unwrap());
    let mut assets = assets.map(|_| entities.next().unwrap().into_mut::<Assets<T>>().unwrap());
    apply(Publication {
        server: server.as_deref_mut(),
        assets: detached.or(assets.as_deref_mut()),
        states: &mut states,
        events: &mut events,
    })
}

pub(crate) fn evict<T: Asset>(
    world: &mut World,
    handle: Handle<T>,
) -> Result<Option<T>, AssetStateError> {
    let ticket = world.resource::<AssetStates>().prepare_commit(handle)?;
    let epoch = AssetStates::reserve_removal_epoch()?;
    with_publication(world, None, |publication| {
        publication.revoke(ticket, epoch, false)
    })
}

#[cfg(test)]
#[path = "../tests/unit/asset_store.rs"]
mod tests;

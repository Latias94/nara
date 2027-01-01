use nara_app::{
    App, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId, RollbackCompatibility,
};
use nara_asset_core::{AssetCommit, AssetRemovalEpoch};
use nara_ecs::{Entity, EntityMut, ResMut, Resource, SystemParam, World};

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

    /// Reserves a product-backed asset identity and publishes its value immediately.
    pub fn add_product(
        &mut self,
        product: crate::AssetProductRef,
        value: T,
    ) -> Result<Handle<T>, AddAssetError> {
        let handle = self.server.reserve_product::<T>(product)?;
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
            assets: &mut self.assets,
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
    assets: &'a mut Assets<T>,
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
        let previous = self
            .assets
            .commit_prepared(ticket, value, self.states, self.events)?;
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
                let Some(value) = server.leases().take_unleased(owner, self.assets, handle) else {
                    return Ok(None);
                };
                Some(value)
            } else {
                self.assets.remove(handle)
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

struct BatchResources<'w> {
    states: nara_ecs::Mut<'w, AssetStates>,
    events: nara_ecs::Mut<'w, AssetEvents>,
    server: Option<nara_ecs::Mut<'w, AssetServer>>,
    stores: std::collections::BTreeMap<Entity, EntityMut<'w>>,
}

type ApplyEdit = Box<
    dyn FnOnce(
        &mut BatchResources<'_>,
        Option<AssetRemovalEpoch>,
    ) -> Result<Option<Box<dyn Asset>>, AssetStateError>,
>;
type PrepareEdit =
    Box<dyn FnOnce(&World, &AssetStates) -> Result<(Entity, ApplyEdit), AssetStateError>>;

struct BatchEdit {
    initialize: fn(&mut World),
    removal: bool,
    asset_type: std::any::TypeId,
    prepare: PrepareEdit,
}

fn required<R: Resource>(world: &World) -> Result<&R, AssetStateError> {
    world
        .get_resource::<R>()
        .ok_or(AssetStateError::MissingResource {
            resource: std::any::type_name::<R>(),
        })
}

impl AssetBatch {
    /// The last operation for a repeated handle wins.
    pub fn stage<T: Asset>(&mut self, handle: Handle<T>, value: Option<T>) {
        self.edits.insert(
            handle.id(),
            BatchEdit {
                initialize: init_asset_store::<T>,
                removal: value.is_none(),
                asset_type: std::any::TypeId::of::<T>(),
                prepare: Box::new(move |world, states| {
                    required::<Assets<T>>(world)?;
                    let store = world.resource_entity::<Assets<T>>().unwrap();
                    let ticket = states.prepare_commit(handle)?;
                    let apply: ApplyEdit = Box::new(move |resources, epoch| {
                        // The exclusive entity borrow spans preflight through the last edit.
                        let mut assets = resources
                            .stores
                            .get_mut(&store)
                            .unwrap()
                            .get_mut::<Assets<T>>()
                            .unwrap();
                        let publication = Publication {
                            assets: &mut assets,
                            states: &mut resources.states,
                            events: &mut resources.events,
                            server: resources.server.as_deref_mut(),
                        };
                        let previous = match value {
                            Some(value) => publication.replace(ticket, value, Default::default()),
                            None => publication.revoke(
                                ticket,
                                epoch.expect("batch has a removal"),
                                true,
                            ),
                        }?;
                        Ok(previous.map(|value| Box::new(value) as Box<dyn Asset>))
                    });
                    Ok((store, apply))
                }),
            },
        );
    }

    /// Requires the resources installed by AssetPlugin for server-backed handles.
    pub fn commit(self, world: &mut World) -> Result<(), AssetStateError> {
        for edit in self.edits.values() {
            (edit.initialize)(world);
        }
        world.flush();
        let states = required::<AssetStates>(world)?;
        required::<AssetEvents>(world)?;
        let removing = self.edits.values().any(|edit| edit.removal);
        let mut stores = std::collections::BTreeSet::new();
        let mut edits = Vec::with_capacity(self.edits.len());
        let mut pending = Vec::new();
        for (id, edit) in self.edits {
            match check_claim(world, id, edit.asset_type) {
                Err(AssetStateError::UnknownAsset { .. })
                    if !id.is_anonymous() && !edit.removal =>
                {
                    pending.push((id, edit.asset_type))
                }
                result => result?,
            }
            let (store, apply) = (edit.prepare)(world, states)?;
            stores.insert(store);
            edits.push(apply);
        }
        let server = world
            .resource_entity::<AssetServer>()
            .filter(|_| world.contains_resource::<AssetServer>());
        let mut ids = vec![
            world.resource_entity::<AssetStates>().unwrap(),
            world.resource_entity::<AssetEvents>().unwrap(),
        ];
        ids.extend(server);
        ids.extend(&stores);
        let mut entities = world.get_entity_mut(ids.as_slice()).unwrap().into_iter();
        let mut resources = BatchResources {
            states: entities.next().unwrap().into_mut::<AssetStates>().unwrap(),
            events: entities.next().unwrap().into_mut::<AssetEvents>().unwrap(),
            server: server.map(|_| entities.next().unwrap().into_mut::<AssetServer>().unwrap()),
            stores: stores.into_iter().zip(entities).collect(),
        };
        // No resource hooks, user drops or duplicate tickets between reservation and publication.
        let mut retired = Vec::with_capacity(edits.len());
        let epoch = match resources.server.as_deref_mut() {
            Some(server) => server.as_mut().admit_batch_products(&pending, removing)?,
            None => removing
                .then(AssetStates::reserve_removal_epoch)
                .transpose()?,
        };
        for edit in edits {
            retired.extend(edit(&mut resources, epoch)?);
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

/// Reserves a product-backed asset identity and publishes its value immediately.
pub fn add_asset_product<T: Asset>(
    world: &mut World,
    product: crate::AssetProductRef,
    value: T,
) -> Result<Handle<T>, AddAssetError> {
    ensure_asset_plugin(world)?;
    let mut server = world.resource::<AssetServer>().clone();
    server.validate_product_type::<T>(product)?;
    let handle = server.reserve_product::<T>(product)?;
    let mut batch = AssetBatch::default();
    batch.stage(handle, Some(value));
    batch.commit(world)?;
    Ok(handle)
}

/// Publishes a product-backed asset if it does not yet have a published value in the world.
pub fn publish_product_if_missing<T: Asset>(
    world: &mut World,
    product: crate::AssetProductRef,
    value: impl FnOnce() -> T,
) -> Result<Handle<T>, AddAssetError> {
    ensure_asset_plugin(world)?;
    {
        let server = world.resource::<AssetServer>();
        server.validate_product_type::<T>(product)?;
        if let Some(handle) = server.get_product_handle::<T>(product) {
            let already_published = world
                .get_resource::<Assets<T>>()
                .filter(|assets| assets.get(handle).is_some())
                .and_then(|assets| {
                    let slot = assets.slot_revision_by_id(handle.id());
                    world
                        .resource::<AssetStates>()
                        .state(handle.id())?
                        .published_value_for::<T>(slot)
                })
                .is_some();
            if already_published {
                return Ok(handle);
            }
        }
    }
    let next = value();
    let mut server = world.resource::<AssetServer>().clone();
    let handle = server.reserve_product::<T>(product)?;
    let mut batch = AssetBatch::default();
    batch.stage(handle, Some(next));
    batch.commit(world)?;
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

fn check_claim(
    world: &World,
    id: crate::AssetHandleId,
    asset_type: std::any::TypeId,
) -> Result<(), AssetStateError> {
    if id.is_anonymous() && !id.is_server_anonymous() {
        return Ok(());
    }
    let server = required::<AssetServer>(world)?;
    if id.is_server_anonymous() && !server.as_ref().owns_anonymous(id) {
        return Err(AssetStateError::UnknownAsset { id });
    }
    match server.claimed_type(id) {
        None => Err(AssetStateError::UnknownAsset { id }),
        Some(ty) if ty != asset_type => Err(AssetStateError::TypeMismatch { id }),
        Some(_) => Ok(()),
    }
}

pub(crate) fn published_at_least<T: Asset>(
    world: &World,
    handle: Handle<T>,
    version: crate::AssetVersion,
) -> bool {
    world
        .get_resource::<AssetStates>()
        .and_then(|states| states.state(handle.id()))
        .and_then(|state| {
            let slot = world
                .get_resource::<Assets<T>>()?
                .slot_revision_by_id(handle.id());
            state.published_value_for::<T>(slot)
        })
        .is_some_and(|actual| actual >= version)
}

pub(crate) fn superseded<T: Asset>(
    world: &World,
    ticket: &AssetCommit<T>,
) -> Result<bool, AssetStateError> {
    let states = required::<AssetStates>(world)?;
    required::<AssetEvents>(world)?;
    required::<Assets<T>>(world)?;
    check_claim(world, ticket.handle().id(), std::any::TypeId::of::<T>())?;
    match states.validate_commit(ticket) {
        Ok(()) => Ok(false),
        Err(AssetStateError::StaleCommit { .. })
            if published_at_least(world, ticket.handle(), ticket.version()) =>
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
        assets: detached
            .or(assets.as_deref_mut())
            .expect("preflighted asset store"),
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

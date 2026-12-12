use nara_app::{App, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_ecs::{Mut, ResMut, SystemParam, World};

use crate::{
    Asset, AssetError, AssetEvents, AssetServer, AssetStateError, AssetStates, AssetVersion,
    Assets, Handle,
};

#[derive(Debug, Default, Clone, Copy)]
pub struct AssetPlugin;

pub const ASSET_PLUGIN_ID: PluginId = PluginId::new("nara.asset");
pub const ASSET_PLUGIN_DECLARATION: PluginDeclaration =
    PluginDeclaration::new(ASSET_PLUGIN_ID, PluginCategory::Asset);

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
        let version = self.states.next_version(handle.id())?;
        let previous = self.assets.commit_loaded_version(
            handle,
            value,
            version,
            &mut self.states,
            &mut self.events,
        );
        if let Some(owner) = self.server.product(handle.id()) {
            self.server.set_dependencies(owner, Vec::new());
        }
        Ok(previous)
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
        Ok(leases
            .if_unleased(product, || {
                let removed =
                    self.assets
                        .remove_with_state(handle, &mut self.states, &mut self.events)?;
                self.server.dependency_graph_mut().remove_owner(product);
                Ok::<_, AssetStateError>(removed)
            })
            .transpose()?
            .flatten())
    }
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
    let version = world.resource::<AssetStates>().next_version(handle.id())?;
    publish_asset_version(world, handle, value, version);
    Ok(())
}

pub(crate) fn publish_asset_version<T: Asset>(
    world: &mut World,
    handle: Handle<T>,
    value: T,
    version: AssetVersion,
) -> Option<T> {
    world.init_resource::<Assets<T>>();
    world.resource_scope(|world, mut assets: Mut<Assets<T>>| {
        world.resource_scope(|world, mut states: Mut<AssetStates>| {
            assets.commit_loaded_version(
                handle,
                value,
                version,
                &mut states,
                &mut world.resource_mut::<AssetEvents>(),
            )
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat};
    use nara_ecs::bevy_ecs::system::SystemState;

    #[test]
    fn asset_store_publishes_the_usable_image_before_the_system_returns() {
        let mut world = World::new();
        world.init_resource::<AssetServer>();
        world.init_resource::<Assets<ImageAsset>>();
        world.init_resource::<AssetStates>();
        world.init_resource::<AssetEvents>();
        let mut system = SystemState::<AssetStore<ImageAsset>>::new(&mut world);
        let mut store = system.get_mut(&mut world).unwrap();
        let image = ImageAsset::new(
            ImageExtent {
                width: 1,
                height: 1,
            },
            ImageFormat::Rgba8,
            ImageColorSpace::Srgb,
            vec![1, 2, 3, 255],
        )
        .unwrap();
        let handle = store.add(image).unwrap();
        let version = store
            .states
            .state(handle.id())
            .unwrap()
            .usable_version()
            .unwrap();
        assert_eq!(store.get(handle).unwrap().pixels(), &[1, 2, 3, 255]);
        assert!(store.get_mut(handle).unwrap().is_some());
        assert_ne!(
            store.states.state(handle.id()).unwrap().usable_version(),
            Some(version)
        );
        assert!(store.remove(handle).unwrap().is_some());
        assert!(
            store
                .states
                .state(handle.id())
                .unwrap()
                .usable_version()
                .is_none()
        );
    }
}

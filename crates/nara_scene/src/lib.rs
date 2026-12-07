//! Scene data and spatial propagation over the Bevy hierarchy.

#[cfg(any(feature = "authoring", feature = "cooked"))]
pub mod animation;
#[cfg(feature = "authoring")]
pub mod authoring;
#[cfg(any(feature = "authoring", feature = "cooked"))]
pub mod components;
#[cfg(feature = "cook")]
pub mod cook;
#[cfg(feature = "cooked")]
pub mod cooked;
mod lifecycle;
#[cfg(any(feature = "authoring", feature = "cooked"))]
pub mod loc;
#[cfg(any(feature = "authoring", feature = "cooked"))]
mod prefab_identity;
#[cfg(feature = "runtime")]
mod runtime;
#[cfg(feature = "save")]
pub mod save;
pub mod spatial;
#[cfg(any(feature = "authoring", feature = "cooked"))]
pub mod table;
#[cfg(any(feature = "authoring", feature = "cooked"))]
pub mod timeline;

pub use lifecycle::{DespawnAfter, Tags};
#[cfg(feature = "runtime")]
pub use runtime::{
    LiveEntityAddress, PrefabAsset, PrefabAssetLoader, PrefabCommandsExt, PrefabInstantiateOptions,
    PrefabMember, PrefabOrigin, PrefabParentUnloadPolicy, PrefabReady, PrefabSpawnOutcome,
    RegisterSceneComponent, ResolveTilemapAssets, SCENE_PLUGIN_ID, SceneAsset, SceneAssetError,
    SceneAssetLoader, SceneError, SceneEvent, SceneInstanceId, SceneInstantiateOptions,
    SceneLoadProgress, SceneLoadState, SceneManager, SceneMember, ScenePlugin, ScenePreloadId,
    SceneRegistry, SceneSpawnOptions, SceneSpawnOutcome, SceneTransition, SceneTransitionClock,
    SceneTransitionEvent, SceneTransitionKind, SceneTransitionPhase, SceneTransitionRequest,
    SceneUpdateSet, TilemapAsset, bridge, instantiate_prefab_asset_sync, instantiate_prefab_sync,
    instantiate_scene_asset_sync, instantiate_scene_sync, register_scene_dependency_validator,
    switch_scene_asset_sync, switch_scene_asset_sync_with_options, switch_scene_sync,
};
pub use spatial::{SPATIAL_PLUGIN_ID, SpatialPlugin, SpatialSet, Visibility};

/// Registers a built-in with the reflection catalog and any installed native scene registry.
#[cfg(feature = "runtime")]
pub fn register_builtin_scene_component<T: nara_reflect::Schema>(
    app: &mut nara_app::App,
) -> Result<(), Box<SceneError>> {
    use nara_reflect::RegisterSchema as _;

    if app.world().contains_resource::<SceneRegistry>() {
        app.register_scene_component::<T>().map_err(Box::new)?;
    }
    if nara_reflect::component_registry(app.world()).is_some() {
        app.ensure_schema::<T>().map_err(SceneError::from)?;
    }
    Ok(())
}

use bevy_ecs::component::Component;

/// A human-readable label for an entity.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Component)]
pub struct Name(pub String);

impl Name {
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self(name.into())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

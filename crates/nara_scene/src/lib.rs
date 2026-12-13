//! Scene data and spatial propagation over the Bevy hierarchy.

#[cfg(all(test, feature = "runtime"))]
extern crate self as nara_scene;

#[cfg(feature = "cook")]
pub mod cook;
#[cfg(feature = "cooked")]
pub mod cooked;
#[cfg(feature = "cooked")]
use nara_scene_data::prefab_identity;
#[cfg(feature = "runtime")]
mod runtime;
#[cfg(any(feature = "authoring", feature = "cooked"))]
pub use components::{
    Spline2d, Spline3d, SplineCurve2d, SplineCurve3d, SplineKind, SplineKnot2d, SplineKnot3d,
};
#[cfg(feature = "authoring")]
pub use nara_scene_data::authoring;
#[cfg(any(feature = "authoring", feature = "cooked"))]
pub use nara_scene_data::components;
pub mod spatial {
    pub use nara_scene_data::spatial::*;
}
pub use spatial::{FloatingOrigin3d, FloatingOriginSettings3d, WorldOriginOffset3d};
pub use spatial::{
    SpatialRoots3d, WorldOriginRebase, WorldOriginRebaseEvent, WorldOriginRebasePoses3d,
    WorldOriginRebaseSet,
};
#[cfg(feature = "runtime")]
mod partition;
#[cfg(feature = "runtime")]
pub use partition::{WorldPartitionPlugin, WorldPartitionState};
pub use spatial::{
    StreamingSource3d, StreamingVolume3d, StreamingVolumeShape3d, WorldPartitionBounds3d,
    WorldPartitionCell, WorldPartitionCellSource, WorldPartitionGrid, WorldPartitionGridSource,
};

pub use nara_scene_data::{
    DespawnAfter, Easing, EntityIdentity, EntityOrderKey, Name, SpatialDiscontinuity, Tags,
};
#[cfg(feature = "runtime")]
pub use runtime::tilemap::{ResolveTilemapAssets, TilemapAsset, install_tilemap_resolution};
#[cfg(feature = "runtime")]
pub use runtime::{
    LiveEntityAddress, PrefabAsset, PrefabAssetLoader, PrefabCommandsExt, PrefabInstantiateOptions,
    PrefabMember, PrefabOrigin, PrefabParentUnloadPolicy, PrefabReady, PrefabSpawnOutcome,
    RegisterSceneComponent, SCENE_PLUGIN_ID, SceneAsset, SceneAssetError, SceneAssetLoader,
    SceneDependencyKinds, SceneError, SceneEvent, SceneInstanceId, SceneInstantiateOptions,
    SceneLoadProgress, SceneLoadState, SceneManager, SceneMember, ScenePlugin, ScenePreloadId,
    SceneRegistry, SceneSpawnOptions, SceneSpawnOutcome, SceneTransition, SceneTransitionClock,
    SceneTransitionEvent, SceneTransitionKind, SceneTransitionPhase, SceneTransitionRequest,
    SceneUpdateSet, bridge, instantiate_prefab_asset_sync, instantiate_prefab_sync,
    instantiate_scene_asset_sync, instantiate_scene_sync, load_scene_path,
    register_optional_scene_dependencies, register_scene_dependency_kinds,
    register_scene_dependency_validator, switch_scene_asset_sync,
    switch_scene_asset_sync_with_options, switch_scene_path, switch_scene_path_sync,
    switch_scene_sync,
};
#[cfg(all(feature = "hot-reload", any(unix, windows)))]
pub use runtime::{SceneHotReloadEvent, SceneHotReloadPlugin};
pub use spatial::{SPATIAL_PLUGIN_ID, SpatialPlugin, SpatialSet, Visibility};

/// Common scene, hierarchy, and spatial APIs for the enabled scene features.
pub mod prelude {
    #[cfg(feature = "authoring")]
    pub use crate::authoring::{SceneDocument, SceneEntity};
    #[cfg(feature = "cooked")]
    pub use crate::cooked::{CookedRegistry, CookedScene};
    pub use crate::spatial::{
        GlobalTransform2d, GlobalTransform3d, Spatial3dPlugin, SpatialPlugin, Transform2d,
        Transform3d,
    };
    pub use crate::{DespawnAfter, EntityIdentity, Name, SpatialDiscontinuity, Tags, Visibility};
    #[cfg(feature = "runtime")]
    pub use crate::{
        PrefabAsset, RegisterSceneComponent, SceneAsset, SceneError, SceneEvent, SceneInstanceId,
        SceneManager, SceneMember, ScenePlugin, load_scene_path, switch_scene_path,
        switch_scene_path_sync, switch_scene_sync,
    };
    #[cfg(all(feature = "hot-reload", any(unix, windows)))]
    pub use crate::{SceneHotReloadEvent, SceneHotReloadPlugin};
}

/// Registers a built-in with the reflection catalog and any installed native scene registry.
#[cfg(feature = "runtime")]
pub fn register_builtin_scene_component<T: nara_ecs::Component + nara_reflect::Schema>(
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

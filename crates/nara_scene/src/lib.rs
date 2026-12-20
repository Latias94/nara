//! Scene data and spatial propagation over the Bevy hierarchy.

#[cfg(all(test, feature = "runtime"))]
extern crate self as nara_scene;

#[cfg(feature = "cook")]
pub mod cook;
#[cfg(feature = "cooked")]
pub mod cooked;
/// The host instantiates model hierarchies and their primitive colliders.
/// Headless physics must yield ownership while this resource is present.
#[derive(nara_ecs::Resource)]
pub struct ModelSceneColliderAuthority;

mod pool;
mod reparent;
#[cfg(feature = "cooked")]
use nara_scene_data::prefab_identity;
pub use pool::{EntityPool, EntityPoolConfig, PoolKey, PoolStats};
pub use reparent::{ReparentError, detach_parent_in_place, set_parent_in_place};
#[cfg(feature = "runtime")]
mod runtime;
#[cfg(feature = "authoring")]
pub use nara_scene_data::authoring;
#[cfg(any(feature = "authoring", feature = "cooked"))]
pub use nara_scene_data::components;
#[cfg(feature = "schema")]
pub use nara_scene_data::render_assets;
pub use nara_scene_data::spline;
pub use spline::{Spline2d, Spline3d};
pub mod spatial {
    pub use crate::reparent::*;
    pub use nara_scene_data::spatial::*;

    use nara_ecs::{Entity, World};

    /// Writes the leaf-to-root entity path, including transformless parents.
    /// Returns false for a missing entity or a hierarchy cycle.
    pub fn hierarchy_into(world: &World, entity: Entity, path: &mut Vec<Entity>) -> bool {
        path.clear();
        let parent = |entity| world.get::<ChildOf>(entity).map(ChildOf::parent);
        let mut cursor = Some(entity);
        let mut ahead = cursor;
        while let Some(entity) = cursor {
            if world.get_entity(entity).is_err() {
                return false;
            }
            path.push(entity);
            cursor = parent(entity);
            ahead = ahead.and_then(parent).and_then(parent);
            if cursor.is_some() && cursor == ahead {
                return false;
            }
        }
        true
    }
}
pub use spatial::{
    EnvironmentFrame3d, EnvironmentHistory3d, FloatingOrigin3d, FloatingOriginSettings3d,
    SurfaceAccumulationTargets3d, WindPhase3d, WorldOriginOffset3d, WorldWind3d,
};
pub use spatial::{
    SpatialRoots3d, WorldOriginRebase, WorldOriginRebaseEvent, WorldOriginRebasePoses3d,
    WorldOriginRebaseSet,
};
#[cfg(feature = "runtime")]
mod partition;
#[cfg(feature = "runtime")]
pub use partition::{
    ChunkCoord2d, ChunkEntityPersistedState, ChunkEntityState, ChunkEntityStateSnapshot,
    ChunkLookup, ChunkStateSnapshot, PartitionChunkLedger, PartitionLedgerError,
    PartitionLedgerSnapshot, PartitionResidencyBudget, PartitionResidencyStats,
    ReconcileChunkReport, WorldPartitionBudget, WorldPartitionPlugin, WorldPartitionState,
};
pub use spatial::{
    StreamingSource3d, StreamingVolume3d, StreamingVolumeShape3d, WorldPartitionBounds3d,
    WorldPartitionCell, WorldPartitionCellSource, WorldPartitionGrid, WorldPartitionGridSource,
};

pub use nara_scene_data::{
    DespawnAfter, Easing, EntityIdentity, EntityOrderKey, MAX_SOURCE_DOCUMENT_BYTES, Name,
    SpatialDiscontinuity, Tags,
};
#[cfg(feature = "runtime")]
pub use runtime::tilemap::{ResolveTilemapAssets, TilemapAsset, install_tilemap_resolution};
#[cfg(all(feature = "hot-reload", any(unix, windows)))]
pub use runtime::{
    HotReloadInstanceDecision, HotReloadInstancePolicy, HotReloadRejection, HotReloadRestore,
    HotReloadStatePreserver, SceneHotReloadCoordinator, SceneHotReloadEvent,
    SceneHotReloadImpactPlan, SceneHotReloadPlugin,
};
#[cfg(feature = "runtime")]
pub use runtime::{
    LiveEntityAddress, PrefabAsset, PrefabAssetLoader, PrefabCommandsExt, PrefabInstantiateOptions,
    PrefabMember, PrefabOrigin, PrefabParentUnloadPolicy, PrefabReady, PrefabSpawnBuilder,
    PrefabSpawnFailed, PrefabSpawnOutcome, PrefabSpawnRequest, PrefabSpawnRequests,
    PrefabSpawnTicket, RegisterSceneComponent, SCENE_PLUGIN_ID, SceneAsset, SceneAssetError,
    SceneAssetLoader, SceneDependencyKinds, SceneEntityRef, SceneError, SceneEvent,
    SceneInstanceId, SceneInstantiateOptions, SceneLoadProgress, SceneLoadState, SceneManager,
    SceneMember, ScenePlugin, ScenePreloadId, SceneRegistry, SceneSpawnOptions, SceneSpawnOutcome,
    SceneTransition, SceneTransitionClock, SceneTransitionEvent, SceneTransitionKind,
    SceneTransitionPhase, SceneTransitionRequest, SceneUpdateSet, bridge,
    instantiate_prefab_asset_sync, instantiate_prefab_sync, instantiate_scene_asset_sync,
    instantiate_scene_sync, load_scene_path, register_optional_scene_dependencies,
    register_scene_dependency_kinds, register_scene_dependency_validator, switch_scene_asset_sync,
    switch_scene_asset_sync_with_options, switch_scene_path, switch_scene_path_sync,
    switch_scene_sync,
};
pub use spatial::{SPATIAL_PLUGIN_ID, SpatialPlugin, SpatialSet, Visibility};

/// Common scene, hierarchy, and spatial APIs for the enabled scene features.
pub mod prelude {
    #[cfg(feature = "authoring")]
    pub use crate::authoring::{SceneDocument, SceneEntity};
    #[cfg(feature = "cooked")]
    pub use crate::cooked::{CookedRegistry, CookedScene};
    pub use crate::pool::{EntityPool, EntityPoolConfig, PoolKey, PoolStats};
    pub use crate::reparent::*;
    pub use crate::spatial::{
        GlobalTransform2d, GlobalTransform3d, Spatial3dPlugin, SpatialPlugin, Transform2d,
        Transform3d,
    };
    pub use crate::{DespawnAfter, EntityIdentity, Name, SpatialDiscontinuity, Tags, Visibility};
    #[cfg(all(feature = "hot-reload", any(unix, windows)))]
    pub use crate::{
        HotReloadInstanceDecision, HotReloadInstancePolicy, HotReloadRejection, HotReloadRestore,
        HotReloadStatePreserver, SceneHotReloadCoordinator, SceneHotReloadEvent,
        SceneHotReloadImpactPlan, SceneHotReloadPlugin,
    };
    #[cfg(feature = "runtime")]
    pub use crate::{
        PartitionResidencyBudget, PartitionResidencyStats, PrefabAsset, PrefabReady,
        PrefabSpawnBuilder, PrefabSpawnFailed, PrefabSpawnRequest, PrefabSpawnRequests,
        PrefabSpawnTicket, RegisterSceneComponent, SceneAsset, SceneEntityRef, SceneError,
        SceneEvent, SceneInstanceId, SceneManager, SceneMember, ScenePlugin, WorldPartitionBudget,
        load_scene_path, switch_scene_path, switch_scene_path_sync, switch_scene_sync,
    };
}

/// Registers a built-in with the reflection catalog and any installed native scene registry.
#[cfg(feature = "runtime")]
pub fn register_builtin_scene_component<T: nara_ecs::Component + nara_reflect::Schema>(
    app: &mut nara_app::App,
) -> Result<(), Box<SceneError>> {
    use nara_reflect::RegisterSchema as _;

    runtime::register_builtin(
        app,
        &cooked::registry::ComponentRegistration::of::<T>(),
        nara_app::App::register_schema::<T>,
        nara_app::App::ensure_schema::<T>,
    )
}

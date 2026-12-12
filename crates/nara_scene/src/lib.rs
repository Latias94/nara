//! Scene data and spatial propagation over the Bevy hierarchy.

#[cfg(all(test, feature = "runtime"))]
extern crate self as nara_scene;

#[cfg(feature = "cook")]
pub mod cook;
#[cfg(feature = "cooked")]
pub mod cooked;
#[cfg(any(feature = "authoring", feature = "cooked"))]
pub use nara_content::{loc, table};
#[cfg(feature = "cooked")]
use nara_scene_data::prefab_identity;
#[cfg(feature = "runtime")]
mod runtime;
#[cfg(feature = "save")]
pub use nara_save as save;
#[cfg(feature = "authoring")]
pub mod authoring {
    #[cfg(any(unix, windows))]
    pub use nara_scene_data::authoring::read_document_digest;
    pub use nara_scene_data::authoring::{
        AUTHORING_SPATIAL_SNAPSHOT_VERSION, AuthoringSpatialSnapshot, ColliderSource,
        CompactValueError, PrefabInstance, RawRon, SceneAsset, SceneComponent, SceneComponentError,
        SceneDocument, SceneDocumentError, SceneEntity, SceneSchemaRebind, SpatialSnapshotEntity,
        SpatialUnresolvedPrefab, SpriteSource, TilemapSource, UnknownComponent,
        builtin_component_schemas, document_digest, spatial_snapshot,
    };

    pub mod prefab {
        pub use nara_scene_data::authoring::prefab::{
            DeferredPrefabOverride, ExpandedScene, MAX_EXPANDED_ENTITIES, MAX_PREFAB_DEPTH,
            PrefabDocumentError, PrefabError, PrefabOverrideError, PrefabOverridePath,
            PrefabProvenance, decode_override_value, encode_override_value, expand_prefabs,
            expand_prefabs_for_editor,
        };
    }
}
#[cfg(any(feature = "authoring", feature = "cooked"))]
pub use components::{
    Spline2d, Spline3d, SplineCurve2d, SplineCurve3d, SplineKind, SplineKnot2d, SplineKnot3d,
};
#[cfg(any(feature = "authoring", feature = "cooked"))]
pub use nara_scene_data::components;
mod origin;
pub mod spatial {
    pub use crate::origin::{SPATIAL_3D_PLUGIN_ID, Spatial3dPlugin};
    pub use nara_scene_data::spatial::*;
}
pub use origin::{
    SpatialRoots3d, WorldOriginRebase, WorldOriginRebaseEvent, WorldOriginRebasePoses3d,
    WorldOriginRebaseSet,
};
pub use spatial::{FloatingOrigin3d, FloatingOriginSettings3d, WorldOriginOffset3d};
#[cfg(feature = "runtime")]
mod partition;
#[cfg(feature = "runtime")]
pub use partition::{WorldPartitionPlugin, WorldPartitionState};
pub use spatial::{
    StreamingSource3d, StreamingVolume3d, StreamingVolumeShape3d, WorldPartitionBounds3d,
    WorldPartitionCell, WorldPartitionCellSource, WorldPartitionGrid, WorldPartitionGridSource,
};

pub use nara_scene_data::{DespawnAfter, Easing, Tags};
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
    instantiate_scene_asset_sync, instantiate_scene_sync, load_scene_path,
    register_scene_dependency_validator, switch_scene_asset_sync,
    switch_scene_asset_sync_with_options, switch_scene_path, switch_scene_path_sync,
    switch_scene_sync,
};
#[cfg(all(feature = "hot-reload", any(unix, windows)))]
pub use runtime::{SceneHotReloadEvent, SceneHotReloadPlugin};
#[cfg(feature = "runtime")]
pub use runtime::{SchemaPropertyError, SchemaPropertyOps, SchemaPropertyValues};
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
    pub use crate::{DespawnAfter, Name, Tags, Visibility};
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

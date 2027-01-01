#![forbid(unsafe_code)]

//! Cooked walkable surfaces, any-angle paths, and fixed-step crowd steering.
//!
//! Enable `2d` for XY navigation or `3d` for XYZ navigation and streamed tiles.
//! Install `Nav2dPlugin` or `Nav3dPlugin` to load cooked products and run fixed-step steering.
//! Use `nara_nav_bake` to generate navigation meshes and supply a tiled bake source.

#![cfg(any(feature = "2d", feature = "3d"))]

mod asset;
#[cfg(all(feature = "3d", feature = "debug-draw"))]
pub mod debug_draw;
mod filter;
mod gate;
#[cfg(feature = "2d")]
mod grid2d;
mod metrics;
pub use metrics::NavStepMetrics;
#[cfg(feature = "3d")]
pub type NavStepMetrics3d = NavStepMetrics<3>;
#[cfg(feature = "2d")]
pub type NavStepMetrics2d = NavStepMetrics<2>;
mod orca;
#[cfg(feature = "2d")]
pub use orca::{GridCrowd2d, grid_wall_to_avoid};
#[cfg(feature = "3d")]
mod origin;
#[cfg(feature = "2d")]
mod origin2d;
#[cfg(feature = "scene-runtime")]
mod partition_bridge;
#[cfg(feature = "3d")]
mod query;
#[cfg(feature = "3d")]
pub use query::GangplankSettings;
#[cfg(feature = "2d")]
mod query2d;
#[cfg(feature = "2d")]
pub fn orient_2d(a: glam::DVec2, b: glam::DVec2, c: glam::DVec2) -> f64 {
    hodox::math::orient_2d([a, b, c].map(|v| v.to_array()))
}

#[cfg(feature = "rollback")]
pub mod portable;
mod pose;
mod repath;
#[cfg(feature = "rollback")]
pub mod rollback;
pub use hodox;
pub use hodox_avoid;
#[cfg(feature = "2d")]
pub use hodox_cook;
#[cfg(feature = "2d")]
pub use hodox_grid;
mod runtime;
pub use hodox::{SurfaceMotionMode, SurfaceMotionOutcome};
pub use runtime::{
    NavObstacleIsland, NavPublication,
    local::{NavSurfaceMotion, NavWallDistance},
};

mod traversal;
pub use traversal::{
    ActiveOffMeshLink, NavLinkAnchor, NavTraversalKind, NavTraversalRequest, OffMeshLinkSnapshot,
};
#[cfg(feature = "3d")]
mod steering;
#[cfg(feature = "2d")]
mod steering2d;
#[cfg(feature = "3d")]
mod tiled;

#[cfg(feature = "3d")]
pub use asset::NavMesh3dAsset;
pub use asset::{
    MAX_COORDINATE as MAX_NAV_MESH_COORDINATE, MAX_ROWS as MAX_NAV_MESH_ROWS, NavMeshError,
    SURFACE_GRID as NAV_SURFACE_GRID,
    binding::{NavBinding, NavBindingTarget},
};
#[cfg(feature = "2d")]
pub use asset::{NavMesh2dAsset, OffMeshLink2d};
#[cfg(feature = "3d")]
pub use filter::OffMeshLink3d;
pub use filter::{
    AREA_COUNT as NAV_AREA_COUNT, DEFAULT_AREA_COSTS, NavAreaId, NavAreaMask, NavQueryError,
    NavQueryFilter, NavReachability, OffMeshLinkId, OffMeshLinkPolicy,
    valid_cost as is_valid_nav_cost,
};
pub use gate::{OffMeshLinkController3d, OffMeshLinkGateTransition};
#[cfg(feature = "2d")]
pub use grid2d::{
    FlowField2d, FovOptions, GlobalGridCell, GridCell, GridFlowField, GridNav2d, GridNavError,
    GridPath2d, GridPathOptions, GridScratch, GridSnapshot2d, NavChunkCoord2d,
    PartitionedGridNav2d, PartitionedGridNavError, PartitionedGridPath2d,
    PartitionedGridSnapshot2d, RadiusMetric, TileGridProjectionExt, cell_to_hex_axial,
    hex_axial_to_cell,
};
#[cfg(feature = "3d")]
pub use query::{
    ConnectivityEdit3d, LinkDeclaration as OffMeshLinkDeclaration3d, NavMesh3dQuery, NavPath3d,
    NavPath3dResult, NavPathLink3d, NavRaycastHit3d, NavRaycastOutcome3d,
};
#[cfg(feature = "2d")]
pub use query2d::{
    NavMesh2dQuery, NavPath2d, NavPath2dResult, NavPathLink2d, NavRaycastHit2d, NavRaycastOutcome2d,
};
#[cfg(feature = "3d")]
pub use steering::{
    ActiveOffMeshLink3d, Nav3dUpdateSet, NavAgent3d, NavObstacle3d, NavSteeringState3d,
};
#[cfg(feature = "2d")]
pub use steering2d::{
    ActiveOffMeshLink2d, Nav2dUpdateSet, NavAgent2d, NavObstacle2d, NavObstacleShape2d,
    NavPolygon2d, NavSteeringState2d,
};
#[cfg(feature = "3d")]
pub use tiled::{
    DirtyNavTiles, NavMeshTile3d, NavObstacleShape3d, NavTileBakeError, NavTileBakeFocus,
    NavTileBakeRequest, NavTileBakeTicket, NavTileBaker, NavTileBounds, NavTileClipVertex,
    NavTileConfig, NavTileCoord, NavTileError, NavTileObstacle, NavTilePortalEdge,
    NavTileReplacement3d, NavTileRevision, TiledNavMesh3d, TiledNavMesh3dPlugin,
    TiledNavMeshBakeSettings, TiledNavMeshStats, TiledNavRaycastHit, TiledNavRaycastOutcome,
};

#[cfg(all(feature = "2d", feature = "scene-runtime"))]
pub use partition_bridge::{
    Nav2dChunkBuilder, Nav2dRegionMapper, PartitionNav2dBridgePlugin, PartitionNav2dBridgeState,
    PartitionNav2dProvider,
};
#[cfg(all(feature = "3d", feature = "scene-runtime"))]
pub use partition_bridge::{
    Nav3dTileBuilder, PartitionNav3dBridgePlugin, PartitionNav3dBridgeState, PartitionNav3dProvider,
};

/// Path queries, steering, and plugins for the selected navigation dimensions.
pub mod prelude {
    #[cfg(feature = "2d")]
    pub use crate::grid2d::{
        FlowField2d, FovOptions, GlobalGridCell, GridCell, GridFlowField, GridNav2d, GridNavError,
        GridPath2d, GridPathOptions, GridScratch, GridSnapshot2d, NavChunkCoord2d,
        PartitionedGridNav2d, PartitionedGridNavError, PartitionedGridPath2d,
        PartitionedGridSnapshot2d, RadiusMetric, TileGridProjectionExt, cell_to_hex_axial,
        hex_axial_to_cell,
    };
    #[cfg(all(feature = "2d", feature = "scene-runtime"))]
    pub use crate::partition_bridge::{
        PartitionNav2dBridgePlugin, PartitionNav2dBridgeState, PartitionNav2dProvider,
    };
    #[cfg(all(feature = "3d", feature = "scene-runtime"))]
    pub use crate::partition_bridge::{
        PartitionNav3dBridgePlugin, PartitionNav3dBridgeState, PartitionNav3dProvider,
    };
    #[cfg(feature = "2d")]
    pub use crate::{
        ActiveOffMeshLink2d, GridCrowd2d, Nav2dPlugin, Nav2dUpdateSet, NavAgent2d, NavMesh2dAsset,
        NavMesh2dQuery, NavObstacle2d, NavObstacleShape2d, NavPath2d, NavPath2dResult,
        NavPathLink2d, NavPolygon2d, NavRaycastHit2d, NavRaycastOutcome2d, NavStepMetrics2d,
        OffMeshLink2d, grid_wall_to_avoid,
    };
    #[cfg(feature = "3d")]
    pub use crate::{
        ActiveOffMeshLink3d, DirtyNavTiles, Nav3dPlugin, Nav3dUpdateSet, NavAgent3d,
        NavMesh3dAsset, NavMesh3dQuery, NavMeshTile3d, NavObstacle3d, NavObstacleShape3d,
        NavPath3d, NavPath3dResult, NavPathLink3d, NavRaycastHit3d, NavRaycastOutcome3d,
        NavStepMetrics3d, NavTileBaker, NavTileConfig, NavTileCoord, OffMeshLink3d, TiledNavMesh3d,
        TiledNavMesh3dPlugin, TiledNavMeshBakeSettings,
    };
    pub use crate::{
        MotionMode, NavAreaId, NavAreaMask, NavLinkAnchor, NavMeshError, NavObstacleIsland,
        NavPathStatus, NavQueryError, NavQueryFilter, NavReachability, NavRepathConfig,
        NavSurfaceMotion, NavTraversalKind, NavTraversalRequest, NavWallDistance,
        OffMeshLinkController3d, OffMeshLinkGateTransition, OffMeshLinkId, OffMeshLinkPolicy,
        OffMeshLinkSnapshot, SurfaceMotionMode, SurfaceMotionOutcome,
    };
}

pub use repath::NavRepathConfig;
use repath::RepathBudget;

use nara_app::{
    App, CoreStage, FixedSimSet, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId,
};
use nara_app::{FrameIntent, FrameIntentSet};
use nara_asset::{AssetAppExt, AssetLoadContext, AssetLoadSet, AssetLoader, NpakEntryKind};
use nara_ecs::IntoScheduleConfigs;
#[cfg(feature = "3d")]
use nara_ecs::SystemSet;
use nara_ecs::bevy_ecs::system::{ParamBuilder, ParamSetBuilder, SystemParamBuilder};
use nara_scene::spatial::{OriginRebaseHandlerSet, SpatialConsumerSet, SpatialFixedSet};

#[cfg(feature = "3d")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, SystemSet)]
struct SolveNavigation;

#[cfg(feature = "3d")]
/// Installs fixed-step navigation. Install AssetPlugin first for live cooked asset loading.
/// Networked worlds can install the query directly without any asynchronous asset I/O.
#[derive(Clone, Copy, Debug, Default)]
pub struct Nav3dPlugin;

#[cfg(feature = "3d")]
impl Plugin for Nav3dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(PluginId::new("nara.nav.3d"), PluginCategory::Runtime)
                .with_rollback_compatibility(nara_app::RollbackCompatibility::Checkpointable);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.register_required_components::<NavObstacle3d, nara_scene::spatial::Transform>(
            Nav3dPlugin::declaration().id,
        )?;
        app.init_resource::<NavMesh3dQuery>()?;
        if app.has_plugin(nara_asset::ASSET_PLUGIN_ID) {
            app.register_asset_loader(NavMesh3dLoader)?
                .add_systems(
                    CoreStage::TaskUpdate,
                    query::refresh_bound_mesh
                        .after(origin::sync_navigation)
                        .in_set(AssetLoadSet::Refresh),
                )?
                .add_systems(
                    CoreStage::FixedUpdate,
                    query::refresh_bound_mesh
                        .after(origin::sync_navigation)
                        .before(SolveNavigation)
                        .in_set(Nav3dUpdateSet),
                )?;
        }
        if !app.has_plugin(TiledNavMesh3dPlugin::declaration().id) {
            install_steering(app)?;
        }
        Ok(())
    }
}

#[cfg(feature = "3d")]
#[derive(nara_ecs::Resource)]
#[require(nara_app::FixedCheckpointRequirement("NavSteeringState3d"))]
struct Nav3dRollbackGuard;

#[cfg(feature = "3d")]
fn install_steering(app: &mut App) -> Result<(), PluginError> {
    use nara_scene::WorldOriginRebase;
    let rebase_navigation = origin::rebase_navigation;
    #[cfg(feature = "2d")]
    let rebase_navigation = rebase_navigation.after(origin2d::rebase_navigation);
    // Both intent collection and presentation synchronize the planar origin before
    // the exclusive 3D hierarchy pass, independently of plugin installation order.
    let sync_navigation = || {
        let sync = origin::sync_navigation;
        #[cfg(feature = "2d")]
        let sync = sync.after(origin2d::sync_navigation);
        sync
    };
    let steering = (
        ParamBuilder,
        ParamBuilder,
        ParamBuilder,
        ParamSetBuilder((pose::pose_query_builder(), ParamBuilder)),
        ParamBuilder,
        ParamBuilder,
        ParamBuilder,
    )
        .build_system(steering::update);
    app.init_resource::<NavRepathConfig>()?
        .init_resource::<repath::RepathLatch>()?
        .init_resource::<NavStepMetrics3d>()?
        .init_resource::<NavSteeringState3d>()?
        .insert_resource(Nav3dRollbackGuard)?
        .init_resource::<origin::ObstacleOrigins>()?
        .add_systems(
            WorldOriginRebase,
            (rebase_navigation, origin::rebase_obstacle_origins)
                .chain()
                .in_set(OriginRebaseHandlerSet::Navigation),
        )?
        .configure_sets(
            CoreStage::FixedUpdate,
            Nav3dUpdateSet
                .in_set(FixedSimSet::NavPlan)
                .in_set(SpatialFixedSet::Nav3d)
                .after(SpatialFixedSet::Nav2d),
        )?
        .add_systems(
            CoreStage::TaskUpdate,
            // Resolve the live hierarchy exclusively before resident bindings refresh.
            origin::sync_navigation
                .after(AssetLoadSet::Publish)
                .before(AssetLoadSet::Refresh),
        )?
        .add_systems(
            FrameIntent,
            sync_navigation().after(FrameIntentSet::Collect),
        )?
        .add_systems(
            CoreStage::PostUpdate,
            sync_navigation().in_set(SpatialConsumerSet::SyncNavigation),
        )?
        .add_systems(
            CoreStage::FixedUpdate,
            (origin::sync_navigation, steering.in_set(SolveNavigation))
                .chain()
                .in_set(Nav3dUpdateSet),
        )?;
    Ok(())
}

#[cfg(feature = "3d")]
struct NavMesh3dLoader;

#[cfg(feature = "3d")]
impl AssetLoader for NavMesh3dLoader {
    type Asset = NavMesh3dAsset;
    type Error = NavMeshError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::NavMesh3d)
    }

    fn load(&self, bytes: &[u8], _: &mut AssetLoadContext<'_>) -> Result<Self::Asset, Self::Error> {
        NavMesh3dAsset::from_cooked(bytes)
    }

    fn equivalent_on_reload(&self, previous: &Self::Asset, candidate: &Self::Asset) -> bool {
        previous == candidate
    }
}

#[cfg(feature = "2d")]
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, nara_ecs::SystemSet)]
struct SolveNavigation2d;

#[cfg(feature = "2d")]
#[derive(nara_ecs::Resource)]
#[require(nara_app::FixedCheckpointRequirement("NavSteeringState2d"))]
struct Nav2dRollbackGuard;

#[cfg(feature = "2d")]
/// Installs fixed-step XY steering. Install AssetPlugin first for live cooked asset loading.
/// Networked worlds can install the query directly without any asynchronous asset I/O.
#[derive(Clone, Copy, Debug, Default)]
pub struct Nav2dPlugin;

#[cfg(feature = "2d")]
impl Plugin for Nav2dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(PluginId::new("nara.nav.2d"), PluginCategory::Runtime)
                .with_rollback_compatibility(nara_app::RollbackCompatibility::Checkpointable);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        if app.has_plugin(nara_asset::ASSET_PLUGIN_ID) {
            app.register_asset_loader(NavMesh2dLoader)?
                .add_systems(
                    CoreStage::TaskUpdate,
                    query2d::refresh_bound_mesh
                        .after(origin2d::sync_navigation)
                        .in_set(AssetLoadSet::Refresh),
                )?
                .add_systems(
                    CoreStage::FixedUpdate,
                    query2d::refresh_bound_mesh
                        .after(origin2d::sync_navigation)
                        .before(SolveNavigation2d)
                        .in_set(Nav2dUpdateSet),
                )?;
        }
        app.add_systems(
            CoreStage::TaskUpdate,
            grid2d::sync_tilemap_grids
                .after(AssetLoadSet::Refresh)
                .after(nara_scene::spatial::SpatialTaskSet::Tilemaps)
                .before(nara_scene::spatial::SpatialTaskSet::Cameras),
        )?
        .add_systems(
            CoreStage::FixedUpdate,
            grid2d::sync_tilemap_grids
                .in_set(Nav2dUpdateSet)
                .before(SolveNavigation2d),
        )?;
        let steering = (
            ParamBuilder,
            ParamBuilder,
            ParamSetBuilder((pose::pose_query_builder(), ParamBuilder)),
            ParamBuilder,
            ParamBuilder,
            ParamBuilder,
            ParamBuilder,
        )
            .build_system(steering2d::update);
        app.init_resource::<NavMesh2dQuery>()?
            .add_systems(
                CoreStage::TaskUpdate,
                origin2d::sync_navigation.in_set(AssetLoadSet::Refresh),
            )?
            .add_systems(
                FrameIntent,
                origin2d::sync_navigation.after(FrameIntentSet::Collect),
            )?
            .init_resource::<NavRepathConfig>()?
            .init_resource::<repath::RepathLatch>()?
            .init_resource::<NavStepMetrics2d>()?
            .init_resource::<NavSteeringState2d>()?
            .insert_resource(Nav2dRollbackGuard)?
            .add_systems(
                nara_scene::WorldOriginRebase,
                origin2d::rebase_navigation.in_set(OriginRebaseHandlerSet::Navigation),
            )?
            .add_systems(
                CoreStage::PostUpdate,
                origin2d::sync_navigation.in_set(SpatialConsumerSet::SyncNavigation),
            )?
            .configure_sets(
                CoreStage::FixedUpdate,
                Nav2dUpdateSet
                    .in_set(FixedSimSet::NavPlan)
                    .in_set(SpatialFixedSet::Nav2d)
                    .before(SpatialFixedSet::Nav3d),
            )?
            .add_systems(
                CoreStage::FixedUpdate,
                (
                    origin2d::sync_navigation,
                    steering.in_set(SolveNavigation2d),
                )
                    .chain()
                    .in_set(Nav2dUpdateSet),
            )?;
        Ok(())
    }
}

#[cfg(feature = "2d")]
struct NavMesh2dLoader;

#[cfg(feature = "2d")]
impl AssetLoader for NavMesh2dLoader {
    type Asset = NavMesh2dAsset;
    type Error = NavMeshError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::NavMesh2d)
    }

    fn load(&self, bytes: &[u8], _: &mut AssetLoadContext<'_>) -> Result<Self::Asset, Self::Error> {
        NavMesh2dAsset::from_cooked(bytes)
    }

    fn equivalent_on_reload(&self, previous: &Self::Asset, candidate: &Self::Asset) -> bool {
        previous == candidate
    }
}

/// Chooses how an agent's path becomes movement.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MotionMode {
    /// The caller advances a supplied path using the agent's waypoint cursor.
    Manual,
    /// Fixed-step steering publishes a velocity for an external controller.
    #[default]
    Velocity,
    /// Fixed-step steering applies the solved motion to the entity's transform.
    Transform,
}

/// Lifecycle of an agent's current destination or supplied route.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum NavPathStatus {
    #[default]
    Idle,
    /// A search is pending and no usable route remains. Optional searches keep following
    /// the current route until a replacement is available.
    Pending,
    /// The current position cannot yet be projected onto the active surface.
    WaitingForSurface,
    Following,
    /// The route leads to a fallback point. This status persists at its endpoint.
    Partial,
    Arrived,
    Unreachable,
    /// A previously planned route can no longer be traversed.
    Invalidated,
}

pub(crate) fn velocity_step(current: f64, requested: f64, change: f64, limit: f64) -> f64 {
    if change == 0.0 {
        requested
    } else {
        (current + (requested - current).clamp(-change, change)).min(limit)
    }
}

pub(crate) fn nonnegative(value: f32) -> f64 {
    if value.is_finite() && value > 0.0 {
        f64::from(value)
    } else {
        0.0
    }
}

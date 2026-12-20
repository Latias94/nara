//! Cooked walkable surfaces, any-angle paths, and fixed-step crowd steering.
//!
//! Enable `2d` for XY navigation or `3d` for XYZ navigation and streamed tiles.
//! `bake-2d` adds contour and tile-grid baking. `bake-3d` adds Recast baking and
//! dynamic tile carving. Install `Nav2dPlugin` or `Nav3dPlugin` to load cooked products
//! and run fixed-step steering.

#![cfg(any(feature = "2d", feature = "3d"))]

mod asset;
#[cfg(any(feature = "bake-2d", feature = "bake-3d"))]
pub mod bake;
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
#[cfg(feature = "3d")]
mod origin;
#[cfg(feature = "3d")]
mod query;
#[cfg(feature = "2d")]
mod query2d;
mod repath;
#[cfg(feature = "rollback")]
pub mod rollback;
mod search;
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
#[cfg(feature = "2d")]
pub use asset::{NavMesh2dAsset, OffMeshLink2d};
pub use asset::{
    NavMeshError,
    binding::{NavBinding, NavBindingTarget},
};
#[cfg(feature = "bake-3d")]
pub use bake::RerecastTileBaker;
#[cfg(feature = "3d")]
pub use filter::OffMeshLink3d;
pub use filter::{
    NavAreaId, NavAreaMask, NavQueryError, NavQueryFilter, NavReachability, OffMeshLinkId,
    OffMeshLinkPolicy,
};
pub use gate::{OffMeshLinkController3d, OffMeshLinkGateTransition};
#[cfg(feature = "2d")]
pub use grid2d::{
    FlowField2d, GlobalGridCell, GridCell, GridNav2d, GridNavError, GridPath2d, GridPathOptions,
    NavChunkCoord2d, PartitionedGridNav2d, PartitionedGridNavError, PartitionedGridPath2d,
};
#[cfg(feature = "3d")]
pub use query::{
    NavMesh3dQuery, NavPath3d, NavPath3dResult, NavPathLink3d, NavRaycastHit3d, NavRaycastOutcome3d,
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
    NavTileBakeRequest, NavTileBakeTicket, NavTileBaker, NavTileBounds, NavTileConfig,
    NavTileCoord, NavTileError, NavTileObstacle, NavTilePortalEdge, NavTileRevision,
    TiledNavMesh3d, TiledNavMesh3dPlugin, TiledNavMeshBakeSettings, TiledNavMeshStats,
    TiledNavRaycastHit, TiledNavRaycastOutcome,
};

/// Path queries, steering, and plugins for the selected navigation dimensions.
pub mod prelude {
    #[cfg(feature = "bake-2d")]
    pub use crate::bake::{
        NavAreaPolygon2d, NavBake2dError, NavBake2dInput, NavBake2dSettings, bake_nav_mesh_2d,
    };
    #[cfg(feature = "2d")]
    pub use crate::grid2d::{
        FlowField2d, GlobalGridCell, GridCell, GridNav2d, GridNavError, GridPath2d,
        GridPathOptions, NavChunkCoord2d, PartitionedGridNav2d, PartitionedGridNavError,
        PartitionedGridPath2d,
    };
    #[cfg(feature = "2d")]
    pub use crate::{
        ActiveOffMeshLink2d, Nav2dPlugin, Nav2dUpdateSet, NavAgent2d, NavMesh2dAsset,
        NavMesh2dQuery, NavObstacle2d, NavObstacleShape2d, NavPath2d, NavPath2dResult,
        NavPathLink2d, NavPolygon2d, NavRaycastHit2d, NavRaycastOutcome2d, NavStepMetrics2d,
        OffMeshLink2d,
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
        MotionMode, NavAreaId, NavAreaMask, NavLinkAnchor, NavMeshError, NavPathStatus,
        NavQueryError, NavQueryFilter, NavReachability, NavRepathConfig, NavTraversalKind,
        NavTraversalRequest, OffMeshLinkController3d, OffMeshLinkGateTransition, OffMeshLinkId,
        OffMeshLinkPolicy, OffMeshLinkSnapshot,
    };
    #[cfg(feature = "bake-3d")]
    pub use crate::{
        RerecastTileBaker,
        bake::{NavBake3dGeometry, NavBake3dSettings, NavBakeError, NavBakeRegion},
    };
}

pub use repath::NavRepathConfig;
use repath::RepathBudget;

use nara_app::{
    App, CoreStage, FixedSimSet, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId,
};
#[cfg(feature = "3d")]
use nara_app::{FrameIntent, FrameIntentSet};
use nara_asset::{AssetAppExt, AssetLoadContext, AssetLoadSet, AssetLoader, NpakEntryKind};
use nara_ecs::IntoScheduleConfigs;
#[cfg(feature = "3d")]
use nara_ecs::{
    SystemSet,
    bevy_ecs::system::{ParamBuilder, ParamSetBuilder, SystemParamBuilder},
};

#[cfg(feature = "3d")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, SystemSet)]
struct SolveNavigation;

#[cfg(feature = "3d")]
/// Registers the cooked asset loader, an initially empty query, and fixed-step navigation.
#[derive(Clone, Copy, Debug, Default)]
pub struct Nav3dPlugin;

#[cfg(feature = "3d")]
impl Plugin for Nav3dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(PluginId::new("nara.nav.3d"), PluginCategory::Runtime)
                .with_rollback_compatibility(nara_app::RollbackCompatibility::Checkpointable)
                .requires_plugins(&[nara_asset::ASSET_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.register_required_components::<NavObstacle3d, nara_scene::spatial::Transform3d>(
            Nav3dPlugin::declaration().id,
        )?;
        app.register_asset_loader(NavMesh3dLoader)?
            .init_resource::<NavMesh3dQuery>()?
            .add_systems(
                CoreStage::TaskUpdate,
                query::refresh_bound_mesh.after(origin::sync_navigation),
            )?
            .add_systems(
                CoreStage::FixedUpdate,
                query::refresh_bound_mesh
                    .after(origin::sync_navigation)
                    .before(SolveNavigation)
                    .in_set(Nav3dUpdateSet),
            )?;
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
    use nara_scene::{WorldOriginRebase, WorldOriginRebaseSet};
    let steering = (
        ParamBuilder,
        ParamBuilder,
        ParamBuilder,
        ParamSetBuilder((steering::pose::pose_query_builder(), ParamBuilder)),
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
            (origin::rebase_navigation, origin::rebase_obstacle_origins)
                .in_set(WorldOriginRebaseSet),
        )?
        .configure_sets(
            CoreStage::FixedUpdate,
            Nav3dUpdateSet.in_set(FixedSimSet::NavPlan),
        )?
        .add_systems(
            CoreStage::TaskUpdate,
            origin::sync_navigation.after(AssetLoadSet::Publish),
        )?
        .add_systems(
            FrameIntent,
            origin::sync_navigation.after(FrameIntentSet::Collect),
        )?
        .add_systems(
            CoreStage::PostUpdate,
            origin::sync_navigation.after(WorldOriginRebaseSet),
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
#[derive(nara_ecs::Resource)]
#[require(nara_app::FixedCheckpointRequirement("NavSteeringState2d"))]
struct Nav2dRollbackGuard;

#[cfg(feature = "2d")]
/// Installs typed cooked XY loading and fixed-step steering.
#[derive(Clone, Copy, Debug, Default)]
pub struct Nav2dPlugin;

#[cfg(feature = "2d")]
impl Plugin for Nav2dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(PluginId::new("nara.nav.2d"), PluginCategory::Runtime)
                .with_rollback_compatibility(nara_app::RollbackCompatibility::Checkpointable)
                .requires_plugins(&[nara_asset::ASSET_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.register_asset_loader(NavMesh2dLoader)?
            .init_resource::<NavMesh2dQuery>()?
            .init_resource::<NavRepathConfig>()?
            .init_resource::<repath::RepathLatch>()?
            .init_resource::<NavStepMetrics2d>()?
            .init_resource::<NavSteeringState2d>()?
            .insert_resource(Nav2dRollbackGuard)?
            .configure_sets(
                CoreStage::FixedUpdate,
                Nav2dUpdateSet.in_set(FixedSimSet::NavPlan),
            )?
            .add_systems(
                CoreStage::TaskUpdate,
                query2d::refresh_bound_mesh.after(AssetLoadSet::Publish),
            )?
            .add_systems(
                CoreStage::FixedUpdate,
                (query2d::refresh_bound_mesh, steering2d::update)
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

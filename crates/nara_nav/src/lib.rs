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
mod filter;
mod orca;
#[cfg(feature = "3d")]
mod origin;
#[cfg(feature = "3d")]
mod query;
#[cfg(feature = "2d")]
mod query2d;
mod search;
#[cfg(feature = "3d")]
mod steering;
#[cfg(feature = "2d")]
mod steering2d;
#[cfg(feature = "3d")]
mod tiled;

#[cfg(feature = "3d")]
pub use asset::NavMeshAsset;
pub use asset::NavMeshError;
#[cfg(feature = "2d")]
pub use asset::{NavMesh2dAsset, OffMeshLink2d};
#[cfg(feature = "bake-3d")]
pub use bake::RerecastTileBaker;
#[cfg(feature = "3d")]
pub use filter::OffMeshLink3d;
pub use filter::{
    NavAreaId, NavAreaMask, NavQueryError, NavQueryFilter, NavReachability, OffMeshLinkId,
};
#[cfg(feature = "3d")]
pub use query::{
    NavMeshQuery, NavPath3d, NavPathLink, NavPathResult, NavRaycastHit, NavRaycastOutcome,
};
#[cfg(feature = "2d")]
pub use query2d::{
    NavMesh2dQuery, NavPath2d, NavPath2dResult, NavPathLink2d, NavRaycastHit2d, NavRaycastOutcome2d,
};
#[cfg(feature = "3d")]
pub use steering::{NavAgent3d, NavObstacle3d, NavUpdateSet};
#[cfg(feature = "2d")]
pub use steering2d::{Nav2dUpdateSet, NavAgent2d, NavObstacle2d};
#[cfg(feature = "3d")]
pub use tiled::{
    DirtyNavTiles, NavMeshTile3d, NavObstacleShape3d, NavTileBakeError, NavTileBakeFocus,
    NavTileBakeRequest, NavTileBaker, NavTileBounds, NavTileConfig, NavTileCoord, NavTileError,
    NavTileObstacle, NavTilePortalEdge, NavTileRevision, TiledNavMesh3d, TiledNavMesh3dPlugin,
    TiledNavMeshBakeSettings, TiledNavMeshStats, TiledNavRaycastHit, TiledNavRaycastOutcome,
};

/// Path queries, steering, and plugins for the selected navigation dimensions.
pub mod prelude {
    #[cfg(feature = "bake-2d")]
    pub use crate::bake::{
        NavAreaPolygon2d, NavBake2dError, NavBake2dInput, NavBake2dSettings, bake_nav_mesh_2d,
    };
    #[cfg(feature = "3d")]
    pub use crate::{
        DirtyNavTiles, Nav3dPlugin, NavAgent3d, NavMeshAsset, NavMeshQuery, NavMeshTile3d,
        NavObstacle3d, NavObstacleShape3d, NavPath3d, NavPathLink, NavPathResult, NavRaycastHit,
        NavRaycastOutcome, NavTileBaker, NavTileConfig, NavTileCoord, NavUpdateSet, OffMeshLink3d,
        TiledNavMesh3d, TiledNavMesh3dPlugin, TiledNavMeshBakeSettings,
    };
    #[cfg(feature = "2d")]
    pub use crate::{
        Nav2dPlugin, Nav2dUpdateSet, NavAgent2d, NavMesh2dAsset, NavMesh2dQuery, NavObstacle2d,
        NavPath2d, NavPath2dResult, NavPathLink2d, NavRaycastHit2d, NavRaycastOutcome2d,
        OffMeshLink2d,
    };
    pub use crate::{
        NavAreaId, NavAreaMask, NavMeshError, NavQueryError, NavQueryFilter, NavReachability,
        OffMeshLinkId,
    };
    #[cfg(feature = "bake-3d")]
    pub use crate::{
        RerecastTileBaker,
        bake::{NavBakeGeometry, NavBakeSettings},
    };
}

use nara_app::{
    App, CoreStage, FixedUpdateSet, Plugin, PluginCategory, PluginDeclaration, PluginError,
    PluginId,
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
                .requires_plugins(&[nara_asset::ASSET_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.register_required_components::<NavObstacle3d, nara_scene::spatial::Transform3d>(
            Nav3dPlugin::declaration().id,
        )?;
        app.register_asset_loader(NavMeshLoader)?
            .init_resource::<NavMeshQuery>()?
            .add_systems(
                CoreStage::TaskUpdate,
                query::refresh_bound_mesh.after(origin::sync_navigation),
            )?
            .add_systems(
                CoreStage::FixedUpdate,
                query::refresh_bound_mesh
                    .after(origin::sync_navigation)
                    .before(SolveNavigation)
                    .in_set(NavUpdateSet),
            )?;
        if !app.has_plugin(TiledNavMesh3dPlugin::declaration().id) {
            install_steering(app)?;
        }
        Ok(())
    }
}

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
    app.init_resource::<steering::SteeringScratch>()?
        .init_resource::<origin::ObstacleOrigins>()?
        .add_systems(
            WorldOriginRebase,
            (origin::rebase_navigation, origin::rebase_obstacle_origins)
                .in_set(WorldOriginRebaseSet),
        )?
        .configure_sets(
            CoreStage::FixedUpdate,
            NavUpdateSet.in_set(FixedUpdateSet::Simulate),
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
                .in_set(NavUpdateSet),
        )?;
    Ok(())
}

#[cfg(feature = "3d")]
struct NavMeshLoader;

#[cfg(feature = "3d")]
impl AssetLoader for NavMeshLoader {
    type Asset = NavMeshAsset;
    type Error = NavMeshError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::NavMesh3d)
    }

    fn load(&self, bytes: &[u8], _: &mut AssetLoadContext<'_>) -> Result<Self::Asset, Self::Error> {
        NavMeshAsset::from_cooked(bytes)
    }

    fn equivalent_on_reload(&self, previous: &Self::Asset, candidate: &Self::Asset) -> bool {
        previous == candidate
    }
}

#[cfg(feature = "2d")]
/// Installs typed cooked XY loading and fixed-step steering.
#[derive(Clone, Copy, Debug, Default)]
pub struct Nav2dPlugin;

#[cfg(feature = "2d")]
impl Plugin for Nav2dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(PluginId::new("nara.nav.2d"), PluginCategory::Runtime)
                .requires_plugins(&[nara_asset::ASSET_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.register_asset_loader(NavMesh2dLoader)?
            .init_resource::<NavMesh2dQuery>()?
            .configure_sets(
                CoreStage::FixedUpdate,
                Nav2dUpdateSet.in_set(FixedUpdateSet::Simulate),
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

pub(crate) fn nonnegative(value: f32) -> f64 {
    if value.is_finite() && value > 0.0 {
        f64::from(value)
    } else {
        0.0
    }
}

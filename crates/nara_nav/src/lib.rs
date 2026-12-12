//! Cooked walkable surfaces, any-angle paths, and fixed-step crowd steering.
//!
//! For XY games, install [`Nav2dPlugin`] and use a [`NavMesh2dQuery`] to find paths for
//! [`NavAgent2d`]. With `nav-bake`, `bake_nav_mesh_2d` builds the
//! mesh from code-first obstacles, tile grids, or authored contours.
//!
//! For 3D games, install [`Nav3dPlugin`] and insert a [`NavMeshQuery`] built from a cooked
//! mesh. Bind a resident product with [`NavMeshQuery::refresh_from_assets`] to follow reloads.
//! Use [`NavAgent3d::autonomous`] to drive a transform, or advance a path manually with
//! [`NavAgent3d::set_path`] and [`NavAgent3d::advance`]. [`TiledNavMesh3dPlugin`] adds streamed
//! tile updates and dynamic carving, with live [`TiledNavMeshBakeSettings`].

mod asset;
#[cfg(feature = "nav-bake")]
pub mod bake;
mod origin;
mod query;
mod query2d;
mod steering;
mod steering2d;
mod tiled;

pub use asset::{
    NavMesh2dAsset, NavMeshAsset, NavMeshDimension, NavMeshError, OffMeshLink2d,
    validate_cooked_nav_mesh,
};
#[cfg(feature = "nav-bake")]
pub use bake::RerecastTileBaker;
pub use query::{
    NavAreaId, NavAreaMask, NavMeshQuery, NavPath3d, NavPathLink, NavPathResult, NavQueryError,
    NavQueryFilter, NavRaycastHit, NavRaycastOutcome, NavReachability, OffMeshLink3d,
    OffMeshLinkId,
};
pub use query2d::{
    NavMesh2dQuery, NavPath2d, NavPath2dResult, NavPathLink2d, NavRaycastHit2d, NavRaycastOutcome2d,
};
pub use steering::{NavAgent3d, NavObstacle3d, NavUpdateSet};
pub use steering2d::{Nav2dUpdateSet, NavAgent2d, NavObstacle2d};
pub use tiled::{
    DirtyNavTiles, NavMeshTile3d, NavObstacleShape3d, NavTileBakeError, NavTileBakeFocus,
    NavTileBakeRequest, NavTileBaker, NavTileBounds, NavTileConfig, NavTileCoord, NavTileError,
    NavTileObstacle, NavTilePortalEdge, NavTileRevision, TiledNavMesh3d, TiledNavMesh3dPlugin,
    TiledNavMeshBakeSettings, TiledNavMeshStats, TiledNavRaycastHit, TiledNavRaycastOutcome,
};

/// Path queries, steering, and navigation plugins for XY and three-dimensional worlds.
pub mod prelude {
    pub use crate::{
        DirtyNavTiles, Nav2dPlugin, Nav2dUpdateSet, Nav3dPlugin, NavAgent2d, NavAgent3d, NavAreaId,
        NavAreaMask, NavMesh2dAsset, NavMesh2dQuery, NavMeshAsset, NavMeshDimension, NavMeshError,
        NavMeshQuery, NavMeshTile3d, NavObstacle2d, NavObstacle3d, NavObstacleShape3d, NavPath2d,
        NavPath2dResult, NavPath3d, NavPathLink, NavPathLink2d, NavPathResult, NavQueryError,
        NavQueryFilter, NavRaycastHit, NavRaycastHit2d, NavRaycastOutcome, NavRaycastOutcome2d,
        NavReachability, NavTileBaker, NavTileConfig, NavTileCoord, NavUpdateSet, OffMeshLink2d,
        OffMeshLink3d, OffMeshLinkId, TiledNavMesh3d, TiledNavMesh3dPlugin,
        TiledNavMeshBakeSettings,
    };
    #[cfg(feature = "nav-bake")]
    pub use crate::{
        RerecastTileBaker,
        bake::{
            NavAreaPolygon2d, NavBake2dError, NavBake2dInput, NavBake2dSettings, NavBakeGeometry,
            NavBakeSettings, bake_nav_mesh_2d,
        },
    };
}

use nara_app::{
    App, CoreStage, FixedUpdateSet, FrameIntent, FrameIntentSet, Plugin, PluginCategory,
    PluginDeclaration, PluginError, PluginId,
};
use nara_asset::{
    AssetAppExt, AssetError, AssetLoadContext, AssetLoadSet, AssetLoader, NpakEntryKind,
};
use nara_ecs::{
    IntoScheduleConfigs, SystemSet,
    bevy_ecs::system::{ParamBuilder, ParamSetBuilder, SystemParamBuilder},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, SystemSet)]
struct SolveNavigation;

/// Registers the cooked asset loader, an initially empty query, and fixed-step navigation.
#[derive(Clone, Copy, Debug, Default)]
pub struct Nav3dPlugin;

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

struct NavMeshLoader;

impl AssetLoader for NavMeshLoader {
    type Asset = NavMeshAsset;
    type Error = NavMeshError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::NavMesh)
    }

    fn load(&self, bytes: &[u8], _: &mut AssetLoadContext<'_>) -> Result<Self::Asset, Self::Error> {
        NavMeshAsset::from_cooked(bytes)
    }

    fn equivalent_on_reload(&self, previous: &Self::Asset, candidate: &Self::Asset) -> bool {
        previous == candidate
    }
}

/// Installs typed cooked XY loading and fixed-step steering.
#[derive(Clone, Copy, Debug, Default)]
pub struct Nav2dPlugin;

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

/// Loads a 2D navigation product via `load_asset_sync::<NavMesh2dAsset>` or its async equivalent.
/// Kind-only dependency lookup remains registered to the 3D loader. Select the 2D loader by type.
#[derive(Clone, Copy, Debug, Default)]
pub struct NavMesh2dLoader;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum NavMesh2dLoadError {
    #[error(transparent)]
    Asset(#[from] AssetError),
    #[error(transparent)]
    Mesh(#[from] NavMeshError),
}

impl AssetLoader for NavMesh2dLoader {
    type Asset = NavMesh2dAsset;
    type Error = NavMesh2dLoadError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        None
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<Self::Asset, Self::Error> {
        context.validate_product_dependency_kind(context.reference(), NpakEntryKind::NavMesh)?;
        Ok(NavMesh2dAsset::from_cooked(bytes)?)
    }

    fn equivalent_on_reload(&self, previous: &Self::Asset, candidate: &Self::Asset) -> bool {
        previous == candidate
    }
}

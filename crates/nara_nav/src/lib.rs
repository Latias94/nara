//! Cooked walkable surfaces, any-angle paths, and fixed-step crowd steering.
//!
//! Insert a [`NavMeshQuery`] built from a cooked mesh to enable navigation. Bind a resident
//! product with [`NavMeshQuery::refresh_from_assets`] to follow asset reloads. Use
//! [`NavAgent3d::autonomous`] to drive a transform, or control a waypoint cursor manually
//! with [`NavAgent3d::set_path`] and [`NavAgent3d::advance`].

mod asset;
#[cfg(feature = "nav-bake")]
pub mod bake;
mod query;
mod steering;

pub use asset::{NavMeshAsset, NavMeshError};
pub use query::{
    NavAreaId, NavAreaMask, NavMeshQuery, NavPath3d, NavPathLink, NavPathResult, NavQueryError,
    NavQueryFilter, NavRaycastHit, NavRaycastOutcome, NavReachability, OffMeshLink3d,
    OffMeshLinkId,
};
pub use steering::{NavAgent3d, NavObstacle3d, NavUpdateSet};

use nara_app::{
    App, CoreStage, FixedUpdateSet, Plugin, PluginCategory, PluginDeclaration, PluginError,
    PluginId,
};
use nara_asset::{AssetAppExt, AssetLoadContext, AssetLoadSet, AssetLoader, NpakEntryKind};
use nara_ecs::IntoScheduleConfigs;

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
        app.register_asset_loader(NavMeshLoader)?
            .init_resource::<NavMeshQuery>()?
            .configure_sets(
                CoreStage::FixedUpdate,
                NavUpdateSet.in_set(FixedUpdateSet::Simulate),
            )?
            .add_systems(
                CoreStage::TaskUpdate,
                query::refresh_bound_mesh.after(AssetLoadSet::Publish),
            )?
            .add_systems(
                CoreStage::FixedUpdate,
                (query::refresh_bound_mesh, steering::update)
                    .chain()
                    .in_set(NavUpdateSet),
            )?;
        Ok(())
    }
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

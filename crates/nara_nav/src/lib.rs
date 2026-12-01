//! Cooked walkable surfaces and any-angle 3D navigation.

mod asset;
#[cfg(feature = "nav-bake")]
pub mod bake;
mod query;
mod steering;

pub use asset::{NavMeshAsset, NavMeshError};
pub use query::{NavMeshQuery, NavPath3d};
pub use steering::NavAgent3d;

use nara_app::{App, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_asset::{AssetAppExt, AssetLoadContext, AssetLoader, NpakEntryKind};

/// Registers the cooked asset loader and an initially empty navigation query resource.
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
            .init_resource::<NavMeshQuery>()?;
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

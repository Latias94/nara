use nara_app::{App, PluginError};

use crate::{
    ASSET_PLUGIN_ID, AssetAppExt, AssetError, AssetLoadContext, AssetLoader, AssetProductRef,
    AssetServer, NpakEntryKind, RuntimeAssetMode,
};

use super::{CookedModelAssetError, Material3dAsset, MeshAsset, ModelAsset, SkeletonAsset};

/// Registers the four cooked 3D product loaders with an app that has `AssetPlugin`.
/// A complete loader set can be shared by renderer and physics plugins. A partial
/// set is left intact and returned as a configuration error.
pub fn register_model_asset_loaders(app: &mut App) -> Result<&mut App, PluginError> {
    if let Some(server) = app.world_mut()?.get_resource::<AssetServer>() {
        let registry = server.loader_registry();
        let loaders = [
            registry.contains::<MeshAsset>(),
            registry.contains::<SkeletonAsset>(),
            registry.contains::<Material3dAsset>(),
            registry.contains::<ModelAsset>(),
        ];
        if loaders.iter().all(|&registered| registered) {
            return Ok(app);
        }
        if loaders.contains(&true) {
            return Err(PluginError::SetupFailed {
                plugin: ASSET_PLUGIN_ID,
                message: "a 3D asset loader is already registered".into(),
            });
        }
    }
    app.register_asset_loader(MeshAssetLoader)?
        .register_asset_loader(SkeletonAssetLoader)?
        .register_asset_loader(Material3dAssetLoader)?
        .register_asset_loader(ModelAssetLoader)
}

/// Loads one NMSH mesh from a cooked runtime product.
#[derive(Debug, Default, Clone, Copy)]
pub struct MeshAssetLoader;

impl AssetLoader for MeshAssetLoader {
    type Asset = MeshAsset;
    type Error = ModelAssetLoaderError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::Mesh)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<Self::Asset, Self::Error> {
        require_cooked(context)?;
        Ok(MeshAsset::from_cooked(bytes)?)
    }

    fn equivalent_on_reload(&self, previous: &Self::Asset, candidate: &Self::Asset) -> bool {
        previous == candidate
    }
}

/// Loads one NSKL skeleton from a cooked runtime product.
#[derive(Debug, Default, Clone, Copy)]
pub struct SkeletonAssetLoader;

impl AssetLoader for SkeletonAssetLoader {
    type Asset = SkeletonAsset;
    type Error = ModelAssetLoaderError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::Skeleton)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<Self::Asset, Self::Error> {
        require_cooked(context)?;
        Ok(SkeletonAsset::from_cooked(bytes)?)
    }

    fn equivalent_on_reload(&self, previous: &Self::Asset, candidate: &Self::Asset) -> bool {
        previous == candidate
    }
}

/// Loads NMAT parameters and records the linked texture products as dependencies.
#[derive(Debug, Default, Clone, Copy)]
pub struct Material3dAssetLoader;

impl AssetLoader for Material3dAssetLoader {
    type Asset = Material3dAsset;
    type Error = ModelAssetLoaderError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::Material3d)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<Self::Asset, Self::Error> {
        require_cooked(context)?;
        let material = Material3dAsset::from_cooked(bytes)?;
        validate_links(context, material.dependencies())?;
        Ok(material)
    }

    fn equivalent_on_reload(&self, previous: &Self::Asset, candidate: &Self::Asset) -> bool {
        previous == candidate
    }
}

/// Loads an NMDL hierarchy and records its outgoing product links as dependencies.
/// Consumers request linked products through their own typed loaders.
#[derive(Debug, Default, Clone, Copy)]
pub struct ModelAssetLoader;

impl AssetLoader for ModelAssetLoader {
    type Asset = ModelAsset;
    type Error = ModelAssetLoaderError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::Model)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<Self::Asset, Self::Error> {
        require_cooked(context)?;
        let model = ModelAsset::from_cooked(bytes)?;
        validate_links(context, model.dependencies())?;
        Ok(model)
    }

    fn equivalent_on_reload(&self, previous: &Self::Asset, candidate: &Self::Asset) -> bool {
        previous == candidate
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ModelAssetLoaderError {
    #[error("3D asset loaders require cooked products")]
    SourceUnsupported,
    #[error("3D asset product '{0}' links to itself")]
    SelfDependency(AssetProductRef),
    #[error(transparent)]
    Cooked(#[from] CookedModelAssetError),
    #[error(transparent)]
    Link(#[from] AssetError),
}

fn require_cooked(context: &AssetLoadContext<'_>) -> Result<(), ModelAssetLoaderError> {
    match context.mode() {
        RuntimeAssetMode::Cooked => Ok(()),
        RuntimeAssetMode::Source => Err(ModelAssetLoaderError::SourceUnsupported),
    }
}

fn validate_links(
    context: &mut AssetLoadContext<'_>,
    links: impl Iterator<Item = (AssetProductRef, NpakEntryKind)>,
) -> Result<(), ModelAssetLoaderError> {
    for (reference, expected) in links {
        if reference == context.reference() {
            return Err(ModelAssetLoaderError::SelfDependency(reference));
        }
        context.depend_on_product(reference, expected)?;
    }
    Ok(())
}

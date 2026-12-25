pub use nara_asset_formats::model::*;
#[cfg(all(feature = "runtime", feature = "cooked-portable"))]
mod runtime_loader;
#[cfg(all(feature = "runtime", feature = "cooked-portable"))]
pub use runtime_loader::{
    CharacterRigAssetLoader, Material3dAssetLoader, MeshAssetLoader, ModelAssetLoader,
    ModelAssetLoaderError, SkeletonAssetLoader, register_model_asset_loaders,
};

/// Install the built-in model loaders when cooked products are enabled and
/// the host has not supplied its own loaders for any part of the model.
#[cfg(feature = "runtime")]
pub fn register_default_model_asset_loaders(
    app: &mut nara_app::App,
) -> Result<&mut nara_app::App, nara_app::PluginError> {
    #[cfg(feature = "cooked-portable")]
    if let Some(server) = app.world().get_resource::<crate::AssetServer>() {
        let registry = server.loader_registry();
        if !registry.contains::<ModelAsset>()
            && !registry.contains::<MeshAsset>()
            && !registry.contains::<SkeletonAsset>()
            && !registry.contains::<Material3dAsset>()
            && !registry.contains::<CharacterRigAsset>()
        {
            return register_model_asset_loaders(app);
        }
    }
    Ok(app)
}

use nara_asset::{AssetLoadContext, AssetLoadError, AssetLoader, NpakEntryKind, RuntimeAssetMode};
#[cfg(feature = "shader-reflect")]
use nara_core::AssetId;

use super::{Material2dAsset, Material2dAssetError, ShaderMaterial2d};

/// A 2D material with its WGSL dependency validated and bound to the declared interface.
#[derive(Debug, Clone, PartialEq)]
pub struct Material2dBindingAsset(pub ShaderMaterial2d);

/// Loads an NSMT or `.mat2d.ron` 2D material and resolves its shader in the same runtime source.
#[derive(Debug, Default, Clone, Copy)]
pub struct Material2dLoader;

impl AssetLoader for Material2dLoader {
    type Asset = Material2dBindingAsset;
    type Error = Material2dLoaderError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::Material2d)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<Material2dBindingAsset, Self::Error> {
        let material = match context.mode() {
            RuntimeAssetMode::Cooked => Material2dAsset::from_cooked(bytes)?,
            #[cfg(feature = "material-authoring")]
            RuntimeAssetMode::Source => Material2dAsset::from_ron(
                std::str::from_utf8(bytes).map_err(Material2dLoaderError::SourceUtf8)?,
            )?,
            #[cfg(not(feature = "material-authoring"))]
            RuntimeAssetMode::Source => return Err(Material2dLoaderError::SourceDisabled),
        };
        for &texture in material.data().textures().values() {
            context.depend_on_product(
                nara_asset::AssetProductRef::primary(texture),
                NpakEntryKind::Image,
            )?;
        }
        let id = material.shader();
        let shader = context.read_dependency(id, Some(NpakEntryKind::Shader2d))?;
        #[cfg(feature = "shader-reflect")]
        if context.mode() == RuntimeAssetMode::Source {
            let source = std::str::from_utf8(&shader)
                .map_err(|source| Material2dLoaderError::ShaderUtf8 { id, source })?;
            return Ok(Material2dBindingAsset(material.bind(source)?));
        }
        Ok(Material2dBindingAsset(
            material.bind_cooked_shader(&shader)?,
        ))
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Material2dLoaderError {
    #[cfg(not(feature = "material-authoring"))]
    #[error("loading source 2D materials requires the 'material-authoring' feature")]
    SourceDisabled,
    #[cfg(feature = "material-authoring")]
    #[error("2D material source is not UTF-8")]
    SourceUtf8(#[source] std::str::Utf8Error),
    #[cfg(feature = "shader-reflect")]
    #[error("2D material shader '{id}' is not UTF-8")]
    ShaderUtf8 {
        id: AssetId,
        source: std::str::Utf8Error,
    },
    #[error(transparent)]
    Material(#[from] Material2dAssetError),
    #[error("{0}")]
    Dependency(#[from] AssetLoadError),
    #[error(transparent)]
    Texture(#[from] nara_asset::AssetError),
}

#[cfg(any(feature = "sprite-render", feature = "sprite-source-hydration"))]
pub(crate) fn register_sprite_material_loader(
    app: &mut nara_app::App,
) -> Result<(), nara_app::PluginError> {
    use nara_asset::{AssetAppExt, AssetServer};

    if let Some(server) = app.world().get_resource::<AssetServer>()
        && !server
            .loader_registry()
            .contains::<Material2dBindingAsset>()
    {
        app.register_asset_loader(Material2dLoader)?;
    }
    Ok(())
}

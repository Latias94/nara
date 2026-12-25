use nara_asset_formats::TextureRef;

use super::MaterialParameters;

/// A sampled image's semantic ID and its shader variable name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MaterialTextureField {
    pub id: &'static str,
    pub name: &'static str,
}

/// The typed uniform and textures shared by custom 2D and 3D materials.
///
/// Derive this trait for a struct with a `#[material(parameters)]` uniform field
/// and zero or more `TextureRef` fields. Texture bindings follow declaration order.
pub trait MaterialBindings {
    type Parameters: MaterialParameters;
    const TEXTURES: &'static [MaterialTextureField];

    fn parameters(&self) -> &Self::Parameters;
    fn textures(&self) -> Vec<TextureRef>;
}

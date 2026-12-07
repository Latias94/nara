use std::collections::BTreeMap;

use nara_core::{AssetId, Vec4};
use nara_render_data::{SpriteMaterialCodecError, SpriteMaterialData};

use super::{
    AlphaMode2d, Material2dBinding, Material2dDeclaration, Material2dGeneration,
    MaterialDeclarationError, MaterialParameterKind, MaterialParameterLayout,
    MaterialParameterValue, MaterialUniformField, MaterialUpdateError,
};

/// A stock sprite material descriptor that can be bound to a validated shader generation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpriteMaterialAsset(SpriteMaterialData);

impl From<SpriteMaterialData> for SpriteMaterialAsset {
    fn from(data: SpriteMaterialData) -> Self {
        Self(data)
    }
}

impl SpriteMaterialAsset {
    pub fn new(shader: AssetId, color: Vec4) -> Result<Self, SpriteMaterialAssetError> {
        Ok(SpriteMaterialData::new(shader, color)?.into())
    }

    #[must_use]
    pub const fn shader(self) -> AssetId {
        self.0.shader()
    }

    #[cfg(feature = "material-authoring")]
    pub fn from_ron(source: &str) -> Result<Self, SpriteMaterialAssetError> {
        Ok(SpriteMaterialData::from_ron(source)?.into())
    }

    #[must_use]
    pub fn to_cooked(self) -> [u8; SpriteMaterialData::ENCODED_LEN] {
        self.0.to_cooked()
    }

    pub fn from_cooked(bytes: &[u8]) -> Result<Self, SpriteMaterialAssetError> {
        Ok(SpriteMaterialData::from_cooked(bytes)?.into())
    }

    /// Validates a WGSL `material_fragment` and binds this material to its generation.
    /// The fragment can read the linear RGBA multiplier through `material_parameters.color`.
    pub fn bind(self, shader: &str) -> Result<Material2dBinding, SpriteMaterialAssetError> {
        bind_sprite_material(self.0, shader)
    }

    #[cfg(all(
        feature = "material-authoring",
        feature = "shader-wesl",
        any(unix, windows)
    ))]
    pub(super) fn validate_lowered_shader(
        shader: &nara_render_core::shader::LoweredWesl,
    ) -> Result<(), SpriteMaterialAssetError> {
        Material2dGeneration::from_lowered_wesl(sprite_material_declaration()?, shader)?;
        Ok(())
    }
}

pub(super) fn bind_sprite_material(
    material: SpriteMaterialData,
    shader: &str,
) -> Result<Material2dBinding, SpriteMaterialAssetError> {
    let generation =
        Material2dGeneration::from_shader_source(sprite_material_declaration()?, shader)?;
    Ok(generation.bind_values(
        BTreeMap::from([(
            "color".into(),
            MaterialParameterValue::Vec4(material.color()),
        )]),
        BTreeMap::new(),
    )?)
}

fn sprite_material_declaration() -> Result<Material2dDeclaration, MaterialDeclarationError> {
    let layout = MaterialParameterLayout::new(
        vec![MaterialUniformField::new(
            "color",
            "color",
            MaterialParameterKind::Vec4,
            0,
        )?],
        16,
    )?;
    Material2dDeclaration::new(
        "nara.sprite-material",
        1,
        AlphaMode2d::Blend,
        layout,
        Vec::new(),
    )
}

#[derive(Debug, thiserror::Error)]
pub enum SpriteMaterialAssetError {
    #[error(transparent)]
    Codec(#[from] SpriteMaterialCodecError),
    #[error(transparent)]
    Declaration(#[from] MaterialDeclarationError),
    #[error(transparent)]
    Material(#[from] MaterialUpdateError),
}

#[cfg(all(test, feature = "material-authoring"))]
mod tests {
    use super::*;

    #[test]
    fn sprite_material_binds_the_stock_wgsl_interface() {
        let material = SpriteMaterialAsset::from_ron(
            r#"SpriteMaterial(shader: "0193a100-1111-7000-8000-000000000001")"#,
        )
        .unwrap();
        let shader = "fn material_fragment(sampled: vec4<f32>, tint: vec4<f32>, uv: vec2<f32>) -> vec4<f32> { return sampled * tint * material_parameters.color; }";
        assert_eq!(material.bind(shader).unwrap().uniform_bytes().len(), 16);
        assert!(material.bind("invalid WGSL").is_err());
    }
}

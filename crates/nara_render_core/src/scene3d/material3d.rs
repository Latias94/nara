use std::sync::Arc;

use nara_asset::model::{
    Material3dAsset, Material3dAssetError, Material3dDescriptor, MaterialAlphaMode,
    MaterialTexture, ShadingModel3d,
};
use nara_core::{Color, Vec3};
use nara_ecs::Component;

use crate::RenderImage2d;

/// A shared metallic-roughness material for a mesh instance.
/// The `with_*` material edits validate the updated descriptor. Existing instances using
/// the original asset keep their values.
#[derive(Debug, Default, Clone, Component)]
pub struct StandardMaterial(pub Arc<Material3dAsset>);

impl StandardMaterial {
    pub fn with_base_color(self, color: Color) -> Result<Self, Material3dAssetError> {
        self.with_descriptor(|descriptor| descriptor.base_color = color)
    }

    pub fn with_metallic(self, metallic: f32) -> Result<Self, Material3dAssetError> {
        self.with_descriptor(|descriptor| descriptor.metallic = metallic)
    }

    pub fn with_roughness(self, roughness: f32) -> Result<Self, Material3dAssetError> {
        self.with_descriptor(|descriptor| descriptor.roughness = roughness)
    }

    /// Sets the linear RGB emission, including values above one for HDR.
    pub fn with_emissive(self, emissive: Vec3) -> Result<Self, Material3dAssetError> {
        self.with_descriptor(|descriptor| descriptor.emissive = emissive)
    }

    pub fn with_alpha_mode(
        self,
        alpha_mode: MaterialAlphaMode,
    ) -> Result<Self, Material3dAssetError> {
        self.with_descriptor(|descriptor| descriptor.alpha_mode = alpha_mode)
    }

    pub fn with_double_sided(self, double_sided: bool) -> Result<Self, Material3dAssetError> {
        self.with_descriptor(|descriptor| descriptor.double_sided = double_sided)
    }

    pub fn with_unlit(self, unlit: bool) -> Result<Self, Material3dAssetError> {
        self.with_descriptor(|descriptor| {
            descriptor.shading_model = if unlit {
                ShadingModel3d::Unlit
            } else {
                ShadingModel3d::Pbr
            };
        })
    }

    /// Sets the base-color image and its sampling parameters. `None` clears the slot.
    pub fn with_base_color_texture(
        self,
        texture: impl Into<Option<MaterialTexture>>,
    ) -> Result<Self, Material3dAssetError> {
        self.with_descriptor(|descriptor| descriptor.base_color_texture = texture.into())
    }

    pub fn with_metallic_roughness_texture(
        self,
        texture: impl Into<Option<MaterialTexture>>,
    ) -> Result<Self, Material3dAssetError> {
        self.with_descriptor(|descriptor| descriptor.metallic_roughness_texture = texture.into())
    }

    /// Sets the normal map and its sampling parameters. `None` clears the slot.
    pub fn with_normal_map(
        self,
        texture: impl Into<Option<MaterialTexture>>,
    ) -> Result<Self, Material3dAssetError> {
        self.with_descriptor(|descriptor| descriptor.normal_texture = texture.into())
    }

    pub fn with_normal_scale(self, scale: f32) -> Result<Self, Material3dAssetError> {
        self.with_descriptor(|descriptor| descriptor.normal_scale = scale)
    }

    pub fn with_occlusion_texture(
        self,
        texture: impl Into<Option<MaterialTexture>>,
    ) -> Result<Self, Material3dAssetError> {
        self.with_descriptor(|descriptor| descriptor.occlusion_texture = texture.into())
    }

    pub fn with_occlusion_strength(self, strength: f32) -> Result<Self, Material3dAssetError> {
        self.with_descriptor(|descriptor| descriptor.occlusion_strength = strength)
    }

    pub fn with_emissive_texture(
        self,
        texture: impl Into<Option<MaterialTexture>>,
    ) -> Result<Self, Material3dAssetError> {
        self.with_descriptor(|descriptor| descriptor.emissive_texture = texture.into())
    }

    /// Bundles this material with a live base-color image override for a mesh entity.
    pub fn with_base_color_render_image(
        self,
        image: nara_asset::Handle<RenderImage2d>,
    ) -> (Self, BaseColorRenderImage) {
        (self, BaseColorRenderImage(image))
    }

    fn with_descriptor(
        mut self,
        edit: impl FnOnce(&mut Material3dDescriptor),
    ) -> Result<Self, Material3dAssetError> {
        let mut descriptor = self.0.descriptor().clone();
        edit(&mut descriptor);
        let material = Material3dAsset::new(descriptor)?;
        if let Some(current) = Arc::get_mut(&mut self.0) {
            *current = material;
        } else {
            self.0 = Arc::new(material);
        }
        Ok(self)
    }
}

/// Runtime base-color texture override on a mesh's [`StandardMaterial`].
///
/// Register the producer as an image target in the same render frame. Visible draws declare
/// the image read automatically, and the target scheduler rejects feedback cycles. The image
/// uses the base-color slot's sampler and UV mapping, or their defaults for an untextured asset.
/// The handle belongs to the mesh instance. Scene and cooked material formats store asset textures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Component)]
#[require(StandardMaterial)]
pub struct BaseColorRenderImage(pub nara_asset::Handle<RenderImage2d>);

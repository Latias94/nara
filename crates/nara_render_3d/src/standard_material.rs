use std::sync::Arc;

use nara_asset::model::{
    Material3dAsset, Material3dAssetError, Material3dDescriptor, MaterialAlphaMode,
    MaterialTexture, ShadingModel3d,
};
use nara_core::{Color, Vec2, Vec3};
use nara_ecs::{Component, Resource};

use nara_render_core::RenderImage2d;

/// A shared metallic-roughness material for a mesh instance.
///
/// Fluent factor edits sanitize inputs and reuse the asset allocation when uniquely owned.
/// Texture edits replace nonfinite UV transform components with their identity values.
/// Fallible edits return validation errors for invalid inputs.
#[derive(Debug, Default, Clone, Component)]
pub struct StandardMaterial(pub Arc<Material3dAsset>);

impl StandardMaterial {
    /// Creates a material with the given linear RGBA color and default PBR factors.
    #[must_use]
    pub fn from_color(color: Color) -> Self {
        Self::default().base_color(color)
    }

    /// Creates a nonmetallic PBR material with the given color and roughness.
    #[must_use]
    pub fn matte(color: Color, roughness: f32) -> Self {
        Self::from_color(color).roughness(roughness)
    }

    /// Creates a fully metallic PBR material with the given color and roughness.
    #[must_use]
    pub fn metal(color: Color, roughness: f32) -> Self {
        Self::from_color(color).roughness(roughness).metallic(1.0)
    }

    /// Creates a material that displays its color without scene lighting.
    #[must_use]
    pub fn unlit(color: Color) -> Self {
        Self::from_color(color).shading_model(ShadingModel3d::Unlit)
    }

    /// Clamps each linear RGBA channel to `[0, 1]` and replaces NaN with `1.0`.
    #[must_use]
    pub fn base_color(self, color: Color) -> Self {
        let color = Color::rgba(
            unit_factor(color.r, 1.0),
            unit_factor(color.g, 1.0),
            unit_factor(color.b, 1.0),
            unit_factor(color.a, 1.0),
        );
        self.edit_sanitized(|descriptor| descriptor.base_color = color)
    }

    /// Clamps roughness to `[0, 1]` and replaces NaN with `1.0`.
    #[must_use]
    pub fn roughness(self, roughness: f32) -> Self {
        self.edit_sanitized(|descriptor| descriptor.roughness = unit_factor(roughness, 1.0))
    }

    /// Clamps metallic to `[0, 1]` and replaces NaN with `0.0`.
    #[must_use]
    pub fn metallic(self, metallic: f32) -> Self {
        self.edit_sanitized(|descriptor| descriptor.metallic = unit_factor(metallic, 0.0))
    }

    /// Sets linear RGB emission, including HDR values. Negative or nonfinite channels become zero.
    #[must_use]
    pub fn emissive(self, emissive: Vec3) -> Self {
        self.edit_sanitized(|descriptor| {
            descriptor.emissive = Vec3::new(
                nonnegative_factor(emissive.x),
                nonnegative_factor(emissive.y),
                nonnegative_factor(emissive.z),
            );
        })
    }

    /// Sets alpha handling. Negative or nonfinite mask cutoffs become zero.
    #[must_use]
    pub fn alpha_mode(self, alpha_mode: MaterialAlphaMode) -> Self {
        let alpha_mode = match alpha_mode {
            MaterialAlphaMode::Mask { cutoff } => MaterialAlphaMode::Mask {
                cutoff: nonnegative_factor(cutoff),
            },
            mode => mode,
        };
        self.edit_sanitized(|descriptor| descriptor.alpha_mode = alpha_mode)
    }

    /// Controls whether the material draws both sides of the mesh.
    #[must_use]
    pub fn double_sided(self, double_sided: bool) -> Self {
        self.edit_sanitized(|descriptor| descriptor.double_sided = double_sided)
    }

    /// Selects the material's lighting model.
    #[must_use]
    pub fn shading_model(self, model: ShadingModel3d) -> Self {
        self.edit_sanitized(|descriptor| descriptor.shading_model = model)
    }

    /// Sets the signed normal scale, replacing nonfinite values with `1.0`.
    #[must_use]
    pub fn normal_scale(self, scale: f32) -> Self {
        self.edit_sanitized(|descriptor| descriptor.normal_scale = finite_or(scale, 1.0))
    }

    /// Clamps occlusion strength to `[0, 1]` and replaces NaN with `1.0`.
    #[must_use]
    pub fn occlusion_strength(self, strength: f32) -> Self {
        self.edit_sanitized(|descriptor| descriptor.occlusion_strength = unit_factor(strength, 1.0))
    }

    /// Sets the clearcoat weight in `[0, 1]`.
    #[must_use]
    pub fn clearcoat(self, factor: f32) -> Self {
        self.edit_sanitized(|descriptor| descriptor.clearcoat_factor = unit_factor(factor, 0.0))
    }

    /// Sets the clearcoat lobe roughness in `[0, 1]`.
    #[must_use]
    pub fn clearcoat_roughness(self, roughness: f32) -> Self {
        self.edit_sanitized(|descriptor| {
            descriptor.clearcoat_roughness = unit_factor(roughness, 0.0);
        })
    }

    /// Sets the sheen's linear RGB color and roughness in `[0, 1]`.
    #[must_use]
    pub fn sheen(self, color: Color, roughness: f32) -> Self {
        self.edit_sanitized(|descriptor| {
            descriptor.sheen_color = unit_rgb(Vec3::new(color.r, color.g, color.b), 0.0);
            descriptor.sheen_roughness = unit_factor(roughness, 0.0);
        })
    }

    /// Sets the fraction of light transmitted through the surface in `[0, 1]`.
    #[must_use]
    pub fn transmission(self, factor: f32) -> Self {
        self.edit_sanitized(|descriptor| descriptor.transmission_factor = unit_factor(factor, 0.0))
    }

    /// Sets the index of refraction. Zero selects a perfect dielectric reflector.
    #[must_use]
    pub fn ior(self, ior: f32) -> Self {
        self.edit_sanitized(|descriptor| {
            descriptor.ior = if ior == 0.0 {
                0.0
            } else {
                finite_or(ior, 1.5).max(1.0)
            };
        })
    }

    /// Sets the medium thickness in local mesh units.
    #[must_use]
    pub fn thickness(self, thickness: f32) -> Self {
        self.edit_sanitized(|descriptor| {
            descriptor.thickness_factor = nonnegative_factor(thickness)
        })
    }

    /// Sets the linear RGB transmission at the given world-space distance.
    /// Nonpositive distances and NaN use infinity, which disables absorption.
    #[must_use]
    pub fn attenuation(self, color: Vec3, distance: f32) -> Self {
        self.edit_sanitized(|descriptor| {
            descriptor.attenuation_color = unit_rgb(color, 1.0);
            descriptor.attenuation_distance = if distance > 0.0 {
                distance
            } else {
                f32::INFINITY
            };
        })
    }

    /// Sets the subsurface weight in `[0, 1]`.
    #[must_use]
    pub fn subsurface(self, factor: f32) -> Self {
        self.edit_sanitized(|descriptor| descriptor.subsurface_factor = unit_factor(factor, 0.0))
    }

    /// Sets the anisotropy strength in `[0, 1]` and the rotation in radians.
    #[must_use]
    pub fn anisotropy(self, strength: f32, rotation: f32) -> Self {
        self.edit_sanitized(|descriptor| {
            descriptor.anisotropy_strength = unit_factor(strength, 0.0);
            descriptor.anisotropy_rotation = finite_or(rotation, 0.0);
        })
    }

    /// Controls whether vertex RGBA multiplies the base color.
    #[must_use]
    pub fn use_vertex_colors(self, enabled: bool) -> Self {
        self.edit_sanitized(|descriptor| descriptor.use_vertex_colors = enabled)
    }

    /// Sets the base-color texture. `None` clears the slot.
    #[must_use]
    pub fn base_color_texture(self, texture: impl Into<Option<MaterialTexture>>) -> Self {
        self.edit_sanitized(|descriptor| {
            descriptor.base_color_texture = sanitized_texture(texture.into());
        })
    }

    /// Sets the metallic-roughness texture. `None` clears the slot.
    #[must_use]
    pub fn metallic_roughness_texture(self, texture: impl Into<Option<MaterialTexture>>) -> Self {
        self.edit_sanitized(|descriptor| {
            descriptor.metallic_roughness_texture = sanitized_texture(texture.into());
        })
    }

    /// Sets the normal map. `None` clears the slot.
    #[must_use]
    pub fn normal_map(self, texture: impl Into<Option<MaterialTexture>>) -> Self {
        self.edit_sanitized(|descriptor| {
            descriptor.normal_texture = sanitized_texture(texture.into());
        })
    }

    /// Sets the occlusion texture. `None` clears the slot.
    #[must_use]
    pub fn occlusion_texture(self, texture: impl Into<Option<MaterialTexture>>) -> Self {
        self.edit_sanitized(|descriptor| {
            descriptor.occlusion_texture = sanitized_texture(texture.into());
        })
    }

    /// Sets the emissive texture. `None` clears the slot.
    #[must_use]
    pub fn emissive_texture(self, texture: impl Into<Option<MaterialTexture>>) -> Self {
        self.edit_sanitized(|descriptor| {
            descriptor.emissive_texture = sanitized_texture(texture.into());
        })
    }

    pub fn with_base_color(self, color: Color) -> Result<Self, Material3dAssetError> {
        self.try_with_descriptor(|descriptor| descriptor.base_color = color)
    }

    pub fn with_metallic(self, metallic: f32) -> Result<Self, Material3dAssetError> {
        self.try_with_descriptor(|descriptor| descriptor.metallic = metallic)
    }

    pub fn with_roughness(self, roughness: f32) -> Result<Self, Material3dAssetError> {
        self.try_with_descriptor(|descriptor| descriptor.roughness = roughness)
    }

    /// Sets the linear RGB emission, including values above one for HDR.
    pub fn with_emissive(self, emissive: Vec3) -> Result<Self, Material3dAssetError> {
        self.try_with_descriptor(|descriptor| descriptor.emissive = emissive)
    }

    pub fn with_alpha_mode(
        self,
        alpha_mode: MaterialAlphaMode,
    ) -> Result<Self, Material3dAssetError> {
        self.try_with_descriptor(|descriptor| descriptor.alpha_mode = alpha_mode)
    }

    pub fn with_double_sided(self, double_sided: bool) -> Result<Self, Material3dAssetError> {
        self.try_with_descriptor(|descriptor| descriptor.double_sided = double_sided)
    }

    pub fn with_unlit(self, unlit: bool) -> Result<Self, Material3dAssetError> {
        self.try_with_descriptor(|descriptor| {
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
        self.try_with_descriptor(|descriptor| descriptor.base_color_texture = texture.into())
    }

    pub fn with_metallic_roughness_texture(
        self,
        texture: impl Into<Option<MaterialTexture>>,
    ) -> Result<Self, Material3dAssetError> {
        self.try_with_descriptor(|descriptor| {
            descriptor.metallic_roughness_texture = texture.into()
        })
    }

    /// Sets the normal map and its sampling parameters. `None` clears the slot.
    pub fn with_normal_map(
        self,
        texture: impl Into<Option<MaterialTexture>>,
    ) -> Result<Self, Material3dAssetError> {
        self.try_with_descriptor(|descriptor| descriptor.normal_texture = texture.into())
    }

    pub fn with_normal_scale(self, scale: f32) -> Result<Self, Material3dAssetError> {
        self.try_with_descriptor(|descriptor| descriptor.normal_scale = scale)
    }

    pub fn with_occlusion_texture(
        self,
        texture: impl Into<Option<MaterialTexture>>,
    ) -> Result<Self, Material3dAssetError> {
        self.try_with_descriptor(|descriptor| descriptor.occlusion_texture = texture.into())
    }

    pub fn with_occlusion_strength(self, strength: f32) -> Result<Self, Material3dAssetError> {
        self.try_with_descriptor(|descriptor| descriptor.occlusion_strength = strength)
    }

    pub fn with_emissive_texture(
        self,
        texture: impl Into<Option<MaterialTexture>>,
    ) -> Result<Self, Material3dAssetError> {
        self.try_with_descriptor(|descriptor| descriptor.emissive_texture = texture.into())
    }

    /// Bundles this material with a live base-color image override for a mesh entity.
    pub fn with_base_color_render_image(
        self,
        image: nara_asset::Handle<RenderImage2d>,
    ) -> (Self, BaseColorRenderImage) {
        (self, BaseColorRenderImage(image))
    }

    /// Edits the descriptor in one operation. An invalid edit retains the original material.
    #[must_use]
    pub fn with_descriptor(self, edit: impl FnOnce(&mut Material3dDescriptor)) -> Self {
        self.edit_sanitized(edit)
    }

    /// Edits and validates the full descriptor, returning the asset validation error on failure.
    pub fn try_with_descriptor(
        mut self,
        edit: impl FnOnce(&mut Material3dDescriptor),
    ) -> Result<Self, Material3dAssetError> {
        self.edit_descriptor(edit)?;
        Ok(self)
    }

    fn edit_sanitized(mut self, edit: impl FnOnce(&mut Material3dDescriptor)) -> Self {
        // Keep the previous valid asset if the validator ever rejects a sanitized edit.
        let _ = self.edit_descriptor(edit);
        self
    }

    fn edit_descriptor(
        &mut self,
        edit: impl FnOnce(&mut Material3dDescriptor),
    ) -> Result<(), Material3dAssetError> {
        let mut descriptor = self.0.descriptor().clone();
        edit(&mut descriptor);
        let material = Material3dAsset::new(descriptor)?;
        if let Some(current) = Arc::get_mut(&mut self.0) {
            *current = material;
        } else {
            self.0 = Arc::new(material);
        }
        Ok(())
    }
}

fn unit_factor(value: f32, nan_default: f32) -> f32 {
    if value.is_nan() {
        nan_default
    } else {
        value.clamp(0.0, 1.0)
    }
}

fn unit_rgb(color: Vec3, nan_default: f32) -> Vec3 {
    Vec3::new(
        unit_factor(color.x, nan_default),
        unit_factor(color.y, nan_default),
        unit_factor(color.z, nan_default),
    )
}

fn nonnegative_factor(value: f32) -> f32 {
    if value.is_finite() && value >= 0.0 {
        value
    } else {
        0.0
    }
}

fn finite_or(value: f32, fallback: f32) -> f32 {
    if value.is_finite() { value } else { fallback }
}

fn sanitized_texture(texture: Option<MaterialTexture>) -> Option<MaterialTexture> {
    texture.map(|mut texture| {
        let uv = &mut texture.uv_transform;
        uv.offset = Vec2::new(finite_or(uv.offset.x, 0.0), finite_or(uv.offset.y, 0.0));
        uv.scale = Vec2::new(finite_or(uv.scale.x, 1.0), finite_or(uv.scale.y, 1.0));
        uv.rotation = finite_or(uv.rotation, 0.0);
        texture
    })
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

/// Live defaults for mesh and model outlines drawn by the stock 3D renderer.
#[derive(Clone, Copy, Debug, PartialEq, Resource)]
pub struct OutlineSettings3d {
    pub color: Color,
    /// Edge sampling width in raster pixels, from zero (disabled) to eight.
    pub width_px: f32,
}

impl Default for OutlineSettings3d {
    fn default() -> Self {
        Self {
            color: Color::ORANGE,
            width_px: 1.0,
        }
    }
}

use std::sync::Arc;

use nara_asset::{
    AlphaMode, AssetProductRef, AssetSlot, Handle,
    model::{
        MToonDescriptor, Material3dAsset, Material3dAssetError, Material3dDescriptor,
        ShadingModel3d, TextureBinding3d,
    },
};
use nara_core::{Color, LinearRgb, Vec2};
use nara_ecs::Component;
use nara_reflect::Schema;

/// A shared metallic-roughness material for a mesh instance.
///
/// Fluent factor edits sanitize inputs and reuse the asset allocation when uniquely owned.
/// Texture edits replace nonfinite UV transform components with their identity values.
/// Only inline materials are editable. On product and handle references fluent edits
/// leave the slot unchanged and warn at runtime. Use [Self::into_inline_clone] to
/// detach a resolved asset, or [Self::try_with_descriptor] to report errors.
#[derive(Debug, Clone, PartialEq, Eq, Component, Schema)]
#[schema(
    id = "nara.StandardMaterial",
    version = 1,
    alias = "Standard Material",
    transparent
)]
pub struct StandardMaterial(pub AssetSlot<Material3dAsset>);

impl Default for StandardMaterial {
    fn default() -> Self {
        Self::from_asset(Material3dAsset::default())
    }
}

impl StandardMaterial {
    pub fn from_asset(asset: impl Into<Arc<Material3dAsset>>) -> Self {
        Self(AssetSlot::inline(asset))
    }

    pub const fn product(reference: AssetProductRef) -> Self {
        Self(AssetSlot::product(reference))
    }

    pub const fn handle(handle: Handle<Material3dAsset>) -> Self {
        Self(AssetSlot::handle(handle))
    }

    /// Detaches a referenced asset for local edits. Inline slots already use copy-on-write.
    /// The resolver is called only for product and handle slots.
    pub fn into_inline_clone<'a>(
        self,
        resolve: impl FnOnce(&AssetSlot<Material3dAsset>) -> Option<&'a Material3dAsset>,
    ) -> Result<Self, Material3dAssetError> {
        if matches!(self.0, AssetSlot::Inline(_)) {
            return Ok(self);
        }
        let asset = resolve(&self.0).ok_or(Material3dAssetError::UnresolvedMaterial)?;
        Ok(Self::from_asset(asset.clone()))
    }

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
    pub fn emissive(self, emissive: impl Into<LinearRgb>) -> Self {
        self.edit_sanitized(|descriptor| {
            descriptor.emissive = emissive.into().map(nonnegative_factor);
        })
    }

    /// Clamps bloom contribution to `[0, 1]` and replaces NaN with `1.0`.
    /// `0.0` exempts the surface from bloom extraction; `1.0` uses full physical bloom.
    #[must_use]
    pub fn bloom_contribution(self, value: f32) -> Self {
        self.edit_sanitized(|descriptor| {
            descriptor.bloom_contribution = unit_factor(value, 1.0);
        })
    }

    /// Sets alpha handling. Negative or nonfinite mask cutoffs become zero.
    #[must_use]
    pub fn alpha_mode(self, alpha_mode: AlphaMode) -> Self {
        let alpha_mode = match alpha_mode {
            AlphaMode::Mask { cutoff } => AlphaMode::Mask {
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
    ///
    /// Switching away from [`ShadingModel3d::MToon`] clears any attached MToon descriptor.
    #[must_use]
    pub fn shading_model(self, model: ShadingModel3d) -> Self {
        self.edit_sanitized(|descriptor| {
            descriptor.shading_model = model;
            if model != ShadingModel3d::MToon {
                descriptor.mtoon = None;
            }
        })
    }

    /// Configures native VRM 1.0 MToon shading and attaches a sanitized [`MToonDescriptor`].
    #[must_use]
    pub fn mtoon(self, mtoon: MToonDescriptor) -> Self {
        let mtoon = sanitized_mtoon(mtoon);
        self.edit_sanitized(|descriptor| {
            descriptor.shading_model = ShadingModel3d::MToon;
            descriptor.mtoon = Some(Box::new(mtoon));
        })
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
            descriptor.sheen_color = unit_rgb(color.into(), 0.0);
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
    pub fn attenuation(self, color: impl Into<LinearRgb>, distance: f32) -> Self {
        self.edit_sanitized(|descriptor| {
            descriptor.attenuation_color = unit_rgb(color.into(), 1.0);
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

    /// Reserves vertex alpha for indirect occlusion, independently of vertex RGB tinting.
    #[must_use]
    pub fn vertex_alpha_as_ao(self, enabled: bool) -> Self {
        self.edit_sanitized(|descriptor| descriptor.vertex_alpha_as_ao = enabled)
    }

    /// Multiplies indirect lighting by the instance's custom X channel (1 is neutral).
    #[must_use]
    pub fn instance_custom_x_as_ao(self, enabled: bool) -> Self {
        self.edit_sanitized(|descriptor| descriptor.instance_custom_x_as_ao = enabled)
    }

    /// Multiplies base color by vertex RGBA, excluding alpha when reserved for AO.
    #[must_use]
    pub fn use_vertex_colors(self, enabled: bool) -> Self {
        self.edit_sanitized(|descriptor| descriptor.use_vertex_colors = enabled)
    }

    /// Sets the base-color texture. `None` clears the slot.
    #[must_use]
    pub fn base_color_texture(self, texture: impl Into<Option<TextureBinding3d>>) -> Self {
        self.edit_sanitized(|descriptor| {
            descriptor.base_color_texture = sanitized_texture(texture.into());
        })
    }

    /// Sets the metallic-roughness texture. `None` clears the slot.
    #[must_use]
    pub fn metallic_roughness_texture(self, texture: impl Into<Option<TextureBinding3d>>) -> Self {
        self.edit_sanitized(|descriptor| {
            descriptor.metallic_roughness_texture = sanitized_texture(texture.into());
        })
    }

    /// Sets the normal map. `None` clears the slot.
    #[must_use]
    pub fn normal_map(self, texture: impl Into<Option<TextureBinding3d>>) -> Self {
        self.edit_sanitized(|descriptor| {
            descriptor.normal_texture = sanitized_texture(texture.into());
        })
    }

    /// Sets the occlusion texture. `None` clears the slot.
    #[must_use]
    pub fn occlusion_texture(self, texture: impl Into<Option<TextureBinding3d>>) -> Self {
        self.edit_sanitized(|descriptor| {
            descriptor.occlusion_texture = sanitized_texture(texture.into());
        })
    }

    /// Sets the emissive texture. `None` clears the slot.
    #[must_use]
    pub fn emissive_texture(self, texture: impl Into<Option<TextureBinding3d>>) -> Self {
        self.edit_sanitized(|descriptor| {
            descriptor.emissive_texture = sanitized_texture(texture.into());
        })
    }

    /// Inline only. Resolve references with [Self::into_inline_clone] before editing.
    pub fn with_base_color(self, color: Color) -> Result<Self, Material3dAssetError> {
        self.try_with_descriptor(|descriptor| descriptor.base_color = color)
    }

    /// Inline only. Resolve references with [Self::into_inline_clone] before editing.
    pub fn with_metallic(self, metallic: f32) -> Result<Self, Material3dAssetError> {
        self.try_with_descriptor(|descriptor| descriptor.metallic = metallic)
    }

    /// Inline only. Resolve references with [Self::into_inline_clone] before editing.
    pub fn with_roughness(self, roughness: f32) -> Result<Self, Material3dAssetError> {
        self.try_with_descriptor(|descriptor| descriptor.roughness = roughness)
    }

    /// Sets the linear RGB emission, including values above one for HDR.
    /// Inline only. Resolve references with [Self::into_inline_clone] before editing.
    pub fn with_emissive(
        self,
        emissive: impl Into<LinearRgb>,
    ) -> Result<Self, Material3dAssetError> {
        self.try_with_descriptor(|descriptor| descriptor.emissive = emissive.into())
    }

    /// Sets bloom contribution in `[0, 1]`.
    /// Inline only. Resolve references with [Self::into_inline_clone] before editing.
    pub fn with_bloom_contribution(self, value: f32) -> Result<Self, Material3dAssetError> {
        self.try_with_descriptor(|descriptor| descriptor.bloom_contribution = value)
    }

    /// Inline only. Resolve references with [Self::into_inline_clone] before editing.
    pub fn with_alpha_mode(self, alpha_mode: AlphaMode) -> Result<Self, Material3dAssetError> {
        self.try_with_descriptor(|descriptor| descriptor.alpha_mode = alpha_mode)
    }

    /// Inline only. Resolve references with [Self::into_inline_clone] before editing.
    pub fn with_double_sided(self, double_sided: bool) -> Result<Self, Material3dAssetError> {
        self.try_with_descriptor(|descriptor| descriptor.double_sided = double_sided)
    }

    /// Inline only. Resolve references with [Self::into_inline_clone] before editing.
    pub fn with_unlit(self, unlit: bool) -> Result<Self, Material3dAssetError> {
        self.try_with_descriptor(|descriptor| {
            descriptor.shading_model = if unlit {
                ShadingModel3d::Unlit
            } else {
                ShadingModel3d::Pbr
            };
            descriptor.mtoon = None;
        })
    }

    /// Sets the base-color image and its sampling parameters. `None` clears the slot.
    /// Inline only. Resolve references with [Self::into_inline_clone] before editing.
    pub fn with_base_color_texture(
        self,
        texture: impl Into<Option<TextureBinding3d>>,
    ) -> Result<Self, Material3dAssetError> {
        self.try_with_descriptor(|descriptor| descriptor.base_color_texture = texture.into())
    }

    /// Inline only. Resolve references with [Self::into_inline_clone] before editing.
    pub fn with_metallic_roughness_texture(
        self,
        texture: impl Into<Option<TextureBinding3d>>,
    ) -> Result<Self, Material3dAssetError> {
        self.try_with_descriptor(|descriptor| {
            descriptor.metallic_roughness_texture = texture.into()
        })
    }

    /// Sets the normal map and its sampling parameters. `None` clears the slot.
    /// Inline only. Resolve references with [Self::into_inline_clone] before editing.
    pub fn with_normal_map(
        self,
        texture: impl Into<Option<TextureBinding3d>>,
    ) -> Result<Self, Material3dAssetError> {
        self.try_with_descriptor(|descriptor| descriptor.normal_texture = texture.into())
    }

    /// Inline only. Resolve references with [Self::into_inline_clone] before editing.
    pub fn with_normal_scale(self, scale: f32) -> Result<Self, Material3dAssetError> {
        self.try_with_descriptor(|descriptor| descriptor.normal_scale = scale)
    }

    /// Inline only. Resolve references with [Self::into_inline_clone] before editing.
    pub fn with_occlusion_texture(
        self,
        texture: impl Into<Option<TextureBinding3d>>,
    ) -> Result<Self, Material3dAssetError> {
        self.try_with_descriptor(|descriptor| descriptor.occlusion_texture = texture.into())
    }

    /// Inline only. Resolve references with [Self::into_inline_clone] before editing.
    pub fn with_occlusion_strength(self, strength: f32) -> Result<Self, Material3dAssetError> {
        self.try_with_descriptor(|descriptor| descriptor.occlusion_strength = strength)
    }

    /// Inline only. Resolve references with [Self::into_inline_clone] before editing.
    pub fn with_emissive_texture(
        self,
        texture: impl Into<Option<TextureBinding3d>>,
    ) -> Result<Self, Material3dAssetError> {
        self.try_with_descriptor(|descriptor| descriptor.emissive_texture = texture.into())
    }

    /// Edits and validates the full descriptor, returning the asset validation error on failure.
    pub fn try_with_descriptor(
        mut self,
        edit: impl FnOnce(&mut Material3dDescriptor),
    ) -> Result<Self, Material3dAssetError> {
        self.edit_descriptor(edit)?;
        Ok(self)
    }

    /// Inline only. Referenced slots warn at runtime and remain unmodified.
    fn edit_sanitized(mut self, edit: impl FnOnce(&mut Material3dDescriptor)) -> Self {
        if let Err(error) = self.edit_descriptor(edit) {
            #[cfg(feature = "runtime")]
            nara_app::diagnostics::emit_diagnostic_to_tracing(&nara_core::Diagnostic {
                severity: nara_core::DiagnosticSeverity::Warning,
                code: Some("render3d.material-edit".into()),
                message: error.to_string(),
                location: None,
            });
            #[cfg(not(feature = "runtime"))]
            let _ = error;
        }
        self
    }

    fn edit_descriptor(
        &mut self,
        edit: impl FnOnce(&mut Material3dDescriptor),
    ) -> Result<(), Material3dAssetError> {
        let AssetSlot::Inline(current) = &mut self.0 else {
            return Err(Material3dAssetError::ReferencedMaterial);
        };
        let mut descriptor = current.descriptor().clone();
        edit(&mut descriptor);
        let material = Material3dAsset::new(descriptor)?;
        if let Some(unique) = Arc::get_mut(current) {
            *unique = material;
        } else {
            *current = Arc::new(material);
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

fn unit_rgb(color: LinearRgb, nan_default: f32) -> LinearRgb {
    color.map(|channel| unit_factor(channel, nan_default))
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

fn sanitized_texture(texture: Option<TextureBinding3d>) -> Option<TextureBinding3d> {
    texture.map(|mut texture| {
        let uv = &mut texture.uv_transform;
        uv.offset = Vec2::new(finite_or(uv.offset.x, 0.0), finite_or(uv.offset.y, 0.0));
        uv.scale = Vec2::new(finite_or(uv.scale.x, 1.0), finite_or(uv.scale.y, 1.0));
        uv.rotation = finite_or(uv.rotation, 0.0);
        texture
    })
}

fn sanitized_mtoon(mut mtoon: MToonDescriptor) -> MToonDescriptor {
    mtoon.shade_color = mtoon.shade_color.map(nonnegative_factor);
    mtoon.shading_shift = finite_or(mtoon.shading_shift, 0.0);
    mtoon.shading_shift_scale = finite_or(mtoon.shading_shift_scale, 1.0);
    mtoon.shading_toony = unit_factor(mtoon.shading_toony, 0.9);
    mtoon.gi_equalization = unit_factor(mtoon.gi_equalization, 0.9);
    mtoon.matcap_color = mtoon.matcap_color.map(nonnegative_factor);
    mtoon.parametric_rim_color = mtoon.parametric_rim_color.map(nonnegative_factor);
    mtoon.parametric_rim_fresnel_power = nonnegative_factor(mtoon.parametric_rim_fresnel_power);
    mtoon.parametric_rim_lift = finite_or(mtoon.parametric_rim_lift, 0.0);
    mtoon.rim_lighting_mix = unit_factor(mtoon.rim_lighting_mix, 1.0);
    mtoon.outline_width_factor = nonnegative_factor(mtoon.outline_width_factor);
    mtoon.outline_color = mtoon.outline_color.map(nonnegative_factor);
    mtoon.outline_lighting_mix = unit_factor(mtoon.outline_lighting_mix, 1.0);
    mtoon.uv_animation_scroll_x_speed = finite_or(mtoon.uv_animation_scroll_x_speed, 0.0);
    mtoon.uv_animation_scroll_y_speed = finite_or(mtoon.uv_animation_scroll_y_speed, 0.0);
    mtoon.uv_animation_rotation_speed = finite_or(mtoon.uv_animation_rotation_speed, 0.0);
    mtoon.render_queue_offset = mtoon.clamped_render_queue_offset();
    mtoon.shade_color_texture = sanitized_texture(mtoon.shade_color_texture);
    mtoon.shading_shift_texture = sanitized_texture(mtoon.shading_shift_texture);
    mtoon.matcap_texture = sanitized_texture(mtoon.matcap_texture);
    mtoon.rim_texture = sanitized_texture(mtoon.rim_texture);
    mtoon.outline_width_texture = sanitized_texture(mtoon.outline_width_texture);
    mtoon.uv_animation_mask_texture = sanitized_texture(mtoon.uv_animation_mask_texture);
    mtoon
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn inline_clone_resolves_only_references_and_isolates_edits() {
        let inline = StandardMaterial::default();
        assert_eq!(
            inline.clone().into_inline_clone(|_| panic!()).unwrap(),
            inline
        );
        let asset = Material3dAsset::default();
        for slot in [
            StandardMaterial::product(AssetProductRef::from_bytes([1; 32]).unwrap()),
            StandardMaterial::handle(nara_asset::allocate_anonymous_handle().unwrap()),
        ] {
            assert!(matches!(
                slot.clone().into_inline_clone(|_| None),
                Err(Material3dAssetError::UnresolvedMaterial)
            ));
            let edited = slot
                .clone()
                .into_inline_clone(|lookup| {
                    assert_eq!(lookup, &slot.0);
                    Some(&asset)
                })
                .unwrap()
                .roughness(0.37);
            let AssetSlot::Inline(local) = edited.0 else {
                panic!()
            };
            assert_eq!(local.descriptor().roughness, 0.37);
            assert_ne!(asset.descriptor().roughness, 0.37);
        }
    }

    #[test]
    fn switching_away_from_mtoon_clears_mtoon_descriptor_cleanly() {
        let mtoon_material = StandardMaterial::default().mtoon(MToonDescriptor {
            shading_toony: 0.75,
            ..Default::default()
        });
        let AssetSlot::Inline(mtoon_asset) = &mtoon_material.0 else {
            panic!()
        };
        assert_eq!(
            mtoon_asset.descriptor().shading_model,
            ShadingModel3d::MToon
        );
        assert_eq!(
            mtoon_asset
                .descriptor()
                .mtoon
                .as_deref()
                .map(|mtoon| mtoon.shading_toony),
            Some(0.75)
        );

        let kept = mtoon_material.clone().shading_model(ShadingModel3d::MToon);
        let AssetSlot::Inline(kept_asset) = &kept.0 else {
            panic!()
        };
        assert!(kept_asset.descriptor().mtoon.is_some());

        let unlit = mtoon_material.clone().with_unlit(true).unwrap();
        let AssetSlot::Inline(unlit_asset) = &unlit.0 else {
            panic!()
        };
        assert_eq!(
            unlit_asset.descriptor().shading_model,
            ShadingModel3d::Unlit
        );
        assert!(unlit_asset.descriptor().mtoon.is_none());
        Material3dAsset::new(unlit_asset.descriptor().clone()).unwrap();

        let pbr_via_unlit = mtoon_material.clone().with_unlit(false).unwrap();
        let AssetSlot::Inline(pbr_asset) = &pbr_via_unlit.0 else {
            panic!()
        };
        assert_eq!(pbr_asset.descriptor().shading_model, ShadingModel3d::Pbr);
        assert!(pbr_asset.descriptor().mtoon.is_none());
        Material3dAsset::new(pbr_asset.descriptor().clone()).unwrap();

        for target in [ShadingModel3d::Pbr, ShadingModel3d::Unlit] {
            let switched = mtoon_material.clone().shading_model(target);
            let AssetSlot::Inline(switched_asset) = &switched.0 else {
                panic!()
            };
            assert_eq!(switched_asset.descriptor().shading_model, target);
            assert!(switched_asset.descriptor().mtoon.is_none());
            Material3dAsset::new(switched_asset.descriptor().clone()).unwrap();
        }
    }

    #[test]
    fn bloom_contribution_sanitizes_and_validates() {
        let extract = |mat: StandardMaterial| -> f32 {
            let AssetSlot::Inline(asset) = mat.0 else {
                panic!()
            };
            asset.descriptor().bloom_contribution
        };
        assert_eq!(extract(StandardMaterial::default()), 1.0);
        assert_eq!(
            extract(StandardMaterial::default().bloom_contribution(0.0)),
            0.0
        );
        assert_eq!(
            extract(StandardMaterial::default().bloom_contribution(0.35)),
            0.35
        );
        assert_eq!(
            extract(StandardMaterial::default().bloom_contribution(-2.0)),
            0.0
        );
        assert_eq!(
            extract(StandardMaterial::default().bloom_contribution(4.0)),
            1.0
        );
        assert_eq!(
            extract(StandardMaterial::default().bloom_contribution(f32::NAN)),
            1.0
        );
        assert_eq!(
            extract(StandardMaterial::default().bloom_contribution(f32::INFINITY)),
            1.0
        );
        assert_eq!(
            extract(StandardMaterial::default().bloom_contribution(f32::NEG_INFINITY)),
            0.0
        );
        assert_eq!(
            extract(
                StandardMaterial::default()
                    .with_bloom_contribution(0.5)
                    .unwrap()
            ),
            0.5
        );
        for invalid in [-0.01, 1.01, f32::NAN, f32::INFINITY] {
            assert!(matches!(
                StandardMaterial::default().with_bloom_contribution(invalid),
                Err(Material3dAssetError::InvalidFactor("bloom contribution"))
            ));
        }
    }
}

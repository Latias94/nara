use nara_asset::AssetProductRef;
use nara_core::{AssetId, Color, LinearRgb, Vec2, Vec4};
use nara_ecs::Component;
use nara_reflect::{ComponentCodecError, Schema, SchemaValue};

use crate::spatial::Transform;

/// Texture filtering mode for `Sprite3d` and `Sprite3dSource`.
#[derive(SchemaValue, Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[schema(crate = "nara_reflect")]
pub enum Sprite3dFilterMode {
    #[schema(discriminant = 0)]
    Linear,
    #[default]
    #[schema(discriminant = 1)]
    SharpBilinear,
    #[schema(discriminant = 2)]
    Nearest,
}

/// Authored facing mode for `Sprite3dSource`.
#[derive(SchemaValue, Debug, Clone, Copy, Default, PartialEq)]
#[schema(crate = "nara_reflect")]
pub enum Sprite3dFacingModeSource {
    #[schema(discriminant = 0)]
    Fixed,
    #[default]
    #[schema(discriminant = 1)]
    CylindricalY,
    #[schema(discriminant = 2)]
    Spherical,
    #[schema(discriminant = 3)]
    TiltedCylindrical { pitch_compensation: f32 },
}

/// Authored shadow casting policy for `Sprite3dSource`.
#[derive(SchemaValue, Debug, Clone, Copy, Default, PartialEq)]
#[schema(crate = "nara_reflect")]
pub enum Sprite3dShadowPolicySource {
    #[schema(discriminant = 0)]
    None,
    #[schema(discriminant = 1)]
    FollowTransform,
    #[default]
    #[schema(discriminant = 2)]
    FaceLight,
    #[schema(discriminant = 3)]
    ShadowProxy { size: Vec2, y_offset: f32 },
}

/// Authored depth-tie sort mode for `Sprite3dSource`.
#[derive(SchemaValue, Debug, Clone, Copy, Default, PartialEq)]
#[schema(crate = "nara_reflect")]
pub enum Sprite3dSortModeSource {
    #[default]
    #[schema(discriminant = 0)]
    Default,
    #[schema(discriminant = 1)]
    FootY { bias: f32 },
}

/// Authored occluded silhouette rim parameters for `Sprite3dSource`.
#[derive(SchemaValue, Debug, Clone, Copy, PartialEq)]
#[schema(crate = "nara_reflect")]
pub struct Sprite3dOccludedSilhouetteSource {
    pub color: LinearRgb,
    pub strength: f32,
    pub min_depth_gap: f32,
    pub outline_width_texels: f32,
}

impl Default for Sprite3dOccludedSilhouetteSource {
    fn default() -> Self {
        Self {
            color: LinearRgb::new(1.0, 0.72, 0.30),
            strength: 0.85,
            min_depth_gap: 0.16,
            outline_width_texels: 1.0,
        }
    }
}

/// Authored HD-2D 3D sprite component serialized in `.scene.ron` and `.prefab.ron`.
///
/// Hydrated at runtime by `nara_sprite_3d::Sprite3dSimulationPlugin` into `Sprite3d`
/// (and optional `SpriteAnimator` when `flipbook` is set and no sibling `SpriteAnimatorSource`
/// already owns playback).
#[derive(Component, Schema, Debug, Clone, PartialEq)]
#[require(Transform)]
#[schema(
    crate = "nara_reflect",
    id = "nara.Sprite3dSource",
    validate = Self::validate,
    version = 1,
    default,
    alias = "Sprite 3D",
    component_capabilities(scene, inspect, edit),
    field_capabilities(scene, inspect, edit)
)]
pub struct Sprite3dSource {
    #[schema(alias = "Image")]
    pub image: Option<AssetProductRef>,
    #[schema(alias = "Normal Map")]
    pub normal_map: Option<AssetProductRef>,
    #[schema(alias = "Flipbook")]
    pub flipbook: Option<AssetId>,
    #[schema(alias = "Flipbook Clip")]
    pub flipbook_clip: Option<String>,
    #[schema(alias = "Size")]
    pub size: Vec2,
    #[schema(alias = "Pivot")]
    pub pivot: Vec2,
    /// Optional UV rectangle `(min_u, min_v, width, height)` in `[0, 1]`.
    #[schema(alias = "UV Rect")]
    pub uv_rect: Option<Vec4>,
    #[schema(alias = "Trim Offset")]
    pub trim_offset: Vec2,
    #[schema(alias = "Flip X")]
    pub flip_x: bool,
    #[schema(alias = "Flip Y")]
    pub flip_y: bool,
    #[schema(alias = "Tint", color_srgb)]
    pub tint: Color,
    #[schema(alias = "Flash White", range = 0.0..=1.0)]
    pub flash_white: f32,
    #[schema(alias = "Outline Color", color_srgb)]
    pub outline_color: Color,
    #[schema(alias = "Outline Width Texels", range(min_inclusive = 0.0))]
    pub outline_width_texels: f32,
    #[schema(alias = "Alpha Cutoff", range = 0.0..=1.0)]
    pub alpha_cutoff: f32,
    #[schema(alias = "Facing Mode")]
    pub facing_mode: Sprite3dFacingModeSource,
    #[schema(alias = "Normal Bend", range = 0.0..=1.0)]
    pub normal_bend: f32,
    #[schema(alias = "Wrap Diffuse", range = 0.0..=1.0)]
    pub wrap_diffuse: f32,
    #[schema(alias = "Rim Color")]
    pub rim_color: LinearRgb,
    #[schema(alias = "Rim Strength", range(min_inclusive = 0.0))]
    pub rim_strength: f32,
    #[schema(alias = "Reactive Strength", range = 0.0..=1.0)]
    pub reactive_strength: f32,
    #[schema(alias = "Bloom Contribution", range = 0.0..=1.0)]
    pub bloom_contribution: f32,
    #[schema(alias = "Filter Mode")]
    pub filter_mode: Sprite3dFilterMode,
    #[schema(alias = "Shadow Policy")]
    pub shadow_policy: Sprite3dShadowPolicySource,
    #[schema(alias = "Cast Local Shadows")]
    pub cast_local_shadows: bool,
    #[schema(alias = "Receive Shadows")]
    pub receive_shadows: bool,
    #[schema(alias = "Directional Shadow Strength", range = 0.0..=1.0)]
    pub directional_shadow_strength: f32,
    #[schema(alias = "Min Diffuse Luminance", range(min_inclusive = 0.0))]
    pub min_diffuse_luminance: f32,
    #[schema(alias = "Max Diffuse Multiplier", range(min_inclusive = 0.0))]
    pub max_diffuse_multiplier: f32,
    #[schema(alias = "Double Sided")]
    pub double_sided: bool,
    #[schema(alias = "Sort Mode")]
    pub sort_mode: Sprite3dSortModeSource,
    #[schema(alias = "Sort Order")]
    pub sort_order: f32,
    #[schema(alias = "Occluded Silhouette")]
    pub occluded_silhouette: Option<Sprite3dOccludedSilhouetteSource>,
}

impl Default for Sprite3dSource {
    fn default() -> Self {
        Self {
            image: None,
            normal_map: None,
            flipbook: None,
            flipbook_clip: None,
            size: Vec2::ONE,
            pivot: Vec2::new(0.0, -0.5),
            uv_rect: None,
            trim_offset: Vec2::ZERO,
            flip_x: false,
            flip_y: false,
            tint: Color::WHITE,
            flash_white: 0.0,
            outline_color: Color {
                a: 0.0,
                ..Color::BLACK
            },
            outline_width_texels: 1.0,
            alpha_cutoff: 0.5,
            facing_mode: Sprite3dFacingModeSource::default(),
            normal_bend: 0.0,
            wrap_diffuse: 0.0,
            rim_color: LinearRgb::WHITE,
            rim_strength: 0.0,
            reactive_strength: 0.85,
            bloom_contribution: 1.0,
            filter_mode: Sprite3dFilterMode::SharpBilinear,
            shadow_policy: Sprite3dShadowPolicySource::default(),
            cast_local_shadows: true,
            receive_shadows: true,
            directional_shadow_strength: 1.0,
            min_diffuse_luminance: 0.0,
            max_diffuse_multiplier: 0.0,
            double_sided: true,
            sort_mode: Sprite3dSortModeSource::default(),
            sort_order: 0.0,
            occluded_silhouette: None,
        }
    }
}

impl Sprite3dSource {
    /// Returns the trimmed clip name when a flipbook asset is bound.
    #[must_use]
    pub fn resolved_flipbook_clip(&self) -> Option<&str> {
        self.flipbook?;
        self.flipbook_clip
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
    }

    pub fn validate(&self) -> Result<(), ComponentCodecError> {
        if !self.size.is_finite() || self.size.x <= 0.0 || self.size.y <= 0.0 {
            return Err(ComponentCodecError::invalid_field(
                "size",
                "positive finite 3D sprite dimensions",
            ));
        }
        if !self.pivot.is_finite() || !self.trim_offset.is_finite() {
            return Err(ComponentCodecError::invalid_field(
                "pivot",
                "finite pivot and trim offset",
            ));
        }
        if self.uv_rect.is_some_and(|r| !super::valid_uv_rect(r)) {
            return Err(ComponentCodecError::invalid_field(
                "uv_rect",
                "a positive UV rectangle within [0, 1]",
            ));
        }
        if self.flipbook.is_some()
            && self
                .flipbook_clip
                .as_deref()
                .is_none_or(|clip| clip.trim().is_empty())
        {
            return Err(ComponentCodecError::invalid_field(
                "flipbook_clip",
                "a non-empty clip name when flipbook is set",
            ));
        }
        if self.flipbook.is_none()
            && self
                .flipbook_clip
                .as_deref()
                .is_some_and(|clip| !clip.trim().is_empty())
        {
            return Err(ComponentCodecError::invalid_field(
                "flipbook",
                "a flipbook asset when flipbook_clip is set",
            ));
        }
        if let Sprite3dFacingModeSource::TiltedCylindrical { pitch_compensation } = self.facing_mode
            && (!pitch_compensation.is_finite() || !(0.0..=1.0).contains(&pitch_compensation))
        {
            return Err(ComponentCodecError::invalid_field(
                "facing_mode",
                "pitch_compensation in 0..=1",
            ));
        }
        if let Sprite3dShadowPolicySource::ShadowProxy { size, y_offset } = self.shadow_policy
            && (!size.is_finite() || size.x <= 0.0 || size.y <= 0.0 || !y_offset.is_finite())
        {
            return Err(ComponentCodecError::invalid_field(
                "shadow_policy",
                "positive finite ShadowProxy size and finite y_offset",
            ));
        }
        if let Sprite3dSortModeSource::FootY { bias } = self.sort_mode
            && !bias.is_finite()
        {
            return Err(ComponentCodecError::invalid_field(
                "sort_mode",
                "finite FootY sort bias",
            ));
        }
        if !self.bloom_contribution.is_finite() || !(0.0..=1.0).contains(&self.bloom_contribution) {
            return Err(ComponentCodecError::invalid_field(
                "bloom_contribution",
                "bloom_contribution in 0..=1",
            ));
        }
        if !self.directional_shadow_strength.is_finite()
            || !(0.0..=1.0).contains(&self.directional_shadow_strength)
        {
            return Err(ComponentCodecError::invalid_field(
                "directional_shadow_strength",
                "directional_shadow_strength in 0..=1",
            ));
        }
        if !self.min_diffuse_luminance.is_finite() || self.min_diffuse_luminance < 0.0 {
            return Err(ComponentCodecError::invalid_field(
                "min_diffuse_luminance",
                "non-negative finite min_diffuse_luminance",
            ));
        }
        if !self.max_diffuse_multiplier.is_finite() || self.max_diffuse_multiplier < 0.0 {
            return Err(ComponentCodecError::invalid_field(
                "max_diffuse_multiplier",
                "non-negative finite max_diffuse_multiplier",
            ));
        }
        if !self.sort_order.is_finite() {
            return Err(ComponentCodecError::invalid_field(
                "sort_order",
                "finite sort_order",
            ));
        }
        if let Some(sil) = self.occluded_silhouette
            && (!sil.strength.is_finite()
                || sil.strength < 0.0
                || !sil.min_depth_gap.is_finite()
                || sil.min_depth_gap < 0.0
                || !sil.outline_width_texels.is_finite()
                || sil.outline_width_texels < 0.0)
        {
            return Err(ComponentCodecError::invalid_field(
                "occluded_silhouette",
                "non-negative finite occluded silhouette parameters",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_reflect::Schema;

    #[test]
    fn sprite3d_source_schema_round_trips_and_validates() {
        let default = Sprite3dSource::default();
        default.validate().unwrap();
        let encoded = default.encode_component().unwrap();
        let decoded = Sprite3dSource::decode_component((&encoded).into()).unwrap();
        assert_eq!(decoded, default);

        for filter_mode in [
            Sprite3dFilterMode::Linear,
            Sprite3dFilterMode::SharpBilinear,
            Sprite3dFilterMode::Nearest,
        ] {
            let source = Sprite3dSource {
                filter_mode,
                bloom_contribution: 0.35,
                directional_shadow_strength: 0.6,
                min_diffuse_luminance: 0.15,
                max_diffuse_multiplier: 2.2,
                ..Default::default()
            };
            source.validate().unwrap();
            let encoded = source.encode_component().unwrap();
            let decoded = Sprite3dSource::decode_component((&encoded).into()).unwrap();
            assert_eq!(decoded, source);
        }

        for bad in [
            Sprite3dSource {
                directional_shadow_strength: -0.1,
                ..Default::default()
            },
            Sprite3dSource {
                directional_shadow_strength: 1.1,
                ..Default::default()
            },
            Sprite3dSource {
                min_diffuse_luminance: -0.05,
                ..Default::default()
            },
            Sprite3dSource {
                max_diffuse_multiplier: -0.5,
                ..Default::default()
            },
            Sprite3dSource {
                max_diffuse_multiplier: f32::NAN,
                ..Default::default()
            },
        ] {
            assert!(bad.validate().is_err());
        }

        let bad_bloom = Sprite3dSource {
            bloom_contribution: 1.5,
            ..Default::default()
        };
        assert!(bad_bloom.validate().is_err());

        let mut bad_clip = Sprite3dSource {
            flipbook: Some("0193f100-2222-7000-8000-000000000011".parse().unwrap()),
            flipbook_clip: None,
            ..Default::default()
        };
        assert!(bad_clip.validate().is_err());
        bad_clip.flipbook_clip = Some("idle".into());
        bad_clip.validate().unwrap();

        let bad_uv = Sprite3dSource {
            uv_rect: Some(Vec4::new(0.8, 0.0, 0.5, 1.0)),
            ..Default::default()
        };
        assert!(bad_uv.validate().is_err());
    }
}

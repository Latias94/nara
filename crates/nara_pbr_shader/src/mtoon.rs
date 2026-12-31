//! Native VRM 1.0 MToon 1.0 uniform parameter block (`MToonParams`) and Group 2 slot constants.

use core::mem::{align_of, offset_of, size_of};

use nara_asset_formats::BlendMode;
use nara_asset_formats::model::{
    AlphaMode, MToonDescriptor, MToonOutlineWidthMode, Material3dDescriptor, TextureBinding3d,
    TextureUvSet, UvTransform2d,
};
use nara_render_frame::{Pod, Zeroable};

/// Exact WGSL uniform byte size of [`MToonParams`].
pub const MTOON_PARAMS_SIZE: usize = 320;

/// Group 2 UV-mapped texture slot indices into `MToonParams::uv_offset_scale` and `uv_rotations`.
pub const MTOON_UV_SLOT_BASE: usize = 0;
pub const MTOON_UV_SLOT_SHADE: usize = 1;
pub const MTOON_UV_SLOT_NORMAL: usize = 2;
pub const MTOON_UV_SLOT_EMISSIVE: usize = 3;
pub const MTOON_UV_SLOT_RIM: usize = 4;
pub const MTOON_UV_SLOT_SHADING_SHIFT: usize = 5;
pub const MTOON_UV_SLOT_UV_ANIM_MASK: usize = 6;
pub const MTOON_UV_SLOT_OUTLINE_WIDTH: usize = 7;

/// Group 2 binding indices for [`crate::MaterialLayoutTier::MToon`].
pub const MTOON_BINDING_BASE_IMAGE: u32 = 0;
pub const MTOON_BINDING_BASE_SAMPLER: u32 = 1;
pub const MTOON_BINDING_SHADE_IMAGE: u32 = 2;
pub const MTOON_BINDING_SHADE_SAMPLER: u32 = 3;
pub const MTOON_BINDING_NORMAL_IMAGE: u32 = 4;
pub const MTOON_BINDING_NORMAL_SAMPLER: u32 = 5;
pub const MTOON_BINDING_EMISSIVE_IMAGE: u32 = 6;
pub const MTOON_BINDING_EMISSIVE_SAMPLER: u32 = 7;
pub const MTOON_BINDING_MATCAP_IMAGE: u32 = 8;
pub const MTOON_BINDING_MATCAP_SAMPLER: u32 = 9;
pub const MTOON_BINDING_RIM_IMAGE: u32 = 10;
pub const MTOON_BINDING_RIM_SAMPLER: u32 = 11;
pub const MTOON_BINDING_SHADING_SHIFT_IMAGE: u32 = 12;
pub const MTOON_BINDING_SHADING_SHIFT_SAMPLER: u32 = 13;
pub const MTOON_BINDING_UV_ANIM_MASK_IMAGE: u32 = 14;
pub const MTOON_BINDING_UV_ANIM_MASK_SAMPLER: u32 = 15;
/// Vertex-stage only bindings for inverted-hull outline extrusion (0 fragment slots).
pub const MTOON_BINDING_OUTLINE_WIDTH_IMAGE: u32 = 16;
pub const MTOON_BINDING_OUTLINE_WIDTH_SAMPLER: u32 = 17;
/// Vertex + Fragment uniform buffer binding for [`MToonParams`].
pub const MTOON_BINDING_PARAMS_UNIFORM: u32 = 18;

/// Bitflags stored in `MToonParams::flags[1]`.
pub const MTOON_FLAG_DERIVATIVE_TANGENT: u32 = 1 << 0;
pub const MTOON_FLAG_HAS_NORMAL_MAP: u32 = 1 << 1;
pub const MTOON_FLAG_NORMAL_TWO_CHANNEL: u32 = 1 << 2;
pub const MTOON_FLAG_HAS_MATCAP_TEX: u32 = 1 << 3;
pub const MTOON_FLAG_HAS_SHADING_SHIFT_TEX: u32 = 1 << 4;
pub const MTOON_FLAG_HAS_UV_ANIM_MASK_TEX: u32 = 1 << 5;
pub const MTOON_FLAG_HAS_OUTLINE_WIDTH_TEX: u32 = 1 << 6;

/// Bitflags stored in `MToonParams::flags[3]` (shared with `pbr::bindings`).
pub const MTOON_MATERIAL_BASE_PREMULTIPLIED: u32 = 2;
pub const MTOON_MATERIAL_USE_VERTEX_COLORS: u32 = 4;
pub const MTOON_MATERIAL_STRAIGHT_BLEND_OUTPUT: u32 = 8;
pub const MTOON_MATERIAL_SHARP_BILINEAR: u32 = 128;

/// GPU-ready 320-byte uniform block bound at `@group(2) @binding(18)` for native MToon shaders.
///
/// Every field is a 16-byte aligned 4-lane vector (`vec4<f32>` or `vec4<u32>`) matching
/// `shaders/mtoon/bindings.wesl::MToonParams` byte for byte under WebGPU `uniform` layout rules.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MToonParams {
    /// Linear RGBA `baseColorFactor`.
    pub base_color: [f32; 4],
    /// `rgb = shadeColorFactor`, `w = shadingShiftFactor`.
    pub shade_color_shift: [f32; 4],
    /// `x = shadingToonyFactor`, `y = shadingShiftTextureScale`, `z = giEqualizationFactor`, `w = alphaCutoff`.
    pub shading_params: [f32; 4],
    /// `rgb = emissiveFactor`, `w = normalScale`.
    pub emissive_normal: [f32; 4],
    /// `rgb = matcapFactor`, `w = 0.0`.
    pub matcap_color: [f32; 4],
    /// `rgb = parametricRimColorFactor`, `w = parametricRimFresnelPowerFactor`.
    pub rim_color_power: [f32; 4],
    /// `x = parametricRimLiftFactor`, `y = rimLightingMixFactor`, `z = outlineLightingMixFactor`, `w = outlineWidthFactor`.
    pub rim_outline_params: [f32; 4],
    /// `rgb = outlineColorFactor`, `w = 0.0`.
    pub outline_color: [f32; 4],
    /// `x = uvAnimScrollXSpeed`, `y = uvAnimScrollYSpeed`, `z = uvAnimRotationSpeed`, `w = 0.0`.
    pub uv_animation: [f32; 4],
    /// `[0] = uv1_mask`, `[1] = texture_and_tangent_flags`, `[2] = outline_mode_and_queue`, `[3] = material_flags`.
    pub flags: [u32; 4],
    /// Per-slot `(offset.x, offset.y, scale.x, scale.y)` for the 8 UV-mapped MToon slots.
    pub uv_offset_scale: [[f32; 4]; 8],
    /// Per-slot UV rotation angles in radians (`[0]` for slots `0..4`, `[1]` for slots `4..8`).
    pub uv_rotations: [[f32; 4]; 2],
}

const _: () = {
    assert!(size_of::<MToonParams>() == MTOON_PARAMS_SIZE);
    assert!(align_of::<MToonParams>() == 4);
    assert!(offset_of!(MToonParams, base_color) == 0);
    assert!(offset_of!(MToonParams, shade_color_shift) == 16);
    assert!(offset_of!(MToonParams, shading_params) == 32);
    assert!(offset_of!(MToonParams, emissive_normal) == 48);
    assert!(offset_of!(MToonParams, matcap_color) == 64);
    assert!(offset_of!(MToonParams, rim_color_power) == 80);
    assert!(offset_of!(MToonParams, rim_outline_params) == 96);
    assert!(offset_of!(MToonParams, outline_color) == 112);
    assert!(offset_of!(MToonParams, uv_animation) == 128);
    assert!(offset_of!(MToonParams, flags) == 144);
    assert!(offset_of!(MToonParams, uv_offset_scale) == 160);
    assert!(offset_of!(MToonParams, uv_rotations) == 288);
};

// SAFETY: `MToonParams` is `#[repr(C)]` and composed exclusively of tightly packed `[f32; 4]`,
// `[u32; 4]`, and `[[f32; 4]; N]` fields (all 4-byte aligned, total size 320 = sum of field sizes),
// verified by the compile-time layout assertions above, so it has no padding bytes and every bit
// pattern is valid.
unsafe impl Zeroable for MToonParams {}
// SAFETY: Same zero-padding, all-`Pod`-fields invariant proven by the compile-time assertions above.
unsafe impl Pod for MToonParams {}

impl Default for MToonParams {
    fn default() -> Self {
        Self::from_descriptor(&Material3dDescriptor::default())
    }
}

fn finite(value: f32, fallback: f32) -> f32 {
    if !value.is_finite() {
        fallback
    } else if value == 0.0 {
        0.0
    } else {
        value
    }
}

fn factor(value: f32) -> f32 {
    finite(value, 0.0).clamp(0.0, 1.0)
}

impl MToonParams {
    /// Packs a [`Material3dDescriptor`] (and its optional [`MToonDescriptor`]) into a GPU uniform.
    #[must_use]
    pub fn from_descriptor(descriptor: &Material3dDescriptor) -> Self {
        let default_mtoon = MToonDescriptor::default();
        let mtoon = descriptor.mtoon.as_deref().unwrap_or(&default_mtoon);

        // Normalize cutoff identically to the shader's `coverage_value(cutoff, 1.0)` contract.
        let cutoff = match descriptor.alpha_mode {
            AlphaMode::Mask { cutoff } => finite(cutoff, 1.0).clamp(0.0, 1.0),
            AlphaMode::Opaque | AlphaMode::Blend(_) => 0.0,
        };

        let uv_slots: [Option<&TextureBinding3d>; 8] = [
            descriptor.base_color_texture.as_ref(),
            mtoon.shade_color_texture.as_ref(),
            descriptor.normal_texture.as_ref(),
            descriptor.emissive_texture.as_ref(),
            mtoon.rim_texture.as_ref(),
            mtoon.shading_shift_texture.as_ref(),
            mtoon.uv_animation_mask_texture.as_ref(),
            mtoon.outline_width_texture.as_ref(),
        ];

        let uv_animation = [
            mtoon.uv_animation_scroll_x_speed,
            mtoon.uv_animation_scroll_y_speed,
            mtoon.uv_animation_rotation_speed,
            0.0,
        ]
        .map(|v| finite(v, 0.0));
        let mut uv1_mask = 0_u32;
        let mut uv_offset_scale = [[0.0, 0.0, 1.0, 1.0]; 8];
        let mut uv_rotations = [[0.0; 4]; 2];
        for (slot, binding) in uv_slots.into_iter().enumerate() {
            let Some(binding) = binding else { continue };
            if binding.uv_set == TextureUvSet::Uv1 {
                uv1_mask |= 1_u32 << slot;
            }
            let UvTransform2d {
                offset,
                scale,
                rotation,
            } = binding.uv_transform;
            uv_offset_scale[slot] = [
                finite(offset.x, 0.0),
                finite(offset.y, 0.0),
                finite(scale.x, 1.0),
                finite(scale.y, 1.0),
            ];
            uv_rotations[slot / 4][slot % 4] = finite(rotation, 0.0);
        }

        let has_uv_anim = uv_animation != [0.0; 4];
        let mut tex_flags = 0_u32;
        if let Some(normal) = descriptor.normal_texture.as_ref() {
            tex_flags |= MTOON_FLAG_HAS_NORMAL_MAP;
            if normal.uv_set == TextureUvSet::Uv1
                || uv_offset_scale[MTOON_UV_SLOT_NORMAL] != [0.0, 0.0, 1.0, 1.0]
                || uv_rotations[0][MTOON_UV_SLOT_NORMAL] != 0.0
                || uv_animation[2] != 0.0
                || (has_uv_anim && mtoon.uv_animation_mask_texture.is_some())
            {
                tex_flags |= MTOON_FLAG_DERIVATIVE_TANGENT;
            }
        }
        if mtoon.matcap_texture.is_some() {
            tex_flags |= MTOON_FLAG_HAS_MATCAP_TEX;
        }
        if mtoon.shading_shift_texture.is_some() {
            tex_flags |= MTOON_FLAG_HAS_SHADING_SHIFT_TEX;
        }
        if mtoon.uv_animation_mask_texture.is_some() {
            tex_flags |= MTOON_FLAG_HAS_UV_ANIM_MASK_TEX;
        }
        if mtoon.outline_width_texture.is_some() {
            tex_flags |= MTOON_FLAG_HAS_OUTLINE_WIDTH_TEX;
        }

        let outline_mode = match mtoon.outline_width_mode {
            MToonOutlineWidthMode::None => 0_u32,
            MToonOutlineWidthMode::WorldCoordinates => 1_u32,
            MToonOutlineWidthMode::ScreenCoordinates => 2_u32,
        };
        let queue_encoded = u32::from((mtoon.clamped_render_queue_offset() + 9) as u8);
        let outline_and_queue =
            outline_mode | (u32::from(mtoon.transparent_with_z_write) << 2) | (queue_encoded << 8);

        let mut material_flags = 0_u32;
        if descriptor
            .base_color_texture
            .as_ref()
            .is_some_and(|binding| binding.texture.target().is_some())
        {
            material_flags |= MTOON_MATERIAL_BASE_PREMULTIPLIED;
        }
        if descriptor.use_vertex_colors {
            material_flags |= MTOON_MATERIAL_USE_VERTEX_COLORS;
        }
        if descriptor.sharp_bilinear {
            material_flags |= MTOON_MATERIAL_SHARP_BILINEAR;
        }
        if matches!(
            descriptor.alpha_mode,
            AlphaMode::Blend(BlendMode::Straight | BlendMode::Additive)
        ) {
            material_flags |= MTOON_MATERIAL_STRAIGHT_BLEND_OUTPUT;
        }

        let base = descriptor.base_color;
        let nonneg_rgb = |c: nara_core::LinearRgb| c.to_array().map(|v| finite(v, 0.0).max(0.0));
        let shade = nonneg_rgb(mtoon.shade_color);
        let emissive = nonneg_rgb(descriptor.emissive);
        let matcap = nonneg_rgb(mtoon.matcap_color);
        let rim = nonneg_rgb(mtoon.parametric_rim_color);
        let outline = nonneg_rgb(mtoon.outline_color);

        Self {
            base_color: [base.r, base.g, base.b, base.a].map(factor),
            shade_color_shift: [
                shade[0],
                shade[1],
                shade[2],
                finite(mtoon.shading_shift, 0.0),
            ],
            shading_params: [
                factor(mtoon.shading_toony),
                finite(mtoon.shading_shift_scale, 1.0),
                factor(mtoon.gi_equalization),
                cutoff,
            ],
            emissive_normal: [
                emissive[0],
                emissive[1],
                emissive[2],
                finite(descriptor.normal_scale, 1.0),
            ],
            matcap_color: [matcap[0], matcap[1], matcap[2], 0.0],
            rim_color_power: [
                rim[0],
                rim[1],
                rim[2],
                finite(
                    mtoon.parametric_rim_fresnel_power,
                    default_mtoon.parametric_rim_fresnel_power,
                )
                .max(0.0),
            ],
            rim_outline_params: [
                finite(mtoon.parametric_rim_lift, 0.0),
                factor(mtoon.rim_lighting_mix),
                factor(mtoon.outline_lighting_mix),
                finite(mtoon.outline_width_factor, 0.0).max(0.0),
            ],
            outline_color: [outline[0], outline[1], outline[2], 0.0],
            uv_animation,
            flags: [uv1_mask, tex_flags, outline_and_queue, material_flags],
            uv_offset_scale,
            uv_rotations,
        }
    }

    /// Marks whether the bound normal map uses two-channel BC5/RG encoding whose Z component
    /// must be reconstructed in the shader (`z = sqrt(max(0, 1 - x^2 - y^2))`).
    #[must_use]
    pub const fn with_two_channel_normal(mut self, enabled: bool) -> Self {
        if enabled {
            self.flags[1] |= MTOON_FLAG_NORMAL_TWO_CHANNEL;
        } else {
            self.flags[1] &= !MTOON_FLAG_NORMAL_TWO_CHANNEL;
        }
        self
    }

    /// Marks whether the bound base color texture stores premultiplied alpha.
    #[must_use]
    pub const fn with_base_color_premultiplied(mut self, enabled: bool) -> Self {
        if enabled {
            self.flags[3] |= MTOON_MATERIAL_BASE_PREMULTIPLIED;
        } else {
            self.flags[3] &= !MTOON_MATERIAL_BASE_PREMULTIPLIED;
        }
        self
    }

    /// Serializes this uniform block into little-endian GPU bytes without unsafe callers.
    #[must_use]
    pub fn to_bytes(&self) -> [u8; MTOON_PARAMS_SIZE] {
        fn push_f4(out: &mut [u8; MTOON_PARAMS_SIZE], cursor: &mut usize, values: [f32; 4]) {
            for value in values {
                out[*cursor..*cursor + 4].copy_from_slice(&value.to_le_bytes());
                *cursor += 4;
            }
        }
        let mut out = [0_u8; MTOON_PARAMS_SIZE];
        let mut cursor = 0;
        push_f4(&mut out, &mut cursor, self.base_color);
        push_f4(&mut out, &mut cursor, self.shade_color_shift);
        push_f4(&mut out, &mut cursor, self.shading_params);
        push_f4(&mut out, &mut cursor, self.emissive_normal);
        push_f4(&mut out, &mut cursor, self.matcap_color);
        push_f4(&mut out, &mut cursor, self.rim_color_power);
        push_f4(&mut out, &mut cursor, self.rim_outline_params);
        push_f4(&mut out, &mut cursor, self.outline_color);
        push_f4(&mut out, &mut cursor, self.uv_animation);
        for value in self.flags {
            out[cursor..cursor + 4].copy_from_slice(&value.to_le_bytes());
            cursor += 4;
        }
        for row in self.uv_offset_scale {
            push_f4(&mut out, &mut cursor, row);
        }
        for row in self.uv_rotations {
            push_f4(&mut out, &mut cursor, row);
        }
        debug_assert_eq!(cursor, MTOON_PARAMS_SIZE);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_asset_core::AssetProductRef;
    use nara_asset_formats::{RenderImage2d, TextureRef, model::ShadingModel3d};

    fn sample_product_binding() -> TextureBinding3d {
        let mut raw = [0_u8; 32];
        raw[15] = 1;
        raw[31] = 7;
        TextureRef::product(AssetProductRef::from_bytes(raw).unwrap()).into()
    }

    #[test]
    fn sanitizes_every_float_lane_and_preserves_signed_uv_motion() {
        use nara_core::{Color, LinearRgb, Vec2};
        let invalid = LinearRgb::new(f32::NAN, -2.0, f32::INFINITY);
        let mut normal = sample_product_binding();
        normal.uv_transform.offset = Vec2::new(f32::NAN, -0.0);
        normal.uv_transform.scale = Vec2::new(f32::INFINITY, -1.0);
        normal.uv_transform.rotation = f32::NEG_INFINITY;
        let params = MToonParams::from_descriptor(&Material3dDescriptor {
            base_color: Color::rgba(-1.0, 3.0, f32::NAN, f32::INFINITY),
            emissive: LinearRgb::new(4.0, -1.0, f32::NEG_INFINITY),
            normal_scale: -1.0,
            normal_texture: Some(normal),
            mtoon: Some(Box::new(MToonDescriptor {
                shade_color: invalid,
                matcap_color: invalid,
                parametric_rim_color: invalid,
                outline_color: invalid,
                shading_shift: -3.0,
                shading_shift_scale: f32::NAN,
                shading_toony: 2.0,
                gi_equalization: -1.0,
                parametric_rim_fresnel_power: -4.0,
                parametric_rim_lift: 2.0,
                rim_lighting_mix: f32::NAN,
                outline_lighting_mix: 2.0,
                outline_width_factor: -0.2,
                uv_animation_scroll_x_speed: -2.0,
                uv_animation_scroll_y_speed: f32::NEG_INFINITY,
                uv_animation_rotation_speed: f32::NAN,
                ..Default::default()
            })),
            ..Default::default()
        });
        for (i, bytes) in params.to_bytes().as_chunks::<4>().0.iter().enumerate() {
            if !(36..40).contains(&i) {
                let value = f32::from_le_bytes(*bytes);
                assert!(value.is_finite(), "lane {i}");
                assert_ne!(value.to_bits(), (-0.0f32).to_bits());
            }
        }
        assert_eq!(params.base_color, [0.0, 1.0, 0.0, 0.0]);
        assert_eq!(params.emissive_normal, [4.0, 0.0, 0.0, -1.0]);
        assert_eq!(params.shade_color_shift, [0.0, 0.0, 0.0, -3.0]);
        assert_eq!(params.shading_params, [1.0, 1.0, 0.0, 0.0]);
        assert_eq!(params.rim_color_power, [0.0; 4]);
        assert_eq!(params.rim_outline_params, [2.0, 0.0, 1.0, 0.0]);
        assert_eq!(params.uv_animation, [-2.0, 0.0, 0.0, 0.0]);
        assert_eq!(
            params.uv_offset_scale[MTOON_UV_SLOT_NORMAL],
            [0.0, 0.0, 1.0, -1.0]
        );

        // Preserve valid HDR MToon colors and signed normal/shift/lift domains.
        let hdr = MToonParams::from_descriptor(&Material3dDescriptor {
            normal_scale: -1.5,
            mtoon: Some(Box::new(MToonDescriptor {
                shade_color: LinearRgb::new(1.5, 0.5, 2.0),
                matcap_color: LinearRgb::new(2.0, 1.0, 0.5),
                parametric_rim_color: LinearRgb::new(4.0, 0.25, 0.0),
                outline_color: LinearRgb::new(3.0, 2.5, 0.0),
                shading_shift: -2.0,
                parametric_rim_lift: -1.5,
                ..Default::default()
            })),
            ..Default::default()
        });
        assert_eq!(hdr.shade_color_shift, [1.5, 0.5, 2.0, -2.0]);
        assert_eq!(hdr.matcap_color, [2.0, 1.0, 0.5, 0.0]);
        assert_eq!(hdr.rim_color_power[..3], [4.0, 0.25, 0.0]);
        assert_eq!(hdr.outline_color, [3.0, 2.5, 0.0, 0.0]);
        assert_eq!(hdr.emissive_normal[3], -1.5);
        assert_eq!(hdr.rim_outline_params[0], -1.5);
    }

    #[test]
    fn blend_modes_set_straight_blend_output_flag_matching_pbr() {
        for (mode, expect_straight) in [
            (AlphaMode::Opaque, false),
            (AlphaMode::Mask { cutoff: 0.5 }, false),
            (AlphaMode::Blend(BlendMode::Premultiplied), false),
            (AlphaMode::Blend(BlendMode::Straight), true),
            (AlphaMode::Blend(BlendMode::Additive), true),
        ] {
            let params = MToonParams::from_descriptor(&Material3dDescriptor {
                shading_model: ShadingModel3d::MToon,
                alpha_mode: mode,
                ..Default::default()
            });
            let straight = (params.flags[3] & MTOON_MATERIAL_STRAIGHT_BLEND_OUTPUT) != 0;
            assert_eq!(straight, expect_straight, "mode={mode:?}");

            // Simulate blended_color -> nara_blend_output -> GPU BlendState for alpha in {0, 0.5, 1}.
            for alpha in [0.0_f32, 0.5, 1.0] {
                let shaded_rgb = 1.0_f32;
                let premul = shaded_rgb * alpha;
                let out_rgb = if straight && alpha > 0.0 {
                    premul / alpha
                } else {
                    premul
                };
                // Straight & Additive hardware blend multiplies output RGB by SrcAlpha;
                // Premultiplied uses BlendFactor::One.
                let final_src_contribution = if straight { out_rgb * alpha } else { out_rgb };
                assert!(
                    (final_src_contribution - alpha).abs() < 1e-6,
                    "mode={mode:?} alpha={alpha} got {final_src_contribution}"
                );
            }
        }
    }

    #[test]
    fn premultiplied_render_target_and_bc5_normal_flags_are_supported() {
        let target_binding = TextureBinding3d::from(TextureRef::render_target(
            RenderImage2d::allocate_handle().unwrap(),
        ));
        let params = MToonParams::from_descriptor(&Material3dDescriptor {
            shading_model: ShadingModel3d::MToon,
            base_color_texture: Some(target_binding),
            normal_texture: Some(sample_product_binding()),
            ..Default::default()
        });
        assert_ne!(params.flags[3] & MTOON_MATERIAL_BASE_PREMULTIPLIED, 0);
        assert_ne!(params.flags[1] & MTOON_FLAG_HAS_NORMAL_MAP, 0);
        assert_eq!(params.flags[1] & MTOON_FLAG_NORMAL_TWO_CHANNEL, 0);

        let bc5 = params.with_two_channel_normal(true);
        assert_ne!(bc5.flags[1] & MTOON_FLAG_NORMAL_TWO_CHANNEL, 0);
        let cleared = bc5
            .with_two_channel_normal(false)
            .with_base_color_premultiplied(false);
        assert_eq!(cleared.flags[1] & MTOON_FLAG_NORMAL_TWO_CHANNEL, 0);
        assert_eq!(cleared.flags[3] & MTOON_MATERIAL_BASE_PREMULTIPLIED, 0);
    }

    #[test]
    fn mask_cutoff_normalization_and_rotating_uv_animation_derivative_tangent() {
        let clamped = MToonParams::from_descriptor(&Material3dDescriptor {
            shading_model: ShadingModel3d::MToon,
            alpha_mode: AlphaMode::Mask { cutoff: 1.25 },
            normal_texture: Some(sample_product_binding()),
            mtoon: Some(Box::new(MToonDescriptor {
                uv_animation_rotation_speed: 1.5,
                ..Default::default()
            })),
            ..Default::default()
        });
        assert_eq!(clamped.shading_params[3], 1.0);
        assert_ne!(clamped.flags[1] & MTOON_FLAG_DERIVATIVE_TANGENT, 0);

        let nan_cutoff = MToonParams::from_descriptor(&Material3dDescriptor {
            shading_model: ShadingModel3d::MToon,
            alpha_mode: AlphaMode::Mask { cutoff: f32::NAN },
            ..Default::default()
        });
        assert_eq!(nan_cutoff.shading_params[3], 1.0);
    }

    #[test]
    fn six_axis_gi_equalization_eliminates_even_order_procedural_sky_bias() {
        // Reproduces the procedural sky formula in shaders/pbr/ibl.wesl with zenith=ground=1, horizon=0.
        let diffuse_env = |n: [f32; 3]| -> f32 {
            let y = n[1];
            let even = 1.0_f32;
            let p2 = 0.5 * (3.0 * y * y - 1.0);
            (even * (0.5 + 0.15625 * p2)).max(0.0)
        };
        assert!((diffuse_env([0.0, 1.0, 0.0]) - 0.65625).abs() < 1e-6);
        assert!((diffuse_env([1.0, 0.0, 0.0]) - 0.421875).abs() < 1e-6);

        let axes = [
            [1.0, 0.0, 0.0],
            [-1.0, 0.0, 0.0],
            [0.0, 1.0, 0.0],
            [0.0, -1.0, 0.0],
            [0.0, 0.0, 1.0],
            [0.0, 0.0, -1.0],
        ];
        let uniform_avg: f32 = axes.into_iter().map(diffuse_env).sum::<f32>() / 6.0;
        assert!((uniform_avg - 0.5).abs() < 1e-6);
    }

    #[test]
    fn matcap_camera_basis_is_continuous_across_world_up_pole_and_follows_roll() {
        use nara_core::Vec3;

        let matcap_uv = |cam_right: Vec3, cam_up: Vec3, v: Vec3, n: Vec3| -> [f32; 2] {
            let up_proj = cam_up - v * cam_up.dot(v);
            let view_up = if up_proj.length_squared() > 1e-10 {
                up_proj.normalize()
            } else {
                v.cross(cam_right).normalize_or(cam_up)
            };
            let view_right = view_up.cross(v).normalize_or(cam_right);
            [view_right.dot(n) * 0.5 + 0.5, 0.5 - view_up.dot(n) * 0.5]
        };

        // Top-down camera: forward = -Y, right = +X, up = -Z. Sweeping v across +Y pole stays continuous.
        let cam_right = Vec3::X;
        let cam_up = Vec3::NEG_Z;
        let n = Vec3::Z;
        let uv_pos = matcap_uv(cam_right, cam_up, Vec3::new(1e-4, 1.0, 0.0).normalize(), n);
        let uv_neg = matcap_uv(cam_right, cam_up, Vec3::new(-1e-4, 1.0, 0.0).normalize(), n);
        assert!((uv_pos[0] - uv_neg[0]).abs() < 1e-3);
        assert!((uv_pos[1] - uv_neg[1]).abs() < 1e-3);

        // Rolling camera 90 degrees CCW around -Z changes MatCap U/V cleanly.
        let uv_level = matcap_uv(Vec3::X, Vec3::Y, Vec3::Z, Vec3::X);
        let uv_rolled = matcap_uv(Vec3::Y, Vec3::NEG_X, Vec3::Z, Vec3::X);
        assert!((uv_level[0] - 1.0).abs() < 1e-6 && (uv_level[1] - 0.5).abs() < 1e-6);
        assert!((uv_rolled[0] - 0.5).abs() < 1e-6 && (uv_rolled[1] - 1.0).abs() < 1e-6);
    }

    #[test]
    fn screen_coordinates_outline_stays_strictly_proportional_at_all_distances() {
        // Matches shaders/mtoon/mesh.wesl ScreenCoordinates clip-space extrusion formula.
        let aspect = 16.0_f32 / 9.0;
        let width = 0.01_f32; // 1% of screen height (= 0.02 NDC vertically)
        for clip_w in [1.0_f32, 50.0, 500.0] {
            // Vertical screen normal: NDC Y shift after perspective divide must equal 2 * width.
            let vert_clip_dy = (2.0 * width) * clip_w;
            let vert_ndc_dy = vert_clip_dy / clip_w;
            assert!((vert_ndc_dy - 0.02).abs() < 1e-6, "clip_w={clip_w}");
            // Horizontal screen normal: NDC X shift equals (2 * width / aspect), matching 1% of screen height in pixels.
            let horiz_clip_dx = (2.0 * width / aspect) * clip_w;
            let horiz_ndc_dx = horiz_clip_dx / clip_w;
            assert!(
                (horiz_ndc_dx * aspect - 0.02).abs() < 1e-6,
                "clip_w={clip_w}"
            );
        }
    }
}

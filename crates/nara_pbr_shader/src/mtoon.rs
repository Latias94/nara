//! Native VRM 1.0 MToon 1.0 uniform parameter block (`MToonParams`) and Group 2 slot constants.

use core::mem::{align_of, offset_of, size_of};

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

impl MToonParams {
    /// Packs a [`Material3dDescriptor`] (and its optional [`MToonDescriptor`]) into a GPU uniform.
    #[must_use]
    pub fn from_descriptor(descriptor: &Material3dDescriptor) -> Self {
        let default_mtoon = MToonDescriptor::default();
        let mtoon = descriptor.mtoon.as_deref().unwrap_or(&default_mtoon);

        let cutoff = match descriptor.alpha_mode {
            AlphaMode::Mask { cutoff } => cutoff,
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
            uv_offset_scale[slot] = [offset.x, offset.y, scale.x, scale.y];
            uv_rotations[slot / 4][slot % 4] = rotation;
        }

        let mut tex_flags = 0_u32;
        if let Some(normal) = descriptor.normal_texture.as_ref() {
            tex_flags |= MTOON_FLAG_HAS_NORMAL_MAP;
            if normal.uv_set == TextureUvSet::Uv1 || normal.uv_transform != UvTransform2d::IDENTITY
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
        if descriptor.use_vertex_colors {
            material_flags |= MTOON_MATERIAL_USE_VERTEX_COLORS;
        }
        if descriptor.sharp_bilinear {
            material_flags |= MTOON_MATERIAL_SHARP_BILINEAR;
        }

        let base = descriptor.base_color;
        let shade = mtoon.shade_color.to_array();
        let emissive = descriptor.emissive.to_array();
        let matcap = mtoon.matcap_color.to_array();
        let rim = mtoon.parametric_rim_color.to_array();
        let outline = mtoon.outline_color.to_array();

        Self {
            base_color: [base.r, base.g, base.b, base.a],
            shade_color_shift: [shade[0], shade[1], shade[2], mtoon.shading_shift],
            shading_params: [
                mtoon.shading_toony,
                mtoon.shading_shift_scale,
                mtoon.gi_equalization,
                cutoff,
            ],
            emissive_normal: [
                emissive[0],
                emissive[1],
                emissive[2],
                descriptor.normal_scale,
            ],
            matcap_color: [matcap[0], matcap[1], matcap[2], 0.0],
            rim_color_power: [rim[0], rim[1], rim[2], mtoon.parametric_rim_fresnel_power],
            rim_outline_params: [
                mtoon.parametric_rim_lift,
                mtoon.rim_lighting_mix,
                mtoon.outline_lighting_mix,
                mtoon.outline_width_factor,
            ],
            outline_color: [outline[0], outline[1], outline[2], 0.0],
            uv_animation: [
                mtoon.uv_animation_scroll_x_speed,
                mtoon.uv_animation_scroll_y_speed,
                mtoon.uv_animation_rotation_speed,
                0.0,
            ],
            flags: [uv1_mask, tex_flags, outline_and_queue, material_flags],
            uv_offset_scale,
            uv_rotations,
        }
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

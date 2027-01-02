//! Storage buffer layouts and packing of per-instance transforms and appearance.

use super::*;

pub(super) const REFLECTED_TRANSFORM: u32 = 1 << 1;
pub(super) const REFLECTED_SKIN: u32 = 1 << 3;
pub(super) const NO_DECAL_RECEIVER: u32 = 1 << 6;
pub(super) const NO_SHADOW_RECEIVER: u32 = 1 << 4;
pub(super) const USES_SCENE_COLOR: u32 = 1 << 5;
// Bit 6 belongs to decal exclusion. Bits 10..11 belong to tactical cutaway receivers.
// Bits 16..31 hold the occlusion loss.
const DRAW_LOD_SHIFT: u32 = 7;
pub(super) const DRAW_IS_IMPOSTOR: u32 = 1 << 9;
pub(super) const CUTAWAY_FLOOR_RECEIVER: u32 = 1 << 10;
pub(super) const CUTAWAY_SIGHTLINE_RECEIVER: u32 = 1 << 11;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(in crate::gpu) struct DrawData {
    // Position transform stores three rows with the last row implicitly (0, 0, 0, 1).
    pub(super) world_from_local_rows: [[f32; 4]; 3],
    // Inverse-transpose columns in xyz and the position translation residual in w.
    pub(super) local_from_world_rows: [[f32; 4]; 3],
    pub(in crate::gpu) skin_offset: u32,
    pub(in crate::gpu) skin_count: u32,
    pub(super) surface_index: u32,
    pub(super) flags: u32,
    // The fourth lane stores the signed LOD dither threshold.
    pub(in crate::gpu) morph: [u32; 4],
    pub(in crate::gpu) lightmap_uv_rect: [f32; 4],
    pub(in crate::gpu) lightmap_meta: [u32; 3],
    pub(super) outline_color: u32,
    pub(in crate::gpu) shadowmask_lights: [[u32; 4]; 4],
    pub(super) xray_params: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(in crate::gpu) struct DrawAppearance {
    pub(in crate::gpu) custom: [u32; 4],
    pub(in crate::gpu) instance_color: [f32; 4],
}

impl PartialEq for DrawAppearance {
    fn eq(&self, other: &Self) -> bool {
        self.custom == other.custom
            && self.instance_color.map(f32::to_bits) == other.instance_color.map(f32::to_bits)
    }
}

impl DrawAppearance {
    pub(super) fn new(custom: Vec4, color: Vec4) -> Self {
        Self {
            custom: custom.to_array().map(f32::to_bits),
            instance_color: color.to_array(),
        }
    }
}

impl DrawData {
    pub(super) fn lod_flags(variant: Variant) -> u32 {
        let level = match variant {
            Variant::Authored => 0,
            Variant::Level(level) | Variant::Dithered(_, level) => level.min(3) as u32,
        };
        level << DRAW_LOD_SHIFT
    }

    pub(in crate::gpu) fn skin_flags(self) -> u32 {
        self.flags & REFLECTED_SKIN
    }

    pub(in crate::gpu) fn bake_deformation(&mut self) {
        self.skin_count = 0;
        self.morph[2] = 0;
        self.flags &= !REFLECTED_SKIN;
    }

    #[cfg(test)]
    pub(in crate::gpu) fn lod_debug_bits(self) -> u32 {
        (self.flags >> DRAW_LOD_SHIFT) & 7
    }

    #[cfg(test)]
    pub(in crate::gpu) fn occlusion_loss(self) -> u16 {
        (self.flags >> 16) as u16
    }

    pub(super) fn translation_low(&self) -> Vec3 {
        Vec3::from_array(self.local_from_world_rows.map(|column| column[3]))
    }

    pub(in crate::gpu) fn lod_fade(self) -> f32 {
        f32::from_bits(self.morph[3])
    }

    pub(in crate::gpu) fn from_transform(
        transform: Affine3A,
        translation_low: Vec3,
    ) -> Option<Self> {
        let model = Mat4::from(transform);
        let determinant = model.determinant();
        if !transform.translation.is_finite() || !determinant.is_finite() || determinant == 0.0 {
            return None;
        }
        let mut normal = model.inverse().transpose();
        normal.x_axis.w = translation_low.x;
        normal.y_axis.w = translation_low.y;
        normal.z_axis.w = translation_low.z;
        normal.is_finite().then(|| Self {
            world_from_local_rows: *model
                .transpose()
                .to_cols_array_2d()
                .first_chunk()
                .expect("three affine rows"),
            local_from_world_rows: *normal
                .to_cols_array_2d()
                .first_chunk()
                .expect("three affine rows"),
            flags: u32::from(determinant < 0.0) * REFLECTED_TRANSFORM,
            ..Self::zeroed()
        })
    }
}

pub(in crate::gpu) fn pack_outline_color(color: Color) -> u32 {
    let bytes = [color.r, color.g, color.b, color.a]
        .map(|value| (value.clamp(0.0, 1.0) * 255.0).round() as u8);
    if bytes[3] == 0 {
        0
    } else {
        u32::from_le_bytes(bytes)
    }
}

pub(in crate::gpu) fn pack_xray_params(
    silhouette: nara_render_data_3d::OccludedSilhouette3d,
) -> [u32; 4] {
    let color = pack_outline_color(silhouette.color);
    let rim = ((silhouette.rim_power.clamp(0.5, 16.0) / 16.0) * 65535.0).round() as u32;
    let fill = (silhouette.fill_opacity.clamp(0.0, 1.0) * 65535.0).round() as u32;
    [color, (rim & 0xffff) | ((fill & 0xffff) << 16), 0, 0]
}

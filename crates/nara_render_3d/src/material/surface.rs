use nara_ecs::Component;
use nara_render_data::surface_packing::SurfaceData;

/// Optional stock surface controls. Attach alongside [`crate::StandardMaterial`]
/// to vary a shared material asset per mesh without duplicating its textures.
#[derive(Clone, Copy, Debug, Default, Component, PartialEq)]
pub struct StandardMaterial3d {
    /// Procedural microstructure frequency per base UV tile.
    pub detail_uv_scale: f32,
    /// Albedo contrast in [0, 1].
    pub detail_albedo_strength: f32,
    /// Additive roughness variation in [0, 1].
    pub detail_roughness_strength: f32,
    /// Normal perturbation in [0, 1].
    pub detail_normal_strength: f32,
    /// World-space repetitions per unit. Zero keeps the authored UVs.
    pub triplanar_scale: f32,
    /// Axis blend exponent, clamped to [1, 32]. Zero selects 4.
    pub triplanar_sharpness: f32,
}

impl StandardMaterial3d {
    pub(crate) fn key(self) -> [u32; 6] {
        fn positive(x: f32) -> f32 {
            if x.is_finite() && x > 0.0 { x } else { 0.0 }
        }
        let mut fields = [0.0; 6];
        let strengths = [
            self.detail_albedo_strength,
            self.detail_roughness_strength,
            self.detail_normal_strength,
        ]
        .map(|x| positive(x).min(1.0));
        if positive(self.detail_uv_scale) > 0.0 && strengths != [0.0; 3] {
            fields[0] = self.detail_uv_scale;
            fields[1..4].copy_from_slice(&strengths);
        }
        if positive(self.triplanar_scale) > 0.0 {
            fields[4] = self.triplanar_scale;
            let sharpness = positive(self.triplanar_sharpness);
            fields[5] = if sharpness == 0.0 {
                4.0
            } else {
                sharpness.clamp(1.0, 32.0)
            };
        }
        fields.map(f32::to_bits)
    }
}

/// SurfaceData v1 has ten vec4 fields followed by fifteen pairs of affine UV rows.
/// Only xyz participate in the transform. Keep the row stride and scalar atlas intact.
pub(crate) fn pack_surface(mut surface: SurfaceData, fields: [u32; 6]) -> SurfaceData {
    const _: () = assert!(size_of::<SurfaceData>() == 960);
    let rows: &mut [[u32; 4]] = bytemuck::cast_slice_mut(std::slice::from_mut(&mut surface));
    rows[5][3] |= (u32::from(fields[0] != 0) << 4) | (u32::from(fields[4] != 0) << 5);
    for (row, bits) in rows[10..16].iter_mut().zip(fields) {
        row[3] = bits;
    }
    surface
}

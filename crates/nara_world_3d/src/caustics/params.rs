use bytemuck::{Pod, Zeroable};

use crate::hydrology::MAX_WATER_EXCLUSIONS;

pub const CAUSTIC_SLICE_DEPTHS: [f32; 4] = [0.75, 2.25, 6.75, 20.25];
pub const CAUSTIC_TILE_SIZE_M: f32 = 24.0;

#[repr(C, align(16))]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct CausticsComputeUniform {
    /// `[res, fft_enabled, ocean_resolution, unused]`
    pub(super) config: [u32; 4],
    /// `[tile_size_m, inv_tile_size_m, gerstner_amp, gerstner_freq]`
    pub(super) tile_gerstner: [f32; 4],
    pub(super) slice_depths: [f32; 4],
    /// Water-local `[sun_toward_x, sun_toward_y, sun_toward_z, penumbra_scatter_rad]`
    pub(super) sun_dir: [f32; 4],
    /// `[harmonic0, harmonic1, harmonic2, 0.5 / ocean_resolution]` (exact integer repeat counts per tile)
    pub(super) patches: [f32; 4],
    /// Water-anchored cascade UV phases for cascades 0..2
    pub(super) band_phase: [[f32; 4]; 3],
    /// Gerstner 3-octave phases reduced mod `2π` in `f64`
    pub(super) gerstner_phase: [f32; 4],
    /// `[0, 0, 0, 0]` (fixed water-local origin for zero tile-snap drift)
    pub(super) tile_origin: [f32; 4],
}

#[repr(C, align(16))]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct CausticsProjectUniform {
    pub(super) clip_to_relative: [[f32; 4]; 4],
    pub(super) region: nara_render_core::gpu::RegionUniform,
    /// `[tile_phase_u, tile_phase_v, inv_tile_size_x, inv_tile_size_z]` (f64-reduced periodic UV phase + scale)
    pub(super) caustics_bounds: [f32; 4],
    pub(super) slice_depths: [f32; 4],
    /// `[strength, dispersion_scale, exposure, max_depth_fade]`
    pub(super) water_params: [f32; 4],
    /// `[sigma_abs_r, sigma_abs_g, sigma_abs_b, exclusion_count_f32]`
    pub(super) absorption: [f32; 4],
    /// World-space `[sun_toward_x, sun_toward_y, sun_toward_z, is_finite_water]`
    pub(super) sun_toward: [f32; 4],
    /// Orthonormal water-metric `[refracted_x, refracted_y, refracted_z, world_meters_per_local_y]`
    pub(super) refracted_light_local: [f32; 4],
    /// Orthonormal world-space `[refracted_x, refracted_y, refracted_z, inv_neg_cos_t]`
    pub(super) refracted_light_world: [f32; 4],
    /// Source directional light travel direction `[dx, dy, dz, 0.0]` matching `lights[i].direction_outer.xyz`
    pub(super) light_direction: [f32; 4],
    pub(super) cloud_bounds: [f32; 4],
    pub(super) cloud_direction: [f32; 4],
    /// Finite water half-extents in water-local XZ: `[half_x, half_z, 0.0, 0.0]`
    pub(super) water_half_extents: [f32; 4],
    /// 3×4 affine matrix mapping camera-relative world position into water-local space (3 rows).
    pub(super) water_local_from_rel: [[f32; 4]; 3],
    /// Packed inverse transforms matching `WaterUniform` exclusion layout
    /// (3 rows + shape/extents row + 2 analytic hull profile rows = 96 B each).
    pub(super) exclusions: [[[f32; 4]; 6]; MAX_WATER_EXCLUSIONS],
}

const _: () = {
    use std::mem::offset_of;
    assert!(size_of::<CausticsComputeUniform>() == 160);
    assert!(offset_of!(CausticsComputeUniform, tile_gerstner) == 16);
    assert!(offset_of!(CausticsComputeUniform, slice_depths) == 32);
    assert!(offset_of!(CausticsComputeUniform, sun_dir) == 48);
    assert!(offset_of!(CausticsComputeUniform, patches) == 64);
    assert!(offset_of!(CausticsComputeUniform, band_phase) == 80);
    assert!(offset_of!(CausticsComputeUniform, gerstner_phase) == 128);
    assert!(offset_of!(CausticsComputeUniform, tile_origin) == 144);

    assert!(size_of::<CausticsProjectUniform>() == 320 + 96 * MAX_WATER_EXCLUSIONS);
    assert!(offset_of!(CausticsProjectUniform, region) == 64);
    assert!(offset_of!(CausticsProjectUniform, caustics_bounds) == 96);
    assert!(offset_of!(CausticsProjectUniform, slice_depths) == 112);
    assert!(offset_of!(CausticsProjectUniform, water_params) == 128);
    assert!(offset_of!(CausticsProjectUniform, absorption) == 144);
    assert!(offset_of!(CausticsProjectUniform, sun_toward) == 160);
    assert!(offset_of!(CausticsProjectUniform, refracted_light_local) == 176);
    assert!(offset_of!(CausticsProjectUniform, refracted_light_world) == 192);
    assert!(offset_of!(CausticsProjectUniform, light_direction) == 208);
    assert!(offset_of!(CausticsProjectUniform, cloud_bounds) == 224);
    assert!(offset_of!(CausticsProjectUniform, cloud_direction) == 240);
    assert!(offset_of!(CausticsProjectUniform, water_half_extents) == 256);
    assert!(offset_of!(CausticsProjectUniform, water_local_from_rel) == 272);
    assert!(offset_of!(CausticsProjectUniform, exclusions) == 320);
};

/// Exact-sum integer bilinear weights mirroring `splat_bilinear` in `water_caustics.wesl`.
#[must_use]
pub fn exact_bilinear_weights(fx: f32, fy: f32, total_weight: u32) -> [u32; 4] {
    let fx = fx.clamp(0.0, 1.0);
    let fy = fy.clamp(0.0, 1.0);
    let wx1 = (fx * total_weight as f32 + 0.5).floor() as u32;
    let wx0 = total_weight - wx1;
    let w01 = (fy * wx0 as f32 + 0.5).floor() as u32;
    let w00 = wx0 - w01;
    let w11 = (fy * wx1 as f32 + 0.5).floor() as u32;
    let w10 = wx1 - w11;
    [w00, w10, w01, w11]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_sum_256u_bilinear_weights_always_conserve_flux() {
        for total in [64u32, 256u32] {
            for ix in 0..=100 {
                let fx = ix as f32 / 100.0;
                for iy in 0..=100 {
                    let fy = iy as f32 / 100.0;
                    let w = exact_bilinear_weights(fx, fy, total);
                    assert_eq!(w.iter().sum::<u32>(), total, "fx={fx} fy={fy} w={w:?}");
                }
            }
            for &edge in &[0.0f32, 1.0, 0.5, 1e-7, 1.0 - 1e-7, 0.33333334, 0.6666667] {
                let w = exact_bilinear_weights(edge, 1.0 - edge, total);
                assert_eq!(w.iter().sum::<u32>(), total);
            }
        }
    }

    #[test]
    fn caustics_uniform_abi_matches_compiled_wgsl() {
        let module =
            naga::front::wgsl::parse_str(crate::shader::builtin::WATER_CAUSTICS()).unwrap();
        let check_struct = |name: &str, expected_size: usize| {
            let ty = module
                .types
                .iter()
                .find(|(_, t)| t.name.as_deref() == Some(name))
                .expect(name);
            let naga::TypeInner::Struct { span, .. } = ty.1.inner else {
                panic!("expected struct {name}");
            };
            assert_eq!(span as usize, expected_size, "{name} byte size");
        };
        check_struct(
            "CausticsComputeUniform",
            size_of::<CausticsComputeUniform>(),
        );
        check_struct(
            "CausticsProjectUniform",
            size_of::<CausticsProjectUniform>(),
        );
    }

    #[test]
    fn fft_packed_slope_sign_focuses_photons_under_wave_crest() {
        // P1-2: Verify fft_ocean.wesl's packed slope `s = cross_n.xz / cross_n.y` reconstructs
        // normal `(+s.x, 1, +s.y)` and focuses vertical sunlight underneath a cosine wave crest
        // `h(x) = A * cos(k * x)` (crest at x = 0, troughs at x = ±pi/k).
        use nara_core::Vec3;
        let refract = |i: Vec3, n: Vec3, eta: f32| -> Vec3 {
            let ndi = n.dot(i);
            let k = 1.0 - eta * eta * (1.0 - ndi * ndi);
            eta * i - (eta * ndi + k.sqrt()) * n
        };
        let incident = Vec3::NEG_Y;
        let eta = 0.75f32;
        // At x > 0 (right flank of crest at x = 0): dh/dx < 0.
        let dh_dx_right = -0.35f32;
        let cross_n_right = Vec3::new(0.0, 0.0, 1.0).cross(Vec3::new(1.0, dh_dx_right, 0.0));
        let s_right = cross_n_right.x / cross_n_right.y; // = -dh/dx = +0.35
        let n_right = Vec3::new(s_right, 1.0, 0.0).normalize();
        let refr_right = refract(incident, n_right, eta);
        assert!(
            refr_right.x < 0.0,
            "right flank of crest must refract left (toward x=0 crest), got {refr_right:?}"
        );
        // At x < 0 (left flank of crest at x = 0): dh/dx > 0.
        let dh_dx_left = 0.35f32;
        let cross_n_left = Vec3::new(0.0, 0.0, 1.0).cross(Vec3::new(1.0, dh_dx_left, 0.0));
        let s_left = cross_n_left.x / cross_n_left.y; // = -dh/dx = -0.35
        let n_left = Vec3::new(s_left, 1.0, 0.0).normalize();
        let refr_left = refract(incident, n_left, eta);
        assert!(
            refr_left.x > 0.0,
            "left flank of crest must refract right (toward x=0 crest), got {refr_left:?}"
        );
    }
}

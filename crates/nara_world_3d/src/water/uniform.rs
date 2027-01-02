use super::*;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct PixelWater {
    pub(super) density: f32,
    pub(super) specular_steps: u32,
    pub(super) grid_phase: [f32; 2],
}

impl PixelWater {
    pub(super) fn new(water: Water3d, origin: [f64; 3]) -> Self {
        let density = finite(water.pixel_ripple_texels_per_meter, 0.0);
        let density = if density > 0.0 {
            density.clamp(1e-6, 1e6)
        } else {
            0.0
        };
        // Keep only the fractional texel at the raster origin, even after a world rebase.
        let grid_phase =
            [origin[0], origin[2]].map(|axis| (axis * f64::from(density)).rem_euclid(1.0) as f32);
        Self {
            density,
            specular_steps: water.specular_steps,
            grid_phase,
        }
    }
}

#[test]
fn pixel_pond_packs_world_grid_phase_and_specular_steps() {
    let pond = WaterPreset3d::PixelPond.water();
    let pixel = PixelWater::new(pond, [1.03125, 0.0, -0.03125]);
    assert_eq!(
        bytemuck::cast::<_, [u32; 4]>(pixel),
        [8.0_f32.to_bits(), 3, 0.25_f32.to_bits(), 0.75_f32.to_bits()]
    );
    for density in [0.0, -1.0, f32::NAN, f32::INFINITY] {
        let water = Water3d::default().with_pixel_ripple_texels_per_meter(density);
        assert_eq!(
            bytemuck::cast::<_, [u32; 4]>(PixelWater::new(water, [1.0; 3])),
            [0; 4]
        );
    }
}

#[repr(C, align(16))]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct WaterUniform {
    pub(super) relative_from_local: [[f32; 4]; 4],
    pub(super) normal_from_local: [[f32; 4]; 3],
    pub(super) world_normal_to_view: [[f32; 4]; 3],
    pub(super) region: nara_render_core::gpu::RegionUniform,
    pub(super) attachment: [f32; 4],
    pub(super) geometry: [f32; 4],
    pub(super) phase: [f32; 4],
    pub(super) band_phase: [[f32; 4]; 3],
    pub(super) ring_anchors: [[f32; 4]; CLIPMAP_RINGS as usize],
    pub(super) shore_phase: [f32; 4],
    pub(super) caustic_phase: [f32; 4],
    pub(super) detail_phase: [f32; 4],
    pub(super) shallow: [f32; 4],
    pub(super) deep: [f32; 4],
    pub(super) absorption: [f32; 4],
    pub(super) foam: [f32; 4],
    pub(super) optical: [f32; 4],
    pub(super) subsurface: [f32; 4],
    pub(super) ocean: [f32; 4],
    pub(super) wave: [f32; 4],
    pub(super) clipmap: [f32; 4],
    pub(super) foam_region: [f32; 4],
    pub(super) control: [u32; 4],
    pub(super) reflection: [f32; 4],
    pub(super) sky_horizon: [f32; 4],
    pub(super) sky_zenith: [f32; 4],
    pub(super) cloud_shadow_bounds: [f32; 4],
    pub(super) cloud_shadow_direction: [f32; 4],
    pub(super) hydrology: [f32; 4],
    pub(super) origin_count: [f32; 4],
    pub(super) custom_params: [f32; 4],
    pub(super) pixel: PixelWater,
    pub(super) wind_tile: [f32; 4],
    pub(super) wake_region: [f32; 4],
    pub(super) terrain_height_uv: [f32; 4],
    pub(super) terrain_height_meta: [f32; 4],
    pub(super) exclusions: [[[f32; 4]; 6]; MAX_WATER_EXCLUSIONS],
    pub(super) jitter_pixels: [f32; 4],
    pub(super) planar_region: nara_render_core::gpu::RegionUniform,
}

const _: () = {
    use std::mem::offset_of;

    assert!(size_of::<PixelWater>() == 16);
    assert!(offset_of!(WaterUniform, pixel) == 800);
    assert!(offset_of!(WaterUniform, wind_tile) == 816);
    assert!(offset_of!(WaterUniform, wake_region) == 832);
    assert!(offset_of!(WaterUniform, terrain_height_uv) == 848);
    assert!(offset_of!(WaterUniform, terrain_height_meta) == 864);
    assert!(offset_of!(WaterUniform, exclusions) == 880);
    assert!(size_of::<WaterUniform>() == 928 + 96 * MAX_WATER_EXCLUSIONS);
    assert!(size_of::<WaterUniform>() <= 16 * 1024);
    assert!(offset_of!(WaterUniform, relative_from_local) == 0);
    assert!(offset_of!(WaterUniform, normal_from_local) == 64);
    assert!(offset_of!(WaterUniform, world_normal_to_view) == 112);
    assert!(offset_of!(WaterUniform, region) == 160);
    assert!(offset_of!(WaterUniform, attachment) == 192);
    assert!(offset_of!(WaterUniform, geometry) == 208);
    assert!(offset_of!(WaterUniform, phase) == 224);
    assert!(offset_of!(WaterUniform, band_phase) == 240);
    assert!(offset_of!(WaterUniform, ring_anchors) == 288);
    assert!(offset_of!(WaterUniform, shore_phase) == 448);
    assert!(offset_of!(WaterUniform, caustic_phase) == 464);
    assert!(offset_of!(WaterUniform, detail_phase) == 480);
    assert!(offset_of!(WaterUniform, shallow) == 496);
    assert!(offset_of!(WaterUniform, deep) == 512);
    assert!(offset_of!(WaterUniform, absorption) == 528);
    assert!(offset_of!(WaterUniform, foam) == 544);
    assert!(offset_of!(WaterUniform, optical) == 560);
    assert!(offset_of!(WaterUniform, subsurface) == 576);
    assert!(offset_of!(WaterUniform, ocean) == 592);
    assert!(offset_of!(WaterUniform, wave) == 608);
    assert!(offset_of!(WaterUniform, clipmap) == 624);
    assert!(offset_of!(WaterUniform, foam_region) == 640);
    assert!(offset_of!(WaterUniform, control) == 656);
    assert!(offset_of!(WaterUniform, reflection) == 672);
    assert!(offset_of!(WaterUniform, sky_horizon) == 688);
    assert!(offset_of!(WaterUniform, sky_zenith) == 704);
    assert!(offset_of!(WaterUniform, cloud_shadow_bounds) == 720);
    assert!(offset_of!(WaterUniform, cloud_shadow_direction) == 736);
};

impl WaterUniform {
    pub(super) fn pack_exclusions(
        &mut self,
        exclusions: &Exclusions,
        origin: Vec3,
        layers: nara_render_data::RenderLayers,
        scratch: &mut Vec<(f64, Entity, usize)>,
    ) -> WorldBudgetCount3d {
        scratch.clear();
        for (index, &(entity, volume, inverse, world_from_local)) in
            exclusions.active.iter().enumerate()
        {
            if !volume.render_layers.intersects(layers) {
                continue;
            }
            let dist_sq = exclusion_distance_sq(&volume, inverse, world_from_local, origin);
            scratch.push((dist_sq, entity, index));
        }
        let submitted = scratch.len();
        let cmp = |a: &(f64, Entity, usize), b: &(f64, Entity, usize)| {
            a.0.total_cmp(&b.0)
                .then_with(|| a.1.index().cmp(&b.1.index()))
        };
        if submitted > MAX_WATER_EXCLUSIONS {
            scratch.select_nth_unstable_by(MAX_WATER_EXCLUSIONS, cmp);
            scratch.truncate(MAX_WATER_EXCLUSIONS);
        }
        scratch.sort_unstable_by(cmp);
        let mut count = 0;
        for &(_, _, index) in scratch.iter() {
            let (_, volume, inverse, _) = exclusions.active[index];
            let mut relative = Mat4::from(inverse).as_dmat4();
            relative.w_axis = relative * origin.as_dvec3().extend(1.0);
            let mat_rows = relative.as_mat4().transpose().to_cols_array_2d();
            let mut rows = [[0.0_f32; 4]; 6];
            rows[0] = mat_rows[0];
            rows[1] = mat_rows[1];
            rows[2] = mat_rows[2];
            let half = volume.half_extents().expect("active volume");
            match volume.shape {
                crate::WaterExclusionShape3d::Box { .. } => {
                    rows[3] = half.extend(0.0).to_array();
                }
                crate::WaterExclusionShape3d::Cylinder { .. } => {
                    rows[3] = half.extend(1.0).to_array();
                }
                crate::WaterExclusionShape3d::Hull {
                    half_length,
                    half_beam,
                    keel_y,
                    deck_y,
                    bow_power,
                    stern_power,
                    transom_ratio,
                    wall_inset,
                } => {
                    rows[3] = half.extend(2.0).to_array();
                    rows[4] = [half_length, half_beam, keel_y, deck_y];
                    rows[5] = [bow_power, stern_power, transom_ratio, wall_inset];
                }
            }
            self.exclusions[count] = rows;
            count += 1;
        }
        self.origin_count[3] = count as f32;
        WorldBudgetCount3d::new(submitted, count)
    }
}

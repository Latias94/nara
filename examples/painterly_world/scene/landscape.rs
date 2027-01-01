//! Valley height and material grids, grass, and the pond.

use crate::DemoResult;
use nara::{asset::AssetSlot, prelude::*};
use std::{f32::consts::TAU, sync::Arc};

const FIELD_SAMPLES: usize = 193;
const FIELD_SIZE: f32 = 220.0;
pub(super) const POND: Vec2 = Vec2::new(4.9, -4.8);
pub(super) const POND_RADII: Vec2 = Vec2::new(8.2, 12.5);
pub(super) const WATER_LEVEL: f32 = -0.13;
pub(super) const CAFE: Vec2 = Vec2::new(10.1, -17.3);

fn falloff(start: f32, end: f32, x: f32) -> f32 {
    let f = ((x - start) / (end - start)).clamp(0.0, 1.0);
    f * f * (3.0 - 2.0 * f)
}

pub(super) fn lane_x(z: f32) -> f32 {
    -5.9 + 3.25 * (0.077 * (z + 3.0)).sin() + 1.24 * (0.129 * z + 0.48).sin()
}

fn pond_radius(p: Vec2) -> f32 {
    let normalized = (p - POND) / POND_RADII;
    let irregularity = 1.0 + 0.07 * (p.y * 0.43).sin() + 0.047 * (p.x * 0.85 + p.y * 0.26).cos();
    normalized.length() * irregularity
}

// Both sampling grids must span the same world-space interval, including the endpoints.
fn grid_coordinate(index: usize, samples: usize) -> f32 {
    (index as f32 / (samples - 1) as f32 - 0.5) * FIELD_SIZE
}

fn landforms(p: Vec2) -> (f32, [u8; 4]) {
    let x = p.x;
    let z = p.y;
    let pond = pond_radius(p);
    let lane_offset = x - lane_x(z);
    let rise = ((lane_offset + 2.0 * (z * 0.13).sin()).abs() - 11.0).max(0.0);
    let hillside = 17.0 * falloff(0.0, 51.0, rise) * (0.90 + 0.17 * (z * 0.091 + 0.4).sin());
    let terrace = hillside / 2.15;
    let riser = terrace.fract();
    let flat = 0.57 + 0.15 * (z * 0.15).cos() + 0.24 * (z * 0.05 + x * 0.11).sin();
    let distant_ridge = falloff(26.0, 88.0, -z)
        * (12.5 + 4.0 * (x * 0.078).sin() + 2.7 * (x * 0.16 + z * 0.051).cos());
    let upland = flat + 2.15 * (terrace.floor() + falloff(0.37, 0.86, riser)) + distant_ridge;
    let basin = -1.60 + 1.81 * pond.min(1.18).powi(2);
    let bank_blend = falloff(0.88, 1.20, pond);
    let height = basin + (upland - basin) * bank_blend;

    let turnout = 1.0
        - falloff(
            2.1,
            3.5,
            (p - Vec2::new(CAFE.x - 1.6, CAFE.y + 2.7)).length(),
        );
    let winding_lane = 1.0 - falloff(1.26, 2.15, lane_offset.abs());
    let road = winding_lane.max(turnout) * falloff(0.86, 1.07, pond);
    let stone = (falloff(0.32, 0.56, riser)
        * (1.0 - falloff(0.73, 0.94, riser))
        * falloff(1.0, 4.4, hillside)
        * 0.48
        + (1.0 - falloff(0.79, 1.09, pond)) * 0.72)
        * (1.0 - road);
    let moss =
        (0.13 + 0.54 * falloff(0.9, 7.0, hillside)) * (0.83 + 0.17 * (x * 0.56 - z * 0.49).sin());
    let grasses = (1.0 - road - stone).max(0.0);
    let splat = [road, grasses * (1.0 - moss), grasses * moss, stone]
        .map(|value| (value * 255.0).round() as u8);
    (height, splat)
}

pub(super) fn heightfield() -> DemoResult<Heightfield3dAsset> {
    let size = Vec2::splat(FIELD_SIZE);
    let mut heights = Vec::with_capacity(FIELD_SAMPLES * FIELD_SAMPLES);
    let mut splats = Vec::with_capacity(heights.capacity());
    let grid = |i| grid_coordinate(i, FIELD_SAMPLES);
    for row in 0..FIELD_SAMPLES {
        for column in 0..FIELD_SAMPLES {
            let (height, splat) = landforms(Vec2::new(grid(column), grid(row)));
            heights.push(height);
            splats.push(splat);
        }
    }
    Ok(
        Heightfield3dAsset::new(FIELD_SAMPLES, FIELD_SAMPLES, size, 1.0, heights.into())?
            .with_splat_weights(splats)?,
    )
}

pub(super) fn ground(field: &Heightfield3dAsset, x: f32, z: f32) -> Vec3 {
    Vec3::new(
        x,
        field
            .sample_height(x, z)
            .expect("authored coordinates inside the valley"),
        z,
    )
}

pub(super) fn spawn_landscape(
    world: &mut World,
    field: &Arc<Heightfield3dAsset>,
) -> DemoResult<()> {
    const SPLAT_SAMPLES: u32 = 181;
    let coord = |i| grid_coordinate(i as usize, SPLAT_SAMPLES as usize);
    let splat = TerrainMaterialSplat3d::try_new(
        SPLAT_SAMPLES,
        SPLAT_SAMPLES,
        (0..SPLAT_SAMPLES * SPLAT_SAMPLES).map(|i| TerrainSplatTexel3d {
            indices: [0, 1, 2, 3],
            weights: landforms(Vec2::new(
                coord(i % SPLAT_SAMPLES),
                coord(i / SPLAT_SAMPLES),
            ))
            .1,
        }),
    )?;
    // The terrain shader samples albedo at both detail and macro scales.
    let meadow = ground_texture(ImageColorSpace::Srgb, |u, v| {
        let patches = (u + 1.4 * v.sin()).sin() * (2.0 * v + u.cos()).cos();
        let tone = (242.0 + 13.0 * patches).round() as u8;
        [tone, tone, tone, 255]
    })?;
    let cliff = ground_texture(ImageColorSpace::Srgb, |u, v| {
        let strata = (2.0 * v + 0.6 * u.sin()).sin() * 0.6 + (3.0 * u - v).cos() * 0.4;
        let grain = (5.0 * u + 4.0 * v).sin() * (6.0 * v - 3.0 * u).cos();
        let tone = (234.0 + 12.0 * strata + 7.0 * grain).round() as u8;
        [tone, tone, tone, 255]
    })?;
    let relief = ground_texture(ImageColorSpace::Linear, |u, v| {
        let grain = 0.5 + 0.5 * (u * 5.0 + v * 3.0).sin() * (u * 2.0 - v * 3.0).cos();
        [
            (237.0 + 18.0 * grain).round() as u8,
            (225.0 + 26.0 * grain).round() as u8,
            (90.0 + 54.0 * grain).round() as u8,
            255,
        ]
    })?;
    let layers = [
        (0xc9ac7d, 2.1, None),
        (0x4f982c, 1.1, Some(meadow.clone())),
        (0x659839, 1.5, Some(meadow)),
        (0xa38161, 1.9, Some(cliff)),
    ]
    .map(|(hex, uv_scale, albedo_texture)| TerrainLayer3d {
        base_color: Color::from_hex(hex),
        albedo_texture,
        ao_roughness_height_texture: Some(relief.clone()),
        uv_scale,
        triplanar_cliff_weight: 0.0,
        ..Default::default()
    });
    let mut terrain = Terrain3d::new(field.clone()).with_material_set(TerrainMaterialSet3d {
        layers: layers.into(),
        height_blend_sharpness: 1.0,
        splat: Some(splat),
    });
    terrain.settings.slope_layer = Some(3);
    terrain.settings.slope_start = 0.07;
    terrain.settings.slope_end = 0.26;
    terrain.settings.steep_triplanar_start = 0.18;
    terrain.settings.steep_triplanar_end = 0.48;
    terrain.settings.macro_uv_scale = 0.015;
    terrain.settings.macro_blend_strength = 0.20;
    terrain.settings.far_shadow_steps = 12;
    terrain.settings.far_shadow_max_distance = 220.0;
    terrain.settings.lod_rings = 5;
    terrain.settings.ring_grid_resolution = 96;
    let terrain = world
        .spawn((Name::new("Terraced heightfield"), terrain))
        .id();

    let mut grass = FoliageField3d::new(field.clone()).with_terrain(terrain);
    grass.settings.splat_channel = Some(1);
    grass.settings.splat_threshold = 0.29;
    grass.settings.max_blades = 190_000;
    grass.settings.spacing = 0.29;
    grass.settings.view_distance = 74.0;
    grass.settings.lod_distance = 31.0;
    grass.settings.min_elevation = WATER_LEVEL + 0.05;
    grass.settings.max_slope_cos = 0.75;
    grass.settings.blade_width = 0.051;
    grass.settings.blade_height_min = 0.16;
    grass.settings.blade_height_max = 0.54;
    grass.settings.root_color = Color::from_hex(0x42782a);
    grass.settings.tip_color = Color::from_hex(0xa2d64a);
    grass.settings.dry_tip_color = Color::from_hex(0xe0cc66);
    grass.settings.subsurface_color = Color::from_hex(0xcfe15e);
    grass.settings.use_world_wind = true;
    grass.settings.wind_strength = 0.36;
    grass.settings.seed = 8_619;
    world.spawn((Name::new("Wind-swept spring grass"), grass));

    world.spawn((
        Name::new("Willow pond"),
        Transform::from_translation(Vec3::new(POND.x, WATER_LEVEL, POND.y)),
        Water3d {
            size: POND_RADII * 2.36,
            subdivisions: 96,
            wave_model: WaterWaveModel::Gerstner,
            wave_amplitude: 0.022,
            wave_frequency: 1.73,
            wave_speed: 0.71,
            use_world_wind: true,
            shallow_color: Color::rgb(0.045, 0.29, 0.18),
            deep_color: Color::rgb(0.010, 0.076, 0.083),
            absorption: Vec3::new(1.1, 0.34, 0.37),
            subsurface_color: Color::rgb(0.073, 0.37, 0.23),
            foam_color: Color::from_hex(0xcadfc0),
            foam_depth: 0.21,
            refraction_strength: 0.017,
            roughness: 0.16,
            ..Default::default()
        },
    ));
    Ok(())
}

fn ground_texture(
    color_space: ImageColorSpace,
    texel: impl Fn(f32, f32) -> [u8; 4],
) -> DemoResult<AssetSlot<ImageAsset>> {
    const SIZE: u32 = 32;
    let pixels = (0..SIZE * SIZE)
        .flat_map(|i| {
            let u = TAU * (i % SIZE) as f32 / SIZE as f32;
            let v = TAU * (i / SIZE) as f32 / SIZE as f32;
            texel(u, v)
        })
        .collect::<Vec<_>>();
    Ok(AssetSlot::inline(ImageAsset::new(
        ImageExtent::new(SIZE, SIZE),
        ImageFormat::Rgba8,
        color_space,
        pixels,
    )?))
}

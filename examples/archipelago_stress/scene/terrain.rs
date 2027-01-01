//! Heightfield, splat weights, terrain collider and wind-driven grass.

use super::smooth;
use crate::DemoResult;
use nara::{asset::AssetSlot, prelude::*};
use std::{f32::consts::TAU, sync::Arc};

const GRID: usize = 257;
pub(super) const ISLAND_SIZE: f32 = 320.0;
pub(super) const LIGHTHOUSE: Vec2 = Vec2::new(-63.0, 17.0);

// A wide southern headland gives way to a thin north spit. The concave shore faces east.
const SPINE: [(f32, f32, f32, f32); 10] = [
    (64.0, 55.0, 17.0, 9.0),
    (40.0, 64.0, 24.0, 13.0),
    (4.0, 65.0, 27.0, 14.0),
    (-33.0, 54.0, 29.0, 21.0),
    (-60.0, 31.0, 28.0, 21.0),
    (-70.0, 4.0, 28.0, 24.0),
    (-64.0, -29.0, 26.0, 20.0),
    (-45.0, -50.0, 24.0, 17.0),
    (-20.0, -58.0, 20.0, 13.0),
    (8.0, -52.0, 15.0, 7.0),
];

const STACKS: [(f32, f32, f32, f32, f32); 5] = [
    (15.5, -27.5, 5.4, 7.2, 9.6),
    (24.0, -33.0, 6.8, 6.6, 13.4),
    (31.5, -27.0, 4.4, 4.5, 6.8),
    (38.0, -43.0, 7.4, 5.2, 9.8),
    (45.0, -50.0, 4.5, 4.4, 5.8),
];

fn terrain_height(x: f32, z: f32) -> f32 {
    let p = Vec2::new(x + 2.1 * (z * 0.104).sin(), z + 1.9 * (x * 0.152).cos());
    let shelf = Vec2::new((x + 2.0) / 74.0, (z - 9.0) / 66.0);
    let seabed = -14.0 + 6.7 * (-(shelf.length_squared() * 1.7)).exp();
    let mut land = -14.0_f32;
    for span in SPINE.windows(2) {
        let [(ax, az, aw, ah), (bx, bz, bw, bh)] = [span[0], span[1]];
        let start = Vec2::new(ax, az);
        let segment = Vec2::new(bx, bz) - start;
        let t = ((p - start).dot(segment) / segment.length_squared()).clamp(0.0, 1.0);
        let distance = p.distance(start + t * segment);
        let width = aw + t * (bw - aw);
        let crest = ah + t * (bh - ah);
        land = land.max(-14.0 + (crest + 14.0) * (-(distance / width).powi(2)).exp());
    }
    // Shelve the inner shore above and below the waterline, leaving the far ridges steep.
    let beach = 0.73 * (1.0 - smooth(2.5, 13.0, land.abs()));
    land *= 1.0 - beach;
    let buttress = Vec2::new(1.6 * (z * 0.39).sin(), 1.1 * (x * 0.30).sin());
    let crest = (p + buttress - LIGHTHOUSE) / Vec2::new(12.7, 14.8);
    let bluff = (-(crest.x.powi(4) + crest.y.powi(4))).exp();
    let strata =
        1.85 * (z * 0.73 + (x * 0.38).sin()).sin() * (0.35 + 0.65 * smooth(-0.4, 0.6, crest.x));
    let hills = 1.35 * (x * 0.109 + z * 0.047).sin() * (z * 0.188).cos()
        + 0.38 * (x * 0.41 + z * 0.31).sin() * (z * 0.54).cos();
    land += (22.3 + strata) * bluff + hills * smooth(-1.5, 7.0, land);
    let rock_terrace = (p - Vec2::new(-48.0, 23.0)) / Vec2::new(13.4, 14.0);
    land += 5.3 * (-rock_terrace.length_squared() * 1.22).exp();

    // Two irregular sandbanks flank the navigable lagoon. The sea stacks share the northern reef.
    let reef = (p - Vec2::new(26.0, -22.0)) / Vec2::new(32.0, 15.0);
    let sandbank = (p - Vec2::new(36.0, 14.0)) / Vec2::new(21.5, 12.8);
    let ripples = 0.36 * (0.30 * x + 0.38 * z).sin();
    let shoal = seabed
        + ((8.15 + ripples) * (-reef.length_squared()).exp())
            .max((8.35 + ripples) * (-sandbank.length_squared()).exp());
    let mut height = land.max(shoal);
    for (sx, sz, rx, rz, summit) in STACKS {
        let from_stack = (p - Vec2::new(sx, sz)) / Vec2::new(rx, rz);
        let strata = (0.9 * z + 0.44 * x).sin() * 0.58 + (0.89 * x).sin() * 0.40;
        // Narrow basalt columns emerge steeply from the common reef shelf.
        let profile = (-from_stack.length_squared().powf(1.45)).exp();
        height = height.max(seabed + (summit - seabed + strata) * profile);
    }
    (height.min(40.0) + 14.0) * (1.0 - smooth(141.0, ISLAND_SIZE * 0.5, x.abs().max(z.abs())))
        - 14.0
}

pub(super) fn build_heightfield() -> Result<Heightfield3dAsset, HeightfieldError> {
    let field =
        Heightfield3dAsset::from_fn(GRID, GRID, Vec2::splat(ISLAND_SIZE), 1.0, terrain_height)?;
    let step = ISLAND_SIZE / (GRID - 1) as f32;
    let mut layers = Vec::with_capacity(GRID * GRID);
    for j in 0..GRID {
        for i in 0..GRID {
            let x = i as f32 * step - 0.5 * ISLAND_SIZE;
            let z = j as f32 * step - 0.5 * ISLAND_SIZE;
            let y = field.heights()[j * GRID + i];
            let grade = field.sample_normal(x, z).unwrap_or(Vec3::Y).y;
            let patches = (x * 0.21 + (z * 0.14).sin()).sin() * (z * 0.19).cos();
            let highland = smooth(15.0, 33.0, y + 3.0 * patches) * 0.85;
            let reef = (-((x - 26.0) / 38.0).powi(2) - ((z + 27.0) / 23.0).powi(2)).exp();
            let rock = (1.0 - smooth(0.57, 0.89, grade)) * smooth(-1.0, 5.0, y);
            let rock = rock.max(reef * smooth(-3.5, 1.4, y) * (0.68 + 0.25 * patches));
            let green = smooth(1.0, 4.5, y + 0.74 * patches);
            let sand = (1.0 - green) * (1.0 - rock);
            let meadow = green * (1.0 - highland) * (1.0 - rock);
            let earth = green * highland * (1.0 - rock);
            layers.push([sand, meadow, earth, rock].map(|weight| (weight * 255.0).round() as u8));
        }
    }
    field.with_splat_weights(layers)
}

// Triplanar and macro sampling both need an albedo map. Share a seamless grain tile
// across the splat layers, each sampled at its own detail scale.
fn ground_grain() -> DemoResult<AssetSlot<ImageAsset>> {
    const SIZE: u32 = 32;
    let pixels = (0..SIZE * SIZE)
        .flat_map(|i| {
            let u = TAU * (i % SIZE) as f32 / SIZE as f32;
            let v = TAU * (i / SIZE) as f32 / SIZE as f32;
            let patches = (u + 1.4 * (2.0 * v).sin()).sin() * (v - u).cos();
            let grain = (5.0 * u + 3.0 * v).sin() * (7.0 * v - 2.0 * u).cos();
            let value = (239.0 + 10.0 * patches + 6.0 * grain).round() as u8;
            [value, value, value, 255]
        })
        .collect();
    Ok(AssetSlot::inline(ImageAsset::new(
        ImageExtent::new(SIZE, SIZE),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        pixels,
    )?))
}

pub(super) fn spawn_terrain(
    world: &mut World,
    field: &Arc<Heightfield3dAsset>,
) -> DemoResult<Entity> {
    let mut terrain = Terrain3d::new(Arc::clone(field));
    let grain = ground_grain()?;
    terrain.settings.layers = [
        (Color::rgb(0.77, 0.55, 0.28), 0.92, 0.95),
        (Color::rgb(0.062, 0.225, 0.026), 0.89, 0.48),
        (Color::rgb(0.13, 0.165, 0.063), 0.96, 0.64),
        (Color::rgb(0.070, 0.064, 0.059), 0.87, 1.42),
    ]
    .map(|(base_color, roughness, uv_scale)| TerrainLayer3d {
        base_color,
        roughness,
        uv_scale,
        albedo_texture: Some(grain.clone()),
        // Let the terrain-wide steep interval control the entire transition.
        triplanar_cliff_weight: 0.0,
        ..Default::default()
    })
    .to_vec();
    terrain.settings.slope_layer = Some(3);
    terrain.settings.slope_start = 0.20;
    terrain.settings.slope_end = 0.56;
    terrain.settings.steep_triplanar_start = 0.24;
    terrain.settings.steep_triplanar_end = 0.54;
    terrain.settings.macro_uv_scale = 0.012;
    terrain.settings.macro_blend_strength = 0.22;
    terrain.settings.far_shadow_steps = 12;
    terrain.settings.far_shadow_max_distance = ISLAND_SIZE;
    terrain.settings.ring_grid_resolution = if cfg!(target_arch = "wasm32") {
        RenderQualityTier::Medium.terrain_ring_resolution()
    } else {
        128
    };
    terrain.settings.lod_rings = 4;

    let grass = FoliageField3d {
        settings: nara::world3d::FoliageSettings3d {
            max_blades: 262_144,
            view_distance: 140.0,
            lod_distance: 114.0,
            spacing: 0.145,
            blade_width: 0.041,
            blade_height_min: 0.24,
            blade_height_max: 0.68,
            min_elevation: 1.2,
            splat_channel: Some(1),
            splat_threshold: 0.43,
            max_slope_cos: 0.76,
            use_world_wind: true,
            wind_strength: 0.35,
            root_color: Color::rgb(0.021, 0.093, 0.028),
            tip_color: Color::rgb(0.19, 0.45, 0.066),
            dry_tip_color: Color::rgb(0.49, 0.42, 0.15),
            subsurface_color: Color::rgb(0.28, 0.44, 0.079),
            seed: 187,
            ..Default::default()
        },
        ..FoliageField3d::new(Arc::clone(field))
    };
    #[cfg(target_arch = "wasm32")]
    let grass = {
        let mut grass = grass;
        let tier = RenderQualityTier::Medium;
        let dist_scale = tier.foliage_distance_scale();
        let density_scale = tier.foliage_density_scale().max(0.1);
        grass.settings.max_blades = ((grass.settings.max_blades as f32) * density_scale)
            .round()
            .max(1024.0) as u32;
        grass.settings.spacing /= density_scale.sqrt();
        grass.settings.view_distance *= dist_scale;
        grass.settings.lod_distance *= dist_scale;
        grass
    };
    Ok(world
        .spawn((
            Name::new("Crescent island and reef"),
            terrain,
            TerrainCollider3d,
            RigidBody3d::Static,
            grass,
        ))
        .id())
}

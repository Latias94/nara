use std::{error::Error, sync::Arc};

use nara::{
    asset::model::{Material3dAsset, Material3dDescriptor, MeshAsset},
    prelude::*,
    render_wgpu::{BloomMode, BloomSettings},
    render3d::geometry,
    world3d::{
        FoliageField3d, Heightfield3dAsset, InteractorShape3d, OceanSpectrumConfig, Terrain3d,
        TerrainLayer3d, VolumetricClouds3d, Water3d, WaterWaveModel, WorldInteractor3d,
    },
};

use super::web::{Boat, SUNLIT_HOURS, Walker, camera_pose};

pub(super) fn populate(world: &mut World) -> Result<(Entity, Entity), Box<dyn Error>> {
    let left = cameras(world);
    world.insert_resource(ShadowConfig3d {
        shadow_distance: 90.0,
        cascade_resolution: 512,
        local_shadow_budget: 8,
        local_shadow_resolution: 128,
        ..Default::default()
    });
    world.spawn(WorldWind3d {
        speed: 11.0,
        noise_scale: 22.0,
        ..Default::default()
    });
    terrain(world)?;
    world.spawn(Water3d {
        size: Vec2::splat(200.0),
        subdivisions: 96,
        infinite_ocean: true,
        use_world_wind: true,
        wave_model: WaterWaveModel::FftSpectrum(OceanSpectrumConfig {
            resolution: 256,
            patch_size: 48.0,
            amplitude_scale: 1.8,
            foam_threshold: 0.16,
            seed: 17,
            ..Default::default()
        }),
        shallow_color: Color::rgb(0.038, 0.42, 0.28),
        deep_color: Color::rgb(0.007, 0.065, 0.115),
        foam_depth: 0.6,
        foam_decay_rate: 0.85,
        ssr_strength: 0.7,
        ..Default::default()
    });
    let emitter = props(world, left)?;
    Ok((left, emitter))
}

fn cameras(world: &mut World) -> Entity {
    world.spawn((
        DayNightSunLight,
        DirectionalLight {
            shadows_enabled: true,
            ..Default::default()
        },
    ));
    world.spawn((DayNightMoonLight, DirectionalLight::default()));
    world.spawn(AmbientLight::default());
    world.spawn(VolumetricClouds3d {
        base_altitude: 94.0,
        layer_thickness: 75.0,
        coverage: 0.66,
        cloud_scale: 0.004,
        weather_scale: 0.0006,
        shadow_extent: 280.0,
        // Keep cloud raymarching and reprojection at the full physical viewport resolution.
        resolution_scale: 1.0,
        ray_steps: 64,
        light_steps: 12,
        ..Default::default()
    });
    let [left, _] = [true, false].map(|left| {
        let x = if left { 0.0 } else { 0.5 };
        let viewport = NormalizedViewport::from_edges(x, 0.0, x + 0.5, 1.0).unwrap();
        world
            .spawn((
                Camera::pbr_3d()
                    .with_order(i32::from(!left))
                    .with_normalized_viewport(viewport)
                    .try_with_projection(CameraProjection::Perspective {
                        fov_y: 50.0_f32.to_radians(),
                        near: 0.1,
                        far: None,
                    })
                    .expect("valid coastal perspective"),
                camera_pose(0, left),
                AtmosphericSky3d {
                    ibl_update_interval_frames: 20,
                    ..AtmosphericSky3d::CLEAR
                },
                DayNightCycle3d {
                    time_of_day_hours: SUNLIT_HOURS,
                    paused: true,
                    latitude_deg: 24.0,
                    ..Default::default()
                },
                // The elevated threshold exercises the low-light toe in shaded areas.
                AutoExposure3d {
                    low_light_threshold_ev: 4.0,
                    ..Default::default()
                },
                BloomSettings {
                    enabled: true,
                    soft_knee: 0.0,
                    mode: BloomMode::MipChain,
                    threshold: 0.8,
                    intensity: 0.19,
                    radius: 5.0,
                },
            ))
            .id()
    });
    left
}

fn terrain(world: &mut World) -> Result<(), Box<dyn Error>> {
    const GRID: usize = 97;
    const SIZE: f32 = 120.0;
    let field = Heightfield3dAsset::from_fn(GRID, GRID, Vec2::splat(SIZE), 1.0, |x, z| {
        let island = |cx: f32, cz: f32, sx: f32, sz: f32| {
            (-((x - cx) / sx).powi(2) - ((z - cz) / sz).powi(2)).exp()
        };
        let near = island(-12.0, -4.0, 16.0, 19.0);
        let reef = island(19.0, -17.0, 9.0, 13.0);
        let far = island(-5.0, -38.0, 26.0, 8.0);
        -3.6 + 8.4 * near
            + 7.0 * reef
            + 9.0 * far
            + 0.65 * (x * 0.42).sin() * (z * 0.45).cos() * (near + reef + far)
    })?;
    let weights: Vec<_> = field
        .heights()
        .iter()
        .map(|y| {
            let grass = ((y - 0.4) * 0.6).clamp(0.0, 1.0);
            let rock = ((y - 4.4) * 0.5).clamp(0.0, 1.0);
            [1.0 - grass, grass * (1.0 - rock), rock, 0.0]
                .map(|weight| (weight * 255.0).round() as u8)
        })
        .collect();
    let field = Arc::new(field.with_splat_weights(weights)?);
    let mut terrain = Terrain3d::new(Arc::clone(&field));
    terrain.settings.ring_grid_resolution = 64;
    terrain.settings.lod_rings = 3;
    terrain.settings.layers = [
        (0.61, 0.45, 0.27),
        (0.12, 0.28, 0.065),
        (0.25, 0.31, 0.28),
        (0.18, 0.21, 0.24),
    ]
    .map(|(r, g, b)| TerrainLayer3d {
        base_color: Color::rgb(r, g, b),
        ..Default::default()
    })
    .to_vec();
    terrain.settings.slope_layer = Some(3);
    let mut foliage = FoliageField3d::new(Arc::clone(&field));
    foliage.settings.spacing = 0.29;
    foliage.settings.view_distance = 66.0;
    foliage.settings.lod_distance = 45.0;
    foliage.settings.max_blades = 32_768;
    foliage.settings.blade_height_min = 0.20;
    foliage.settings.blade_height_max = 0.78;
    foliage.settings.blade_width = 0.08;
    foliage.settings.min_elevation = 0.65;
    foliage.settings.splat_channel = Some(1);
    foliage.settings.splat_threshold = 0.32;
    foliage.settings.use_world_wind = true;
    world.spawn((terrain, foliage));
    let position = Vec3::new(-4.0, field.sample_height(-4.0, 6.0).unwrap(), 6.0);
    world.spawn((
        Walker,
        Transform::from_translation(position),
        WorldInteractor3d {
            shape: InteractorShape3d::Sphere { radius: 1.8 },
            radius_falloff: 1.0,
            bend_strength: 1.0,
            wake_strength: 0.0,
            ..Default::default()
        },
    ));
    Ok(())
}

fn material(
    color: Color,
    roughness: f32,
    emissive: Vec3,
) -> Result<StandardMaterial, Box<dyn Error>> {
    Ok(StandardMaterial::from_asset(Arc::new(
        Material3dAsset::new(Material3dDescriptor {
            base_color: color,
            roughness,
            emissive: emissive.into(),
            ..Default::default()
        })?,
    )))
}

fn prop(
    world: &mut World,
    shape: &Arc<MeshAsset>,
    material: &StandardMaterial,
    p: Vec3,
    scale: Vec3,
) {
    world.spawn((
        Mesh3d::from_mesh(Arc::clone(shape)),
        material.clone(),
        Transform {
            scale,
            ..Transform::from_translation(p)
        },
    ));
}

fn props(world: &mut World, camera: Entity) -> Result<Entity, Box<dyn Error>> {
    let block = geometry::cuboid(Vec3::ONE)?;
    let sphere = geometry::sphere(0.5, 24, 16)?;
    let plaster = material(Color::rgb(0.76, 0.79, 0.75), 0.84, Vec3::ZERO)?;
    let lacquer = material(Color::rgb(0.65, 0.062, 0.034), 0.37, Vec3::ZERO)?;
    let basalt = material(Color::rgb(0.20, 0.25, 0.27), 0.88, Vec3::ZERO)?;
    let amber = material(
        Color::rgb(0.95, 0.72, 0.27),
        0.27,
        Vec3::new(4.0, 1.8, 0.33),
    )?;
    let base = Vec3::new(-10.0, 3.7, 0.0);
    prop(world, &block, &basalt, base, Vec3::new(3.2, 0.7, 3.2));
    for i in 0..5 {
        let band = i as f32;
        let side = 2.4 - band * 0.16;
        prop(
            world,
            &block,
            if i % 2 == 0 { &plaster } else { &lacquer },
            base + Vec3::Y * (0.9 + band * 1.12),
            Vec3::new(side, 1.12, side),
        );
    }
    prop(
        world,
        &sphere,
        &amber,
        base + Vec3::Y * 6.1,
        Vec3::splat(1.45),
    );
    prop(
        world,
        &block,
        &lacquer,
        base + Vec3::Y * 6.94,
        Vec3::new(2.1, 0.48, 2.1),
    );
    for (x, z, size) in [
        (-2.0, 8.0, 1.2),
        (0.5, 12.0, 0.8),
        (-6.0, 12.0, 1.4),
        (13.0, -11.0, 1.6),
    ] {
        prop(
            world,
            &sphere,
            &basalt,
            Vec3::new(x, 1.0, z),
            Vec3::new(size * 2.0, size, size * 1.4),
        );
    }
    world.spawn((
        PointLight {
            color: Color::rgb(0.24, 0.82, 1.0),
            intensity: 42.0,
            range: 16.0,
            shadows_enabled: true,
        },
        Transform::from_xyz(8.0, 2.6, 4.0),
    ));
    world.spawn((
        SpotLight {
            color: Color::rgb(1.0, 0.63, 0.25),
            intensity: 110.0,
            range: 34.0,
            shadows_enabled: true,
            ..Default::default()
        },
        Transform::from_translation(base + Vec3::Y * 6.2)
            .try_looking_at(Vec3::new(7.0, 0.0, 5.0), Vec3::Y)
            .unwrap(),
    ));

    world.spawn((
        Boat,
        Mesh3d::from_mesh(Arc::clone(&sphere)),
        lacquer,
        Transform {
            scale: Vec3::new(3.9, 1.18, 1.45),
            ..Transform::from_xyz(9.0, 0.34, 3.5)
        },
        WorldInteractor3d {
            shape: InteractorShape3d::Sphere { radius: 1.35 },
            radius_falloff: 1.6,
            wake_strength: 0.9,
            ..Default::default()
        },
    ));
    let emitter = world
        .spawn((
            GpuParticleEmitter3d {
                max_particles: 4096,
                spawn_rate: 360.0,
                initial_burst: 300,
                lifetime_range: Vec2::new(0.7, 1.8),
                spawn_shape: GpuParticleSpawnShape3d::Sphere { radius: 0.68 },
                initial_velocity: Vec3::new(0.25, 2.2, 0.6),
                velocity_spread: Vec3::splat(1.15),
                gravity: -Vec3::Y * 4.4,
                start_size: 0.18,
                end_size: 0.06,
                start_color: Color::rgba(0.56, 1.2, 1.6, 0.65),
                end_color: Color::rgba(0.35, 0.59, 0.74, 0.0),
                blend: VfxBlendMode::Alpha,
                collision_camera: Some(camera),
                soft_depth: 0.4,
                wind_influence: 0.12,
                ..Default::default()
            },
            Transform::from_xyz(1.2, 0.34, 9.0),
        ))
        .id();
    Ok(emitter)
}

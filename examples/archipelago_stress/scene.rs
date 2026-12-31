//! Shared archipelago scene for the desktop host and the fixed-time capture runner.

use std::{
    f32::consts::{PI, TAU},
    sync::Arc,
};

use nara::{
    asset::model::MeshAssetError, prelude::*, world3d::interactors::extract_world_interactors,
};

use crate::DemoResult;

#[derive(Clone, Copy, PartialEq, Eq, Component)]
pub enum Preset {
    Dawn,
    Noon,
    Sunset,
    Night,
}

impl Preset {
    pub(crate) fn hour(self) -> f32 {
        match self {
            Self::Dawn => 5.99,
            Self::Noon => 12.35,
            Self::Sunset => 17.16,
            Self::Night => 3.32,
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn label(self) -> &'static str {
        match self {
            Self::Dawn => "Dawn",
            Self::Noon => "Noon",
            Self::Sunset => "Sunset",
            Self::Night => "Starry night",
        }
    }

    fn next(self) -> Self {
        match self {
            Self::Dawn => Self::Noon,
            Self::Noon => Self::Sunset,
            Self::Sunset => Self::Night,
            Self::Night => Self::Dawn,
        }
    }
}

#[derive(Clone, Copy)]
pub enum Ocean {
    Fft,
    Gerstner,
}

impl Ocean {
    #[cfg(not(target_arch = "wasm32"))]
    pub fn label(self) -> &'static str {
        match self {
            Self::Fft => "FFT",
            Self::Gerstner => "Gerstner",
        }
    }

    pub(crate) fn model(self) -> WaterWaveModel {
        match self {
            Self::Fft => WaterWaveModel::FftSpectrum(OceanSpectrumConfig {
                resolution: 128,
                patch_size: 96.0,
                wind_speed: 11.0,
                choppiness: 1.25,
                amplitude_scale: 1.0,
                foam_threshold: 0.34,
                foam_strength: 0.90,
                caustic_strength: 0.35,
                seed: 42,
                ..Default::default()
            }),
            Self::Gerstner => WaterWaveModel::Gerstner,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Component)]
enum Shot {
    Cove,
    Lagoon,
    Lighthouse,
    Stars,
}

impl Shot {
    fn lens(self) -> (&'static str, Vec3, Vec3, f32) {
        match self {
            Self::Cove => (
                "Cove overlook",
                Vec3::new(66.0, 11.0, 49.5),
                Vec3::new(-41.0, 11.3, -5.0),
                55.5,
            ),
            Self::Lagoon => (
                "Lagoon at water level",
                Vec3::new(32.0, 3.4, 32.0),
                Vec3::new(-34.0, 10.5, 1.0),
                54.0,
            ),
            Self::Lighthouse => (
                "Lighthouse terrace",
                Vec3::new(-19.0, 35.0, 39.0),
                Vec3::new(-64.0, 43.0, 12.0),
                46.0,
            ),
            Self::Stars => (
                "Stargazing bluff",
                Vec3::new(66.0, 11.0, 49.5),
                Vec3::new(-46.0, 33.2, 29.5),
                58.5,
            ),
        }
    }
}

#[derive(Component)]
struct Explorer;

#[derive(Component)]
struct ExplorerLeg(f32);

#[derive(Component)]
struct SailRig;

#[derive(Component)]
struct SprayAnchor;

#[derive(Resource)]
struct Island {
    heightfield: Arc<Heightfield3dAsset>,
    world_position: [f64; 3],
}

impl Island {
    fn local_center(&self, origin: &WorldOriginOffset3d) -> Vec3 {
        origin.world_f64_to_local(self.world_position)
    }
}

#[cfg_attr(
    target_arch = "wasm32",
    expect(dead_code, reason = "native probes inspect these scene handles")
)]
pub struct SceneHandles {
    pub camera: Entity,
    pub sailboat: Entity,
    pub skiff: Entity,
    pub terrain: Entity,
    pub water: Entity,
    pub rocks: Entity,
}

#[cfg(not(target_arch = "wasm32"))]
pub const REBASE_METRES: f32 = 50_000.0;
pub const TAA_SAMPLES: u32 = 8;
pub const TAA: TaaSettings = TaaSettings {
    enabled: true,
    blend_factor: 0.92,
    variance_gamma: 1.25,
    sharpen_strength: 0.17,
};

#[cfg(not(target_arch = "wasm32"))]
pub fn place_far_from_origin(world: &mut World) {
    let translation = Vec3::X * REBASE_METRES;
    world.resource_mut::<Island>().world_position = translation.as_dvec3().to_array();
    for mut pose in world
        .query_filtered::<&mut Transform, Without<ChildOf>>()
        .iter_mut(world)
    {
        pose.translation += translation;
    }
    world.insert_resource(FloatingOriginSettings3d {
        enabled: false,
        grid_snap: REBASE_METRES,
        ..Default::default()
    });
}

pub fn setup(
    app: &mut App,
    target: RenderTarget,
    preset: Preset,
    ocean: Ocean,
    interactive: bool,
) -> DemoResult<SceneHandles> {
    let field = Arc::new(build_heightfield()?);
    #[cfg(target_arch = "wasm32")]
    let shadow_config = {
        let tier = RenderQualityTier::Medium;
        ShadowConfig3d {
            static_cascade_cache: true,
            shadow_distance: 210.0 * tier.shadow_distance_scale(),
            cascade_resolution: ((2048.0 * tier.shadow_resolution_scale()).round() as u32)
                .clamp(512, 4096),
            softness: 1.35,
            ..Default::default()
        }
    };
    #[cfg(not(target_arch = "wasm32"))]
    let shadow_config = ShadowConfig3d {
        static_cascade_cache: true,
        shadow_distance: 210.0,
        cascade_resolution: 2048,
        softness: 1.35,
        ..Default::default()
    };
    app.insert_resource(Island {
        heightfield: Arc::clone(&field),
        world_position: [0.0; 3],
    })?
    .insert_resource(shadow_config)?;
    #[cfg(target_arch = "wasm32")]
    app.insert_resource(GpuDrivenConfig::for_quality_tier(RenderQualityTier::Medium))?;

    let world = app.world_mut()?;
    world.spawn(WorldWind3d {
        direction: Vec2::new(0.84, 0.54).normalize(),
        speed: 11.0,
        gust_strength: 0.42,
        ..Default::default()
    });
    let camera = spawn_atmosphere(world, target, preset, interactive)?;
    let terrain = spawn_terrain(world, &field);
    spawn_trees(world, &field)?;
    let props = Primitives::new()?;
    spawn_lighthouse(world, &field, &props)?;
    spawn_coastal_details(world, &props);
    let rocks = spawn_basalt(world, &field)?;
    spawn_explorer(world, &field, &props)?;

    let ocean = Water3d {
        size: Vec2::splat(320.0),
        subdivisions: 128,
        infinite_ocean: true,
        use_world_wind: true,
        shallow_color: SHALLOW_WATER,
        deep_color: DEEP_WATER,
        subsurface_color: Color::rgb(0.022, 0.73, 0.39),
        absorption: Vec3::new(0.69, 0.19, 0.11),
        foam_color: SEA_FOAM,
        foam_depth: 0.41,
        foam_decay_rate: 0.75,
        wave_model: ocean.model(),
        wave_amplitude: 0.32,
        wave_frequency: 0.63,
        refraction_strength: 0.016,
        roughness: 0.18,
        ..Default::default()
    };
    let water = world.spawn((Name::new("Archipelago ocean"), ocean)).id();
    let (sailboat, skiff) = spawn_boats(world, &props, ocean)?;

    install_systems(app, interactive)?;
    Ok(SceneHandles {
        camera,
        sailboat,
        skiff,
        terrain,
        water,
        rocks,
    })
}

fn spawn_atmosphere(
    world: &mut World,
    target: RenderTarget,
    preset: Preset,
    interactive: bool,
) -> DemoResult<Entity> {
    world.spawn((
        Name::new("Solar light"),
        DayNightSunLight,
        DirectionalLight {
            shadows_enabled: true,
            ..Default::default()
        },
    ));
    world.spawn((
        Name::new("Lunar light"),
        DayNightMoonLight,
        DirectionalLight {
            shadows_enabled: true,
            ..Default::default()
        },
    ));
    world.spawn(AmbientLight::default());
    let clouds = VolumetricClouds3d {
        planet_radius: 500_000.0,
        base_altitude: 245.0,
        layer_thickness: 175.0,
        coverage: 0.46,
        density: 0.016,
        cloud_scale: 0.0017,
        weather_scale: 1.0 / 6_200.0,
        weather_contrast: 1.65,
        detail_erosion: 0.56,
        forward_scattering: 0.54,
        ray_steps: 42,
        shadow_strength: 0.72,
        shadow_extent: 900.0,
        temporal_blend: 0.85,
        resolution_scale: 0.5,
        ..Default::default()
    };
    let godrays = VolumetricGodrays3d {
        intensity: 0.22,
        density: 0.025,
        anisotropy: 0.82,
        temporal_blend: 0.75,
        dust_strength: 0.45,
        max_distance: 190.0,
        ..Default::default()
    };
    #[cfg(target_arch = "wasm32")]
    let (clouds, godrays) = {
        let tier = RenderQualityTier::Medium;
        let step_scale = tier.cloud_step_scale();
        let clouds = VolumetricClouds3d {
            ray_steps: (42.0 * step_scale).round().clamp(16.0, 56.0) as u32,
            light_steps: (clouds.light_steps as f32 * step_scale)
                .round()
                .clamp(2.0, 8.0) as u32,
            resolution_scale: (0.5 * tier.cloud_resolution_scale()).clamp(0.25, 1.0),
            ..clouds
        };
        (clouds, godrays.with_quality_tier(tier))
    };
    world.spawn(clouds);
    world.spawn(godrays);
    let active = if preset == Preset::Night {
        Shot::Stars
    } else {
        Shot::Cove
    };
    let mut eye = Transform::IDENTITY;
    for shot in [Shot::Cove, Shot::Lagoon, Shot::Lighthouse, Shot::Stars] {
        let (name, position, subject, fov) = shot.lens();
        let pose = Transform::from_translation(position)
            .try_looking_at(subject, Vec3::Y)
            .ok_or("invalid archipelago camera pose")?;
        if shot == active {
            eye = pose;
        }
        world.spawn((
            Name::new(name),
            shot,
            pose,
            VirtualCamera {
                enabled: shot == active,
                projection: Some(CameraProjection::Perspective {
                    fov_y: fov.to_radians(),
                    near: 0.12,
                    far: None,
                }),
                ..VirtualCamera::pbr_3d()
            },
        ));
    }
    let camera = world
        .spawn((
            Name::new("Archipelago camera"),
            eye,
            preset,
            Camera::pbr_3d().with_target(target),
            CameraBrain::default(),
            FloatingOrigin3d,
            MotionVectors3d { enabled: true },
            TemporalJitter3d {
                sample_count: TAA_SAMPLES,
                ..Default::default()
            },
            TAA,
            BloomSettings {
                enabled: true,
                soft_knee: 0.0,
                mode: BloomMode::MipChain,
                threshold: 1.5,
                intensity: 0.14,
                radius: 6.0,
            },
            DayNightCycle3d {
                time_of_day_hours: preset.hour(),
                paused: !interactive,
                day_length_seconds: 240.0,
                latitude_deg: 17.5,
                day_of_year: 218.0,
                lunar_day: 14.3,
                ..Default::default()
            },
            AtmosphericSky3d {
                star_intensity: 1.5,
                milky_way_intensity: 1.4,
                cirrus_coverage: 0.30,
                ibl_update_interval_frames: 4,
                turbidity: 0.78,
                mie_scattering: 0.019,
                horizon_haze: 0.16,
                moon_intensity: 0.16,
                ground_albedo: Color::rgb(0.032, 0.16, 0.25),
                ..Default::default()
            },
            AutoExposure3d {
                max_ev: 5.7,
                adaptation_speed_up: 5.5,
                adaptation_speed_down: 4.0,
                exposure_compensation_ev: 0.12,
                low_light_bias_ev: -2.6,
                low_percentile: 0.16,
                high_percentile: 0.87,
                ..Default::default()
            },
            Fog3d {
                mode: FogMode3d::Exponential { density: 0.00115 },
                height_falloff: 0.038,
                sun_scattering: Color::rgb(0.016, 0.010, 0.007),
                ..Default::default()
            },
            if cfg!(target_arch = "wasm32") {
                GtaoSettings {
                    half_resolution: RenderQualityTier::Medium.gtao_half_resolution(),
                    ..Default::default()
                }
            } else {
                GtaoSettings::default()
            },
        ))
        .id();
    Ok(camera)
}

fn controls(
    keys: Res<ButtonInput<KeyCode>>,

    mut camera: Query<(&mut Camera, &mut DayNightCycle3d, &mut Preset)>,
    mut shots: Query<(&Shot, &mut VirtualCamera)>,
    mut waters: Query<&mut Water3d>,
) {
    let Ok((mut camera, mut cycle, mut current)) = camera.single_mut() else {
        return;
    };
    let selected = [
        (KeyCode::Digit1, Shot::Cove),
        (KeyCode::Digit2, Shot::Lagoon),
        (KeyCode::Digit3, Shot::Lighthouse),
        (KeyCode::Digit4, Shot::Stars),
    ]
    .into_iter()
    .find_map(|(key, shot)| keys.just_pressed(key).then_some(shot));
    if keys.just_pressed(KeyCode::KeyT) {
        *current = current.next();
        cycle.time_of_day_hours = current.hour();
        camera.reset_history();
    }
    if let Some(selected) = selected {
        for (shot, mut camera) in &mut shots {
            camera.enabled = *shot == selected;
        }
        camera.reset_history();
    }
    if keys.just_pressed(KeyCode::Space) {
        cycle.paused = !cycle.paused;
    }
    if keys.just_pressed(KeyCode::KeyG) {
        for mut water in &mut waters {
            water.wave_model = match water.wave_model {
                WaterWaveModel::FftSpectrum(_) => Ocean::Gerstner.model(),
                WaterWaveModel::Gerstner => Ocean::Fft.model(),
            };
        }
    }
}

const GRID: usize = 257;
const ISLAND_SIZE: f32 = 320.0;
const LIGHTHOUSE: Vec2 = Vec2::new(-63.0, 17.0);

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

fn smooth(edge0: f32, edge1: f32, value: f32) -> f32 {
    let t = ((value - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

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
    (height.min(40.0) + 14.0) * (1.0 - smooth(141.0, 160.0, x.abs().max(z.abs()))) - 14.0
}

fn build_heightfield() -> Result<Heightfield3dAsset, HeightfieldError> {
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

fn spawn_terrain(world: &mut World, field: &Arc<Heightfield3dAsset>) -> Entity {
    let mut terrain = Terrain3d::new(Arc::clone(field));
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
        ..Default::default()
    })
    .to_vec();
    terrain.settings.slope_layer = Some(3);
    terrain.settings.slope_start = 0.20;
    terrain.settings.slope_end = 0.56;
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
    world
        .spawn((
            Name::new("Crescent island and reef"),
            terrain,
            TerrainCollider3d,
            RigidBody3d::Static,
            grass,
        ))
        .id()
}

const GROVES: [(TreeSpecies3d, u64, Vec2, Vec2); 5] = [
    (
        TreeSpecies3d::Oak,
        812,
        Vec2::new(36.0, 61.0),
        Vec2::new(23.0, 12.0),
    ),
    (
        TreeSpecies3d::Pine,
        447,
        Vec2::new(-23.0, 56.0),
        Vec2::new(24.0, 13.0),
    ),
    (
        TreeSpecies3d::Ash,
        136,
        Vec2::new(-42.0, 42.0),
        Vec2::new(20.0, 10.0),
    ),
    (
        TreeSpecies3d::Aspen,
        254,
        Vec2::new(-32.0, -51.0),
        Vec2::new(26.0, 13.0),
    ),
    (
        TreeSpecies3d::Yamazakura,
        593,
        Vec2::new(-61.0, -10.0),
        Vec2::new(18.0, 12.0),
    ),
];

fn generate_tree(
    species: TreeSpecies3d,
    seed: u64,
) -> Result<ProceduralTree3d, TreeGenerationError> {
    let mut params = TreeParams::from_species(species, seed);
    params.canopy_density = 1.0;
    match species {
        TreeSpecies3d::Oak => {
            params.height = 8.1;
            params.leaf_tip_color = Color::rgb(0.29, 0.50, 0.072);
        }
        TreeSpecies3d::Pine => {
            params.height = 10.2;
            params.leaf_cluster_size = 1.69;
        }
        TreeSpecies3d::Ash => {
            params.height = 9.0;
            params.leaf_cluster_size = 1.48;
        }
        TreeSpecies3d::Aspen => {
            params.height = 9.5;
            params.leaf_cluster_size = 1.17;
        }
        TreeSpecies3d::Yamazakura => {
            params.height = 6.9;
            params.leaf_cluster_size = 1.26;
        }
        _ => {}
    }
    ProceduralTree3d::new(&params)
}

#[cfg(not(target_arch = "wasm32"))]
pub fn export_tree() -> DemoResult<Vec<u8>> {
    let (species, seed, ..) = GROVES[4];
    Ok(generate_tree(species, seed)?.export_glb()?)
}

fn spawn_trees(world: &mut World, field: &Heightfield3dAsset) -> DemoResult {
    const TREES_PER_GROVE: usize = 10;
    let mut occupied: Vec<Vec2> = Vec::with_capacity(GROVES.len() * TREES_PER_GROVE);
    for (species, seed, center, radius) in GROVES {
        let tree = generate_tree(species, seed)?;
        let assets = tree.prepare(world)?;
        let mut rng = DeterministicRng::from_seed(seed);
        let start_count = occupied.len();
        for _ in 0..750 {
            if occupied.len() - start_count == TREES_PER_GROVE {
                break;
            }
            let offset = Vec2::new(rng.range_f32(-1.0, 1.0), rng.range_f32(-1.0, 1.0));
            let p = center + radius * offset;
            let y = field
                .sample_height(p.x, p.y)
                .ok_or("grove extends past island grid")?;
            let slope = field
                .sample_normal(p.x, p.y)
                .ok_or("grove has no ground normal")?;
            if offset.length_squared() > 1.0
                || !(4.0..27.0).contains(&y)
                || slope.y < 0.84
                || field.sample_splat(p.x, p.y)[3] > 0.12
                || occupied
                    .iter()
                    .any(|other| other.distance_squared(p) < 16.0)
            {
                continue;
            }
            occupied.push(p);
            let pose = Transform {
                translation: Vec3::new(p.x, y - 0.14, p.y),
                rotation: Quat::from_rotation_y(rng.range_f32(0.0, TAU)),
                scale: Vec3::splat(rng.range_f32(0.80, 1.12)),
            };
            let instance = assets.spawn(
                world,
                pose,
                TreeSpawnOptions {
                    wind_phase: Some(rng.range_f32(0.0, TAU)),
                    wind_amplitude: Some(rng.range_f32(0.25, 0.64)),
                    wind_flutter: Some(rng.range_f32(0.055, 0.14)),
                    lod_coverages: Some([0.073, 0.032, 0.0]),
                    ..Default::default()
                },
            )?;
            world
                .entity_mut(instance.root)
                .insert(Name::new(format!("{species:?}")));
        }
        if occupied.len() - start_count != TREES_PER_GROVE {
            return Err(format!(
                "could not ground {TREES_PER_GROVE} trees in the {species:?} grove"
            )
            .into());
        }
    }
    Ok(())
}

struct Primitives {
    cube: Arc<MeshAsset>,
    cylinder: Arc<MeshAsset>,
    post: Arc<MeshAsset>,
    cone: Arc<MeshAsset>,
    sphere: Arc<MeshAsset>,
    stone: Arc<MeshAsset>,
}

impl Primitives {
    fn new() -> DemoResult<Self> {
        Ok(Self {
            cube: geometry::cuboid(Vec3::ONE)?,
            cylinder: geometry::cylinder(0.5, 1.0, 40)?,
            post: geometry::cylinder(0.5, 1.0, 10)?,
            cone: geometry::cone(0.5, 1.0, 24)?,
            sphere: geometry::sphere(0.5, 18, 12)?,
            stone: geometry::sphere(0.5, 7, 5)?,
        })
    }
}

fn matte([r, g, b]: [f32; 3], roughness: f32) -> StandardMaterial {
    StandardMaterial::matte(Color::rgb(r, g, b), roughness)
}

// Only the tower and landing are fixed. Boat rigs and ranger limbs have moving parents.
fn part_mobility(world: &World, parent: Entity) -> ShadowMobility3d {
    world
        .get::<ShadowMobility3d>(parent)
        .copied()
        .unwrap_or_default()
}

fn part(
    world: &mut World,
    parent: Entity,
    mesh: &Arc<MeshAsset>,
    material: &StandardMaterial,
    position: Vec3,
    size: Vec3,
) -> Entity {
    world
        .spawn((
            ChildOf(parent),
            Mesh3d::from_mesh(Arc::clone(mesh)),
            part_mobility(world, parent),
            material.clone(),
            Transform {
                scale: size,
                ..Transform::from_translation(position)
            },
        ))
        .id()
}

fn rod(
    world: &mut World,
    parent: Entity,
    mesh: &Arc<MeshAsset>,
    material: &StandardMaterial,
    a: Vec3,
    b: Vec3,
    diameter: f32,
) {
    let delta = b - a;
    world.spawn((
        ChildOf(parent),
        Mesh3d::from_mesh(Arc::clone(mesh)),
        part_mobility(world, parent),
        material.clone(),
        Transform {
            translation: (a + b) * 0.5,
            rotation: Quat::from_rotation_arc(Vec3::Y, delta.normalize()),
            scale: Vec3::new(diameter, delta.length(), diameter),
        },
    ));
}

const WARM_LIGHT: Color = Color::rgb(1.0, 0.50, 0.19);
const SHALLOW_WATER: Color = Color::rgb(0.018, 0.59, 0.40);
const DEEP_WATER: Color = Color::rgb(0.004, 0.112, 0.144);
const SEA_FOAM: Color = Color::rgb(0.88, 0.97, 0.94);

#[derive(Component)]
struct Lantern {
    unlit: StandardMaterial,
    lit: StandardMaterial,
    power: f32,
    active: bool,
}

#[derive(Clone, Copy)]
struct Lamp {
    position: Vec3,
    size: Vec3,
    power: f32,
    range: f32,
}

fn lantern(world: &mut World, parent: Entity, mesh: &Arc<MeshAsset>, lamp: Lamp) {
    let unlit = matte([0.68, 0.38, 0.11], 0.28);
    let lit = unlit.clone().emissive(Vec3::new(6.2, 2.2, 0.48));
    let core = part(world, parent, mesh, &unlit, lamp.position, lamp.size);
    world.entity_mut(core).insert((
        PointLight {
            color: WARM_LIGHT,
            intensity: 0.0,
            range: lamp.range,
            ..Default::default()
        },
        NotShadowCaster,
        Lantern {
            unlit,
            lit,
            power: lamp.power,
            active: false,
        },
    ));
}

fn light_and_weather(
    cycle: Query<&DayNightCycle3d>,
    mut lamps: Query<(&mut PointLight, &mut StandardMaterial, &mut Lantern)>,
    mut clouds: Query<&mut VolumetricClouds3d>,
) {
    let Ok(cycle) = cycle.single() else {
        return;
    };
    let sky = cycle.evaluate();
    let elevation = sky.sun_elevation_rad.to_degrees();
    let daylight = smooth(-9.0, 8.0, elevation);
    let high_sun = smooth(17.0, 40.0, elevation);
    let glow = 1.0 - smooth(-7.5, 23.0, elevation);
    for (mut light, mut material, mut lantern) in &mut lamps {
        let intensity = glow * lantern.power;
        if intensity != light.intensity {
            light.intensity = intensity;
        }
        let active = glow > 0.08;
        if active != lantern.active {
            lantern.active = active;
            *material = if active {
                lantern.lit.clone()
            } else {
                lantern.unlit.clone()
            };
        }
    }

    if let Ok(mut clouds) = clouds.single_mut() {
        let weather = VolumetricClouds3d {
            coverage: 0.20 + daylight * 0.26,
            density: 0.0035 + daylight * (0.0125 - 0.0035 * high_sun),
            ..*clouds
        };
        clouds.set_if_neq(weather);
    }
}

fn spawn_lighthouse(
    world: &mut World,
    field: &Heightfield3dAsset,
    props: &Primitives,
) -> DemoResult {
    let peak = field
        .sample_height(LIGHTHOUSE.x, LIGHTHOUSE.y)
        .ok_or("missing lighthouse terrace")?;
    let tower = world
        .spawn((
            Name::new("Crescent Point lighthouse"),
            ShadowMobility3d::Static,
            Transform::from_xyz(LIGHTHOUSE.x, peak - 0.24, LIGHTHOUSE.y),
        ))
        .id();
    let ivory = matte([0.91, 0.86, 0.71], 0.67);
    let coral_red = matte([0.61, 0.047, 0.029], 0.62);
    let iron = matte([0.053, 0.083, 0.093], 0.47).metallic(0.38);
    let stone = matte([0.22, 0.205, 0.18], 0.92);
    part(
        world,
        tower,
        &props.cylinder,
        &stone,
        Vec3::Y * 0.35,
        Vec3::new(7.0, 0.9, 7.0),
    );
    for (i, diameter) in [5.25, 5.05, 4.85, 4.65, 4.45].into_iter().enumerate() {
        let color = if i % 2 == 0 { &ivory } else { &coral_red };
        part(
            world,
            tower,
            &props.cylinder,
            color,
            Vec3::Y * (1.82 + 2.08 * i as f32),
            Vec3::new(diameter, 2.08, diameter),
        );
    }
    part(
        world,
        tower,
        &props.cylinder,
        &ivory,
        Vec3::Y * 11.38,
        Vec3::new(6.05, 0.62, 6.05),
    );
    part(
        world,
        tower,
        &props.cylinder,
        &iron,
        Vec3::Y * 11.74,
        Vec3::new(4.0, 0.25, 4.0),
    );
    lantern(
        world,
        tower,
        &props.post,
        Lamp {
            position: Vec3::Y * 12.70,
            size: Vec3::new(3.26, 1.90, 3.26),
            power: 340.0,
            range: 31.0,
        },
    );
    part(
        world,
        tower,
        &props.cylinder,
        &iron,
        Vec3::Y * 13.69,
        Vec3::new(4.10, 0.27, 4.10),
    );
    part(
        world,
        tower,
        &props.cone,
        &coral_red,
        Vec3::Y * 14.67,
        Vec3::new(4.88, 1.78, 4.88),
    );
    part(
        world,
        tower,
        &props.sphere,
        &iron,
        Vec3::Y * 15.60,
        Vec3::splat(0.34),
    );
    for spoke in 0..12 {
        let (s, c) = (spoke as f32 * TAU / 12.0).sin_cos();
        let (sn, cn) = ((spoke + 1) as f32 * TAU / 12.0).sin_cos();
        let at = Vec3::new(c, 0.0, s);
        let next = Vec3::new(cn, 0.0, sn);
        part(
            world,
            tower,
            &props.post,
            &iron,
            at * 1.71 + Vec3::Y * 12.67,
            Vec3::new(0.13, 1.92, 0.13),
        );
        part(
            world,
            tower,
            &props.post,
            &iron,
            at * 2.77 + Vec3::Y * 12.20,
            Vec3::new(0.105, 1.12, 0.105),
        );
        for y in [12.17, 12.71] {
            rod(
                world,
                tower,
                &props.post,
                &iron,
                at * 2.77 + Vec3::Y * y,
                next * 2.77 + Vec3::Y * y,
                0.07,
            );
        }
    }
    part(
        world,
        tower,
        &props.cube,
        &iron,
        Vec3::new(2.57, 1.82, 0.0),
        Vec3::new(0.27, 2.42, 1.16),
    );
    for y in [4.6, 8.12] {
        part(
            world,
            tower,
            &props.cube,
            &iron,
            Vec3::new(2.36 - 0.025 * y, y, 0.28),
            Vec3::new(0.42, 0.88, 0.45),
        );
    }
    Ok(())
}

const PIER_X: f32 = 5.0;
const PIER_CENTER_Z: f32 = 38.9;
const SKIFF_MOORING: Vec3 = Vec3::new(8.15, 0.0, 34.5);

fn spawn_coastal_details(world: &mut World, props: &Primitives) {
    let dock = world
        .spawn((
            Name::new("Cove landing"),
            ShadowMobility3d::Static,
            Transform::from_xyz(PIER_X, 0.0, PIER_CENTER_Z),
        ))
        .id();
    let timbers = [
        matte([0.26, 0.122, 0.053], 0.87),
        matte([0.31, 0.177, 0.086], 0.82),
        matte([0.36, 0.202, 0.105], 0.86),
    ];
    let piling = matte([0.155, 0.082, 0.047], 0.95);
    let braiding = matte([0.38, 0.33, 0.19], 1.0);
    let mut rng = DeterministicRng::from_seed(8533);
    for i in 0..44 {
        let z = (i as f32 - 22.0) * 0.34;
        part(
            world,
            dock,
            &props.cube,
            &timbers[rng.next_u32_bounded(3) as usize],
            Vec3::new(rng.range_f32(-0.05, 0.05), 0.95, z),
            Vec3::new(3.5, 0.17, 0.324),
        );
    }
    for x in [-1.42, 1.42] {
        part(
            world,
            dock,
            &props.cube,
            &piling,
            Vec3::new(x, 0.70, -0.18),
            Vec3::new(0.22, 0.36, 15.0),
        );
        for z in [-6.85, -3.5, -0.12, 3.25, 6.5] {
            part(
                world,
                dock,
                &props.post,
                &piling,
                Vec3::new(x, -0.97, z),
                Vec3::new(0.34, 5.55, 0.34),
            );
            for y in [1.43, 1.52] {
                part(
                    world,
                    dock,
                    &props.post,
                    &braiding,
                    Vec3::new(x, y, z),
                    Vec3::new(0.379, 0.045, 0.379),
                );
            }
        }
    }
    for z in [-5.8, 4.7] {
        let base = Vec3::new(-1.41, 1.17, z);
        part(
            world,
            dock,
            &props.post,
            &piling,
            base + Vec3::Y * 0.93,
            Vec3::new(0.15, 1.86, 0.15),
        );
        lantern(
            world,
            dock,
            &props.post,
            Lamp {
                position: base + Vec3::Y * 1.99,
                size: Vec3::new(0.33, 0.31, 0.33),
                power: 11.0,
                range: 6.0,
            },
        );
        part(
            world,
            dock,
            &props.cone,
            &piling,
            base + Vec3::Y * 2.20,
            Vec3::new(0.45, 0.19, 0.45),
        );
    }
}

fn spawn_basalt(world: &mut World, field: &Heightfield3dAsset) -> DemoResult<Entity> {
    let mesh = add_asset(world, basalt_mesh()?)?;
    let mut rng = DeterministicRng::from_seed(8_535);
    let mut instances = Vec::with_capacity(384);
    for (center, spread, elevations, count) in [
        (
            Vec2::new(-49.0, 23.0),
            Vec2::new(23.0, 18.0),
            -1.2..=24.0,
            104,
        ),
        (
            Vec2::new(26.0, -34.0),
            Vec2::new(24.0, 22.0),
            -1.5..=10.0,
            108,
        ),
        (
            Vec2::new(53.0, 35.5),
            Vec2::new(17.0, 12.0),
            -0.55..=5.0,
            100,
        ),
        (Vec2::new(8.0, 42.0), Vec2::new(15.0, 12.0), -0.38..=4.0, 72),
    ] {
        let start = instances.len();
        for _ in 0..count * 36 {
            if instances.len() == start + count {
                break;
            }
            let offset = Vec2::new(rng.range_f32(-1.0, 1.0), rng.range_f32(-1.0, 1.0));
            let point = center + spread * offset;
            let Some(height) = field.sample_height(point.x, point.y) else {
                continue;
            };
            if !elevations.contains(&height) {
                continue;
            }
            let at_dock = (point.x - PIER_X).abs() < 2.0 && (point.y - PIER_CENTER_Z).abs() < 7.8;
            if at_dock {
                continue;
            }
            let size = 0.36 + 3.8 * rng.range_f32(0.0, 1.0).powi(3);
            let scale = Vec3::new(
                rng.range_f32(0.87, 1.57),
                rng.range_f32(0.62, 1.02),
                rng.range_f32(0.65, 1.25),
            ) * size;
            let rotation = Quat::from_rotation_y(rng.range_f32(0.0, TAU))
                * Quat::from_rotation_z(rng.range_f32(-0.36, 0.36));
            let translation = Vec3::new(point.x, height - size * 0.13, point.y);
            let tint = rng.range_f32(0.53, 1.0);
            instances.push(MultiMesh3dInstance {
                transform: Affine3A::from_scale_rotation_translation(scale, rotation, translation),
                color: Vec4::new(tint, tint * rng.range_f32(0.88, 1.0), tint * 0.93, 1.0),
                ..Default::default()
            });
        }
        if instances.len() != start + count {
            return Err(format!("could not place {count} basalt fragments near {center}").into());
        }
    }
    Ok(world
        .spawn((
            Name::new("Instanced basalt talus and reef debris"),
            ShadowMobility3d::Static,
            MultiMesh3d::new(mesh, MultiMesh3dInstances::new(instances)?),
            matte([0.095, 0.088, 0.079], 0.83),
        ))
        .id())
}

fn basalt_mesh() -> DemoResult<MeshAsset> {
    let source = geometry::icosphere(0.5, 1)?;
    let mut positions = Vec::new();
    let mut normals = Vec::new();
    let indices: Vec<_> = source.indices().iter().collect();
    for face in indices.as_chunks::<3>().0.iter() {
        let corner = |index: u32| {
            let point = source.positions()[index as usize];
            let warp = 1.0 + 0.24 * (point.dot(Vec3::new(10.1, -8.7, 13.7))).sin();
            (point * warp).with_y((point.y * warp).clamp(-0.36, 0.38))
        };
        let corners = [corner(face[0]), corner(face[1]), corner(face[2])];
        let [first, second, third] = corners;
        let normal = (second - first).cross(third - first).normalize_or(Vec3::Y);
        positions.extend(corners);
        normals.extend(corners.map(|point| normal.lerp(point.normalize(), 0.24).normalize()));
    }
    let indices = (0..positions.len() as u32).collect();
    Ok(MeshAsset::new(
        positions,
        indices,
        MeshAttributes {
            normals: Some(normals),
            ..Default::default()
        },
    )?)
}

fn explorer_path(seconds: f32) -> (Vec2, f32) {
    let phase = seconds * 0.74;
    let p = Vec2::new(53.5 + phase.sin() * 5.3, 54.5 + (phase * 2.0).sin() * 1.3);
    let tangent = Vec2::new(5.3 * phase.cos(), 2.6 * (phase * 2.0).cos());
    (p, tangent.x.atan2(tangent.y))
}

fn spawn_explorer(world: &mut World, field: &Heightfield3dAsset, props: &Primitives) -> DemoResult {
    let (start, yaw) = explorer_path(0.0);
    let y = field
        .sample_height(start.x, start.y)
        .ok_or("missing explorer meadow")?;
    let explorer = world
        .spawn((
            Name::new("Coastal ranger"),
            Explorer,
            Transform {
                rotation: Quat::from_rotation_y(yaw),
                ..Transform::from_xyz(start.x, y, start.y)
            },
            WorldInteractor3d {
                shape: InteractorShape3d::Sphere { radius: 0.54 },
                radius_falloff: 0.75,
                bend_strength: 0.78,
                wake_strength: 0.0,
                ..Default::default()
            },
        ))
        .id();
    let yellow = matte([0.90, 0.52, 0.07], 0.89);
    let skin = matte([0.41, 0.22, 0.12], 0.84);
    let trousers = matte([0.035, 0.076, 0.088], 0.93);
    let canvas = matte([0.51, 0.321, 0.108], 0.96);
    part(
        world,
        explorer,
        &props.sphere,
        &yellow,
        Vec3::Y * 1.17,
        Vec3::new(0.54, 0.73, 0.34),
    );
    part(
        world,
        explorer,
        &props.sphere,
        &skin,
        Vec3::Y * 1.65,
        Vec3::new(0.28, 0.33, 0.28),
    );
    part(
        world,
        explorer,
        &props.cylinder,
        &canvas,
        Vec3::Y * 1.76,
        Vec3::new(0.60, 0.07, 0.53),
    );
    part(
        world,
        explorer,
        &props.sphere,
        &canvas,
        Vec3::Y * 1.83,
        Vec3::new(0.36, 0.22, 0.34),
    );
    part(
        world,
        explorer,
        &props.sphere,
        &canvas,
        Vec3::new(0.0, 1.24, -0.21),
        Vec3::new(0.41, 0.58, 0.30),
    );
    for side in [-1.0, 1.0] {
        let hip = world
            .spawn((
                ChildOf(explorer),
                ExplorerLeg(side),
                Transform::from_xyz(0.13 * side, 0.92, 0.0),
            ))
            .id();
        part(
            world,
            hip,
            &props.sphere,
            &trousers,
            Vec3::Y * -0.40,
            Vec3::new(0.19, 0.89, 0.17),
        );
        part(
            world,
            hip,
            &props.sphere,
            &trousers,
            Vec3::new(0.0, -0.81, 0.08),
            Vec3::new(0.19, 0.18, 0.33),
        );
        rod(
            world,
            explorer,
            &props.post,
            &skin,
            Vec3::new(side * 0.24, 1.36, 0.0),
            Vec3::new(side * 0.35, 0.91, 0.10),
            0.14,
        );
    }
    Ok(())
}

fn animate_explorer(
    time: Res<VirtualTime>,
    island: Res<Island>,
    origin: Res<WorldOriginOffset3d>,
    mut explorer: Query<&mut Transform, nara::ecs::With<Explorer>>,
    mut legs: Query<(&ExplorerLeg, &mut Transform), nara::ecs::Without<Explorer>>,
) {
    let seconds = time.elapsed_seconds() as f32;
    let (p, yaw) = explorer_path(seconds);
    let stride = (seconds * 11.0).sin();
    if let Ok(mut pose) = explorer.single_mut()
        && let Some(y) = island.heightfield.sample_height(p.x, p.y)
    {
        pose.translation =
            island.local_center(&origin) + Vec3::new(p.x, y + 0.045 * stride.abs(), p.y);
        pose.rotation = Quat::from_rotation_y(yaw);
    }
    for (leg, mut pose) in &mut legs {
        pose.rotation = Quat::from_rotation_x(0.49 * leg.0 * stride);
    }
}

const SAILBOAT_MASS: f32 = 330.0;
const SKIFF_SCALE: f32 = 0.56;

#[derive(Clone, Copy)]
enum Route {
    Lagoon,
    Moored,
}

impl Route {
    fn target(self, seconds: f32) -> (Vec3, Vec3, Vec3) {
        match self {
            Self::Lagoon => {
                let omega = 0.255;
                let (sin_phase, cos_phase) = (1.31 + omega * seconds).sin_cos();
                let radius = Vec2::new(17.0, 15.0);
                let velocity = Vec3::new(radius.x * cos_phase, 0.0, -radius.y * sin_phase) * omega;
                (
                    Vec3::new(-3.0 + radius.x * sin_phase, 0.0, 8.0 + radius.y * cos_phase),
                    velocity,
                    velocity.normalize(),
                )
            }
            Self::Moored => (SKIFF_MOORING, Vec3::ZERO, Vec3::Z),
        }
    }
}

#[derive(Component)]
struct Boat {
    route: Route,
    mass: f32,
    size: f32,
}

#[derive(Component)]
struct MooringLine(Entity);

fn spawn_boats(
    world: &mut World,
    props: &Primitives,
    water: Water3d,
) -> DemoResult<(Entity, Entity)> {
    let (sailboat, skiff) = (
        spawn_boat(world, water, Route::Lagoon),
        spawn_boat(world, water, Route::Moored),
    );
    let painted = matte([0.11, 0.28, 0.30], 0.59);
    let cedar = matte([0.30, 0.115, 0.043], 0.76);
    let cream = matte([0.85, 0.77, 0.56], 0.62);
    let trim = matte([0.55, 0.065, 0.039], 0.65);
    let planking = [
        matte([0.36, 0.207, 0.097], 0.84),
        matte([0.46, 0.267, 0.122], 0.86),
    ];
    // Two painted strakes and two pale gunwales wrap a lower hull of varnished cedar.
    for (from, to, finish) in [
        (0.0, 0.039, &cream),
        (0.039, 0.145, &painted),
        (0.145, 0.855, &cedar),
        (0.855, 0.961, &painted),
        (0.961, 1.0, &cream),
    ] {
        let mesh = grid_mesh(8, 42, |u, v| hull_point(from + (to - from) * u, v))?;
        part(world, sailboat, &mesh, finish, Vec3::ZERO, Vec3::ONE);
        part(
            world,
            skiff,
            &mesh,
            if from == 0.039 || from == 0.855 {
                &trim
            } else {
                finish
            },
            Vec3::ZERO,
            Vec3::splat(SKIFF_SCALE),
        );
    }
    for stern in [true, false] {
        let cap = grid_mesh(16, 2, |u, v| {
            let t = if stern { u } else { 1.0 - u };
            let surface = hull_point(t, if stern { 0.0 } else { 1.0 });
            let (_, y, _) = hull_section(if stern { 0.0 } else { 1.0 });
            Vec3::new(surface.x, y + (surface.y - y) * v, surface.z)
        })?;
        part(world, sailboat, &cap, &cedar, Vec3::ZERO, Vec3::ONE);
        part(
            world,
            skiff,
            &cap,
            &cedar,
            Vec3::ZERO,
            Vec3::splat(SKIFF_SCALE),
        );
    }
    for i in 0..9 {
        let deck = grid_mesh(1, 42, |u, v| {
            let (z, sheer, radius) = hull_section(v);
            let across = ((i as f32 + 0.018 + u * 0.964) / 9.0).mul_add(-2.0, 1.0);
            Vec3::new(
                across * radius,
                sheer - 0.047 + 0.035 * (1.0 - across.abs()),
                z,
            )
        })?;
        part(
            world,
            sailboat,
            &deck,
            &planking[i % 2],
            Vec3::ZERO,
            Vec3::ONE,
        );
    }
    for z in [-1.65, 0.05, 1.60] {
        part(
            world,
            skiff,
            &props.cube,
            &planking[1],
            Vec3::new(0.0, 0.25, z * SKIFF_SCALE),
            Vec3::new(1.06, 0.11, 0.32),
        );
    }
    let keel = part(
        world,
        sailboat,
        &props.stone,
        &cedar,
        Vec3::new(0.0, -0.66, -0.30),
        Vec3::new(0.30, 0.75, 4.8),
    );
    world.entity_mut(keel).insert(Name::new("Ballasted keel"));
    part(
        world,
        sailboat,
        &props.cube,
        &cedar,
        Vec3::new(0.0, 0.74, -1.42),
        Vec3::new(1.46, 0.43, 1.66),
    );
    part(
        world,
        sailboat,
        &props.cube,
        &cream,
        Vec3::new(0.0, 0.99, -1.42),
        Vec3::new(1.58, 0.10, 1.74),
    );
    let window = matte([0.022, 0.068, 0.091], 0.23).metallic(0.27);
    for x in [-0.746, 0.746] {
        for z in [-1.91, -1.42, -0.93] {
            part(
                world,
                sailboat,
                &props.cube,
                &window,
                Vec3::new(x, 0.81, z),
                Vec3::new(0.043, 0.16, 0.33),
            );
        }
    }
    part(
        world,
        sailboat,
        &props.post,
        &cedar,
        Vec3::new(0.0, 1.0, -3.16),
        Vec3::new(0.12, 0.98, 0.12),
    );
    lantern(
        world,
        sailboat,
        &props.post,
        Lamp {
            position: Vec3::new(0.0, 1.59, -3.16),
            size: Vec3::new(0.29, 0.36, 0.29),
            power: 16.0,
            range: 8.0,
        },
    );
    part(
        world,
        sailboat,
        &props.cone,
        &cedar,
        Vec3::new(0.0, 1.85, -3.16),
        Vec3::new(0.39, 0.19, 0.39),
    );
    spawn_sails(world, sailboat, props, &cedar, &trim)?;

    world.entity_mut(sailboat).insert(WorldInteractor3d {
        shape: InteractorShape3d::Capsule {
            half_height: 3.2,
            radius: 1.13,
            axis: Vec3::Z,
        },
        radius_falloff: 0.45,
        bend_strength: 0.0,
        wake_strength: 1.9,
        ..Default::default()
    });
    let mut emitter = water.default_spray_emitter();
    emitter.start_size = 0.16;
    emitter.start_color.a = 0.56;
    world.spawn((
        Name::new("Stern spray"),
        SprayAnchor,
        emitter,
        ChildOf(sailboat),
        Transform::from_xyz(0.0, 0.20, -3.65),
    ));
    world.spawn((
        Name::new("Skiff mooring line"),
        MooringLine(skiff),
        Mesh3d::from_mesh(Arc::clone(&props.post)),
        matte([0.58, 0.45, 0.26], 0.95),
        ShadowMobility3d::Dynamic,
        Transform::IDENTITY,
    ));
    Ok((sailboat, skiff))
}

fn spawn_boat(world: &mut World, water: Water3d, route: Route) -> Entity {
    let (name, size, mass) = match route {
        Route::Lagoon => ("Tern | lagoon cutter", 1.0, SAILBOAT_MASS),
        Route::Moored => ("Cove skiff", SKIFF_SCALE, 97.0),
    };
    let (mut position, velocity, heading) = route.target(0.0);
    let world_wind = WorldWind3d::from_world(world);
    let sample = water
        .sample_transformed_surface_with_wind(
            nara::core::Affine3A::IDENTITY,
            Vec2::new(position.x, position.z),
            0.0,
            world_wind,
        )
        .unwrap_or_else(|| water.sample_surface(Vec2::new(position.x, position.z), 0.0));
    position.y = sample.height + 0.07 * size;
    world
        .spawn((
            Name::new(name),
            Boat { route, mass, size },
            Transform {
                rotation: Quat::from_rotation_y(heading.x.atan2(heading.z)),
                ..Transform::from_translation(position)
            },
            RigidBody3d::Dynamic,
            Collider3d::Cuboid {
                half_extents: Vec3::new(1.18, 0.40, 2.96) * size,
            },
            MassProperties3d::mass(mass).with_center_of_mass(Vec3::new(
                0.0,
                -0.64 * size,
                -0.10 * size,
            )),
            Velocity3d {
                linear: velocity,
                angular: Vec3::ZERO,
            },
            ExternalForce3d::default(),
            StepForce3d::default(),
            Damping3d {
                linear: 0.24,
                angular: 0.78,
            },
            WaterFloater3d {
                sample_points: [
                    (-0.85, -2.54),
                    (0.85, -2.54),
                    (-1.18, 0.0),
                    (1.18, 0.0),
                    (-0.68, 2.45),
                    (0.68, 2.45),
                ]
                .map(|(x, z)| Vec3::new(x, -0.48, z) * size)
                .to_vec(),
                buoyancy_force: mass * 35.0,
                fluid_density: 1.025,
                linear_drag: mass * 0.19,
                angular_drag: mass * 0.82,
                max_submersion_depth: 1.40 * size,
                enabled: true,
            },
        ))
        .id()
}

fn steer_boats(
    time: Res<FixedTime>,
    island: Res<Island>,
    origin: Res<WorldOriginOffset3d>,
    mut boats: Query<(&Boat, &Transform, &Velocity3d, &mut ExternalForce3d)>,
) {
    let seconds = time.elapsed().as_secs_f32();
    let center = island.local_center(&origin);
    for (boat, pose, velocity, mut drive) in &mut boats {
        let (target, course_velocity, heading) = boat.route.target(seconds);
        let horizontal = Vec3::new(1.0, 0.0, 1.0);
        let correction = (center + target - pose.translation) * horizontal;
        let desired = (course_velocity + correction * 1.38).clamp_length_max(6.4);
        let slow = if matches!(boat.route, Route::Moored) {
            0.63
        } else {
            1.0
        };
        drive.force = (3.6 * (desired * slow - velocity.linear * horizontal)
            + 0.48 * course_velocity)
            * boat.mass;
        let forward = pose.rotation * Vec3::Z;
        let error = forward.cross(heading).y.atan2(forward.dot(heading));
        drive.torque =
            Vec3::Y * (9.2 * error - 6.3 * velocity.angular.y) * boat.mass * boat.size.powi(2);
    }
}

fn follow_boats(
    island: Res<Island>,
    origin: Res<WorldOriginOffset3d>,
    mut hulls: Query<(&Velocity3d, &mut WorldInteractor3d), nara::ecs::With<Boat>>,
    boat_poses: Query<&Transform, nara::ecs::With<Boat>>,
    mut lines: Query<(&MooringLine, &mut Transform), nara::ecs::Without<Boat>>,
) {
    for (velocity, mut wake) in &mut hulls {
        if wake.velocity_override != Some(velocity.linear) {
            wake.velocity_override = Some(velocity.linear);
        }
    }
    let anchor = island.local_center(&origin) + Vec3::new(PIER_X + 1.42, 1.43, 35.40);
    for (line, mut pose) in &mut lines {
        if let Ok(boat) = boat_poses.get(line.0) {
            let cleat = boat.translation + boat.rotation * Vec3::new(-0.57, 0.33, 0.43);
            let delta = cleat - anchor;
            pose.set_if_neq(Transform {
                translation: (anchor + cleat) * 0.5,
                rotation: Quat::from_rotation_arc(Vec3::Y, delta.normalize_or(Vec3::Y)),
                scale: Vec3::new(0.047, delta.length().max(0.01), 0.047),
            });
        }
    }
}

fn update_spray(
    wind: Query<(Entity, &WorldWind3d)>,
    interactors: Res<WorldInteractorState3d>,
    ocean: Query<&Water3d>,
    mut spray: Query<(&GlobalTransform, &mut GpuParticleEmitter3d), nara::ecs::With<SprayAnchor>>,
) {
    if let (Ok(ocean), Ok((anchor, mut emitter))) = (ocean.single(), spray.single_mut()) {
        let mut next = *emitter;
        ocean.sync_spray_emitter(
            anchor,
            &WorldWind3d::select(wind.iter()).unwrap_or_default(),
            &interactors,
            &mut next,
        );
        // Keep the stock wind and speed response, concentrating it in the stern wash.
        next.spawn_shape = GpuParticleSpawnShape3d::Box {
            half_extents: Vec3::new(0.70, 0.13, 1.05),
        };
        next.spawn_rate *= 0.30;
        next.initial_velocity.z -= 1.35;
        if emitter.spawn_rate != next.spawn_rate
            || emitter.spawn_shape != next.spawn_shape
            || emitter.initial_velocity != next.initial_velocity
            || emitter.velocity_spread != next.velocity_spread
        {
            *emitter = next;
        }
    }
}

// (Longitudinal position, sheer height, half beam, draft) from transom to stem.
const HULL_SECTIONS: [(f32, f32, f32, f32); 8] = [
    (-3.75, 0.73, 0.73, 0.63),
    (-3.25, 0.65, 0.92, 0.92),
    (-2.18, 0.56, 1.22, 1.23),
    (-0.62, 0.52, 1.37, 1.33),
    (0.95, 0.56, 1.30, 1.32),
    (2.42, 0.66, 0.94, 1.15),
    (3.33, 0.82, 0.46, 0.91),
    (3.89, 0.98, 0.07, 0.47),
];

fn section(v: f32) -> (f32, f32, f32, f32) {
    let p = v * (HULL_SECTIONS.len() - 1) as f32;
    let i = (p as usize).min(HULL_SECTIONS.len() - 2);
    let [a, b] = [HULL_SECTIONS[i], HULL_SECTIONS[i + 1]];
    let t = p - i as f32;
    let lerp = |a, b| a + (b - a) * t;
    (
        lerp(a.0, b.0),
        lerp(a.1, b.1),
        lerp(a.2, b.2),
        lerp(a.3, b.3),
    )
}

fn hull_section(v: f32) -> (f32, f32, f32) {
    let (z, y, beam, _) = section(v);
    (z, y, beam)
}

fn hull_point(u: f32, v: f32) -> Vec3 {
    let (z, y, half_beam, draft) = section(v);
    let (s, c) = (u * PI).sin_cos();
    Vec3::new(-half_beam * c, y - draft * s, z)
}

/// Samples an indexed parametric surface with smooth finite-difference normals.
fn grid_mesh(
    columns: u32,
    rows: u32,
    position: impl Fn(f32, f32) -> Vec3,
) -> Result<Arc<MeshAsset>, MeshAssetError> {
    let stride = columns + 1;
    let count = (stride * (rows + 1)) as usize;
    let mut positions = Vec::with_capacity(count);
    let mut normals = Vec::with_capacity(count);
    let mut indices = Vec::with_capacity((columns * rows * 6) as usize);
    for row in 0..=rows {
        let v = row as f32 / rows as f32;
        for col in 0..=columns {
            let u = col as f32 / columns as f32;
            positions.push(position(u, v));
            let du = position((u + 0.002).min(1.0), v) - position((u - 0.002).max(0.0), v);
            let dv = position(u, (v + 0.002).min(1.0)) - position(u, (v - 0.002).max(0.0));
            normals.push(du.cross(dv).normalize_or(Vec3::Y));
            if row < rows && col < columns {
                let corner = row * stride + col;
                indices.extend([
                    corner,
                    corner + 1,
                    corner + stride,
                    corner + 1,
                    corner + stride + 1,
                    corner + stride,
                ]);
            }
        }
    }
    Ok(Arc::new(MeshAsset::new(
        positions,
        indices,
        MeshAttributes {
            normals: Some(normals),
            ..Default::default()
        },
    )?))
}

fn spawn_sails(
    world: &mut World,
    hull: Entity,
    props: &Primitives,
    wood: &StandardMaterial,
    trim: &StandardMaterial,
) -> DemoResult {
    let mast = Vec3::new(0.0, 0.0, 0.78);
    rod(
        world,
        hull,
        &props.post,
        wood,
        mast + Vec3::Y * 0.48,
        mast + Vec3::Y * 8.55,
        0.20,
    );
    let rig = world
        .spawn((ChildOf(hull), SailRig, Transform::from_translation(mast)))
        .id();
    rod(
        world,
        rig,
        &props.post,
        wood,
        Vec3::new(0.0, 1.46, 0.0),
        Vec3::new(0.21, 1.57, -4.02),
        0.125,
    );
    let canvas = matte([0.88, 0.79, 0.62], 0.86).double_sided(true);
    let seam = matte([0.69, 0.61, 0.47], 0.90).double_sided(true);
    let red = trim.clone().double_sided(true);
    let mainsail = |u: f32, t: f32| {
        let foot = 0.085 + 4.0 * (1.0 - t).powf(0.90);
        Vec3::new(
            0.83 * (PI * u).sin() * (0.34 + 0.66 * (PI * t).sin()) + u * 0.23,
            1.48 + 6.46 * t + 0.16 * u * (1.0 - t),
            -0.06 - foot * u,
        )
    };
    for (low, high, cloth) in [
        (0.0, 0.054, &canvas),
        (0.054, 0.148, &red),
        (0.148, 0.42, &canvas),
        (0.42, 0.427, &seam),
        (0.427, 0.69, &canvas),
        (0.69, 0.697, &seam),
        (0.697, 1.0, &canvas),
    ] {
        let mesh = grid_mesh(18, 9, |u, v| mainsail(u, low + (high - low) * v))?;
        part(world, rig, &mesh, cloth, Vec3::ZERO, Vec3::ONE);
    }
    let jib = grid_mesh(14, 24, |u, v| {
        let leech = 0.64 + v * 0.09;
        let luff = 3.56 - 2.78 * v;
        Vec3::new(
            0.61 * (PI * u).sin() * (1.0 - v * 0.83),
            0.95 + 6.56 * v + u * 0.37 * (1.0 - v),
            leech + u * (luff - leech),
        )
    })?;
    part(world, hull, &jib, &canvas, Vec3::ZERO, Vec3::ONE);
    let pennant = grid_mesh(12, 3, |u, v| {
        Vec3::new(
            0.055 + 0.15 * (6.3 * u).sin(),
            8.24 + v * (0.34 - 0.27 * u),
            0.78 - 1.17 * u,
        )
    })?;
    part(world, hull, &pennant, &red, Vec3::ZERO, Vec3::ONE);
    let rope = matte([0.26, 0.193, 0.12], 0.94);
    let crown = mast + Vec3::Y * 8.24;
    for end in [
        Vec3::new(0.0, 1.04, 3.72),
        Vec3::new(-1.25, 0.56, -0.66),
        Vec3::new(1.25, 0.56, -0.66),
        Vec3::new(0.0, 0.72, -3.72),
    ] {
        rod(world, hull, &props.post, &rope, crown, end, 0.039);
    }
    Ok(())
}

fn billow_sails(
    time: Res<VirtualTime>,
    wind: Query<(Entity, &WorldWind3d)>,
    mut rigs: Query<&mut Transform, nara::ecs::With<SailRig>>,
) {
    let seconds = time.elapsed_seconds() as f32;
    let breeze = WorldWind3d::select(wind.iter())
        .unwrap_or_default()
        .sample_wind(Vec2::ZERO, seconds);
    for mut pose in &mut rigs {
        pose.rotation = Quat::from_rotation_y(-0.15 + 0.11 * (seconds * 2.2).sin());
        pose.scale.x = 0.90 + 0.018 * breeze.length();
    }
}

fn install_systems(app: &mut App, interactive: bool) -> Result<(), PluginError> {
    app.add_systems(
        Update,
        (animate_explorer, billow_sails, follow_boats).chain(),
    )?;
    app.add_systems(
        FixedUpdate,
        steer_boats
            .in_set(FixedUpdateSet::Simulate)
            .before(Physics3dSet::Step),
    )?;
    app.add_systems(
        PostUpdate,
        (light_and_weather, update_spray.after(light_and_weather))
            .after(extract_world_interactors)
            .before(VfxSimulationSet),
    )?;
    if interactive {
        app.add_systems(PreUpdate, controls)?;
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn archipelago_stress_schedules_have_no_ambiguities() {
    let mut app = App::new();
    install_systems(&mut app, true).unwrap();
    for stage in [PreUpdate, Update, FixedUpdate, PostUpdate] {
        let report = app.inspect_schedule(stage).unwrap();
        assert_eq!(
            report.health,
            nara::app::ScheduleHealth::Clean,
            "{report:#?}"
        );
    }
}

//! Builds the valley from deterministic height, color, and geometry recipes.

use std::{
    f32::consts::{FRAC_PI_2, TAU},
    str::FromStr,
    sync::Arc,
};

use nara::{asset::AssetSlot, prelude::*, render_wgpu::RenderPassRegistry};

use crate::{
    DemoResult,
    pipeline::{PainterlyPostProcess, PainterlySettings, PainterlyStyle},
};

const FIELD_SAMPLES: usize = 193;
const FIELD_SIZE: f32 = 220.0;
const POND: Vec2 = Vec2::new(4.9, -4.8);
const POND_RADII: Vec2 = Vec2::new(8.2, 12.5);
const WATER_LEVEL: f32 = -0.13;
const CAFE: Vec2 = Vec2::new(10.1, -17.3);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Resource)]
pub enum TimePreset {
    Afternoon,
    Sunset,
    Night,
}

impl TimePreset {
    #[cfg(not(target_arch = "wasm32"))]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Afternoon => "Summer Afternoon",
            Self::Sunset => "Sunset",
            Self::Night => "Summer Night",
        }
    }

    const fn hours(self) -> f32 {
        match self {
            Self::Afternoon => 14.5,
            Self::Sunset => 18.78,
            Self::Night => 21.5,
        }
    }

    const fn next(self) -> Self {
        match self {
            Self::Afternoon => Self::Sunset,
            Self::Sunset => Self::Night,
            Self::Night => Self::Afternoon,
        }
    }
}

impl FromStr for TimePreset {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "afternoon" => Ok(Self::Afternoon),
            "sunset" => Ok(Self::Sunset),
            "night" => Ok(Self::Night),
            _ => Err(format!(
                "unknown preset {value:?}, expected afternoon|sunset|night"
            )),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SceneMotion {
    Interactive,
    #[cfg(not(target_arch = "wasm32"))]
    Benchmark,
    Still,
}

pub fn setup_world(
    app: &mut App,
    target: RenderTarget,
    settings: PainterlySettings,
    preset: TimePreset,
    motion: SceneMotion,
) -> DemoResult<()> {
    let field = Arc::new(heightfield()?);
    let shapes = Shapes::new()?;
    let palette = Palette::new();
    let world = app.world_mut()?;
    world.insert_resource(settings);
    world.insert_resource(preset);
    world.spawn((
        Name::new("WorldWind"),
        WorldWind3d {
            direction: Vec2::new(0.82, 0.57).normalize(),
            speed: 6.5,
            gust_strength: 0.35,
            ..Default::default()
        },
    ));
    world.insert_resource(ShadowConfig3d {
        static_cascade_cache: true,
        cascade_resolution: 1536,
        shadow_distance: 123.0,
        softness: 1.7,
        ..Default::default()
    });
    spawn_atmosphere(world, target, preset, motion);
    spawn_landscape(world, &field)?;
    let lanterns = build_cafe(world, &shapes, &palette, &field)?;
    build_bridge(world, &shapes, &palette, &field);
    build_roadside(world, &shapes, &palette, &field)?;
    plant_groves(world, &field)?;
    build_cyclist(world, &shapes, &palette, field)?;

    world
        .non_send_mut::<RenderPassRegistry>()
        .register_post_process(
            PainterlyPostProcess::ID,
            PostProcessStage::BeforeToneMapping,
            PainterlyPostProcess::new(target, lanterns),
        )?;
    install_systems(app, motion)?;
    Ok(())
}

fn spawn_atmosphere(
    world: &mut World,
    target: RenderTarget,
    preset: TimePreset,
    motion: SceneMotion,
) {
    let cycle = DayNightCycle3d {
        time_of_day_hours: preset.hours(),
        paused: motion != SceneMotion::Interactive,
        day_length_seconds: 960.0,
        ..Default::default()
    };
    let mut sky = AtmosphericSky3d {
        star_intensity: 2.0,
        milky_way_intensity: 1.55,
        cirrus_coverage: 0.085,
        horizon_haze: 0.15,
        ..Default::default()
    };
    cycle.apply_to_sky(&mut sky);
    world.spawn((
        Name::new("Valley atmosphere"),
        cycle,
        sky,
        Fog3d {
            mode: FogMode3d::Exponential { density: 0.0036 },
            base_height: 1.5,
            height_falloff: 0.23,
            sun_scattering: Color::rgb(0.055, 0.032, 0.014),
            ..Default::default()
        },
    ));
    world.spawn((
        Name::new("Valley overlook"),
        BloomSettings {
            enabled: true,
            soft_knee: 0.0,
            mode: BloomMode::MipChain,
            threshold: 1.2,
            intensity: 0.16,
            radius: 19.0,
        },
        Camera {
            target,
            projection: CameraProjection::Perspective {
                fov_y: 49.0_f32.to_radians(),
                near: 0.15,
                far: None,
            },

            ..Camera::pbr_3d()
        },
        Transform::from_xyz(10.8, 7.7, 18.6).looking_at(Vec3::new(-0.8, 4.0, -12.2), Vec3::Y),
        GtaoSettings::default(),
        AutoExposure3d {
            exposure_compensation_ev: 0.55,
            low_light_bias_ev: -3.2,
            adaptation_speed_up: 6.0,
            adaptation_speed_down: 4.0,
            low_percentile: 0.20,
            high_percentile: 0.83,
            ..Default::default()
        },
    ));
    world.spawn((
        Name::new("Summer sun"),
        DayNightSunLight,
        DirectionalLight {
            shadows_enabled: true,
            ..Default::default()
        },
    ));
    world.spawn((
        Name::new("Moon"),
        DayNightMoonLight,
        DirectionalLight {
            shadows_enabled: true,
            ..Default::default()
        },
    ));
    world.spawn(AmbientLight::default());
    world.spawn((
        Name::new("Summer cumulus"),
        VolumetricClouds3d {
            coverage: 0.48,
            shadow_strength: 0.65,
            shadow_extent: 600.0,
            temporal_blend: 0.85,
            base_altitude: 140.0,
            layer_thickness: 320.0,
            cloud_scale: 0.0025,
            density: 0.032,
            anvil_bias: 0.44,
            weather_scale: 1.0 / 3200.0,
            weather_contrast: 1.08,
            ray_steps: 44,
            light_steps: 7,
            silver_lining: 0.66,
            detail_erosion: 0.47,
            ambient_tint: Color::rgb(0.92, 0.98, 1.0),
            ..Default::default()
        },
    ));
    world.spawn(VolumetricGodrays3d {
        intensity: 0.28,
        density: 0.018,
        temporal_blend: 0.85,
        max_distance: 125.0,
        ..Default::default()
    });
}

fn handle_keys(
    keys: Res<ButtonInput<KeyCode>>,
    mut settings: ResMut<PainterlySettings>,
    mut preset: ResMut<TimePreset>,
    mut clock: ResMut<RuntimeTimeSettings>,
    mut cycles: Query<&mut DayNightCycle3d>,
) {
    let mut next_preset = *preset;
    let style_key = [
        KeyCode::Digit1,
        KeyCode::Digit2,
        KeyCode::Digit3,
        KeyCode::Digit4,
        KeyCode::Digit5,
    ]
    .into_iter()
    .zip(PainterlyStyle::ALL)
    .find(|(key, _)| keys.just_pressed(*key));
    if let Some((_, style)) = style_key {
        if style == PainterlyStyle::NightCafe || settings.style == PainterlyStyle::NightCafe {
            next_preset = style.default_preset();
        }
        settings.style = style;
    }
    if keys.just_pressed(KeyCode::KeyS) {
        settings.split_screen = !settings.split_screen;
    }
    if keys.just_pressed(KeyCode::KeyT) {
        next_preset = next_preset.next();
    }
    if next_preset != *preset {
        *preset = next_preset;
        for mut cycle in &mut cycles {
            cycle.time_of_day_hours = preset.hours();
        }
    }
    if keys.just_pressed(KeyCode::Space) {
        let paused = !clock.paused();
        clock.set_paused(paused);
    }
}

fn srgb(hex: u32) -> Color {
    Color::from_srgb_u8((hex >> 16) as u8, (hex >> 8) as u8, hex as u8, 255)
}

fn falloff(start: f32, end: f32, x: f32) -> f32 {
    let f = ((x - start) / (end - start)).clamp(0.0, 1.0);
    f * f * (3.0 - 2.0 * f)
}

fn lane_x(z: f32) -> f32 {
    -5.9 + 3.25 * (0.077 * (z + 3.0)).sin() + 1.24 * (0.129 * z + 0.48).sin()
}

fn pond_radius(p: Vec2) -> f32 {
    let normalized = (p - POND) / POND_RADII;
    let irregularity = 1.0 + 0.07 * (p.y * 0.43).sin() + 0.047 * (p.x * 0.85 + p.y * 0.26).cos();
    normalized.length() * irregularity
}

fn landforms(p: Vec2) -> (f32, [u8; 4]) {
    let x = p.x;
    let z = p.y;
    let pond = pond_radius(p);
    let lane_delta = (x - lane_x(z)).abs();
    let rise = ((x - lane_x(z) + 2.0 * (z * 0.13).sin()).abs() - 11.0).max(0.0);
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
    let winding_lane = 1.0 - falloff(1.26, 2.15, lane_delta);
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

fn heightfield() -> DemoResult<Heightfield3dAsset> {
    let size = Vec2::splat(FIELD_SIZE);
    let mut heights = Vec::with_capacity(FIELD_SAMPLES * FIELD_SAMPLES);
    let mut splats = Vec::with_capacity(heights.capacity());
    let grid = |i| (i as f32 / (FIELD_SAMPLES - 1) as f32 - 0.5) * FIELD_SIZE;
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

fn ground(field: &Heightfield3dAsset, x: f32, z: f32) -> Vec3 {
    Vec3::new(
        x,
        field
            .sample_height(x, z)
            .expect("authored coordinates inside the valley"),
        z,
    )
}

fn spawn_landscape(world: &mut World, field: &Arc<Heightfield3dAsset>) -> DemoResult<()> {
    const SPLAT_SAMPLES: u32 = 181;
    let coord = |i| (i as f32 / (SPLAT_SAMPLES - 1) as f32 - 0.5) * FIELD_SIZE;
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
    let relief = ground_relief()?;
    let layers = [
        (0xc9ac7d, 2.1),
        (0x4f982c, 1.1),
        (0x659839, 1.5),
        (0xa38161, 1.9),
    ]
    .map(|(hex, uv_scale)| TerrainLayer3d {
        base_color: srgb(hex),
        ao_roughness_height_texture: Some(relief.clone()),
        uv_scale,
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
    terrain.settings.lod_rings = 5;
    terrain.settings.ring_grid_resolution = 96;
    let terrain = world
        .spawn((
            Name::new("Terraced heightfield"),
            terrain,
            ShadowMobility3d::Static,
        ))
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
    grass.settings.root_color = srgb(0x42782a);
    grass.settings.tip_color = srgb(0xa2d64a);
    grass.settings.dry_tip_color = srgb(0xe0cc66);
    grass.settings.subsurface_color = srgb(0xcfe15e);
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
            foam_color: srgb(0xcadfc0),
            foam_depth: 0.21,
            refraction_strength: 0.017,
            roughness: 0.16,
            ..Default::default()
        },
    ));
    Ok(())
}

fn ground_relief() -> DemoResult<AssetSlot<ImageAsset>> {
    const SIZE: u32 = 32;
    let pixels = (0..SIZE * SIZE)
        .flat_map(|i| {
            let u = TAU * (i % SIZE) as f32 / SIZE as f32;
            let v = TAU * (i / SIZE) as f32 / SIZE as f32;
            let grain = 0.5 + 0.5 * (u * 5.0 + v * 3.0).sin() * (u * 2.0 - v * 3.0).cos();
            [
                (237.0 + 18.0 * grain).round() as u8,
                (225.0 + 26.0 * grain).round() as u8,
                (90.0 + 54.0 * grain).round() as u8,
                255,
            ]
        })
        .collect::<Vec<_>>();
    Ok(AssetSlot::inline(ImageAsset::new(
        ImageExtent::new(SIZE, SIZE),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        pixels,
    )?))
}

fn plant_groves(world: &mut World, field: &Heightfield3dAsset) -> DemoResult<()> {
    let blossom = [
        (-7.9, 10.2),
        (-7.1, 1.0),
        (-12.2, -7.5),
        (-12.7, -17.3),
        (-10.2, -23.0),
        (-0.5, -18.7),
        (15.9, 2.4),
        (18.2, -10.2),
        (16.2, -22.2),
        (6.0, -21.9),
    ];
    let oak = [
        (-17.6, 11.0),
        (-17.5, -5.0),
        (-23.1, -8.1),
        (-26.4, -15.1),
        (-21.5, -22.9),
        (-17.6, -35.4),
        (-28.5, -41.2),
        (-11.9, -46.6),
        (-26.7, -56.3),
        (22.0, 9.0),
        (18.8, -0.8),
        (21.3, -13.8),
        (27.0, -9.2),
        (25.1, -22.5),
        (16.8, -28.7),
        (23.2, -36.9),
        (14.4, -46.7),
        (6.0, -49.4),
    ];
    let mut rng = DeterministicRng::from_seed(0x34_31_12);
    let pines: Vec<_> = (0..27)
        .map(|i| {
            let x = -55.0 + i as f32 * 4.25 + rng.range_f32(-1.7, 1.7);
            let z = -66.0 - 14.0 * (i as f32 * 0.32).sin() - rng.range_f32(-4.0, 11.0);
            (x, z)
        })
        .collect();
    for (species, seed, sites) in [
        (TreeSpecies3d::Yamazakura, 6611, blossom.as_slice()),
        (TreeSpecies3d::Oak, 797, oak.as_slice()),
        (TreeSpecies3d::Pine, 9112, pines.as_slice()),
    ] {
        let mut params = TreeParams::from_species(species, seed);
        match species {
            TreeSpecies3d::Yamazakura => {
                params.leaf_color = srgb(0xe47994);
                params.leaf_tip_color = srgb(0xffced4);
                params.leaf_cluster_size = 1.04;
            }
            TreeSpecies3d::Pine => {
                params.branch_levels = 3;
                params.canopy_density = 1.0;
                params.leaf_cluster_size = 1.54;
            }
            _ => {}
        }
        let tree = ProceduralTree3d::new(&params)?;
        let lods = tree.lods();
        let instances = sites
            .iter()
            .map(|&(x, z)| {
                let scale = Vec3::splat(rng.range_f32(0.70, 1.25));
                let rotation = Quat::from_rotation_y(rng.range_f32(0.0, TAU));
                let translation = ground(field, x, z) - Vec3::Y * 0.10;
                let wind = lods.wind_sway_instance(
                    rng.range_f32(0.0, TAU),
                    rng.range_f32(0.12, 0.27),
                    0.065,
                );
                MultiMesh3dInstance {
                    transform: Affine3A::from_scale_rotation_translation(
                        scale,
                        rotation,
                        translation,
                    ),
                    custom: wind.0,
                    ..Default::default()
                }
            })
            .collect::<Vec<_>>();
        tree.prepare(world)?.spawn_grove(
            world,
            MultiMesh3dInstances::new(instances)?,
            [34.0, 68.0],
        )?;
    }
    Ok(())
}

struct Shapes {
    cube: Arc<MeshAsset>,
    sphere: Arc<MeshAsset>,
    cylinder: Arc<MeshAsset>,
}

impl Shapes {
    fn new() -> DemoResult<Self> {
        Ok(Self {
            cube: geometry::cuboid(Vec3::ONE)?,
            sphere: geometry::sphere(1.0, 16, 12)?,
            cylinder: geometry::cylinder(1.0, 1.0, 16)?,
        })
    }
}

struct Palette {
    plaster: StandardMaterial,
    timber: StandardMaterial,
    cedar: StandardMaterial,
    roof: StandardMaterial,
    roof_ridge: StandardMaterial,
    stone: StandardMaterial,
    porcelain: StandardMaterial,
    metal: StandardMaterial,
    rubber: StandardMaterial,
    shoji: StandardMaterial,
    lantern: StandardMaterial,
    red: StandardMaterial,
    green: StandardMaterial,
    sky_blue: StandardMaterial,
    trousers: StandardMaterial,
    straw: StandardMaterial,
    skin: StandardMaterial,
    cream: StandardMaterial,
}

impl Palette {
    fn new() -> Self {
        let matte = |hex| StandardMaterial::matte(srgb(hex), 0.79);
        Self {
            plaster: matte(0xe6c69c),
            timber: matte(0x654033),
            cedar: matte(0xa97850),
            roof: StandardMaterial::from_color(srgb(0x243649))
                .roughness(0.61)
                .metallic(0.04),
            roof_ridge: StandardMaterial::from_color(srgb(0x3d5970))
                .roughness(0.53)
                .metallic(0.04),
            stone: matte(0x928979),
            porcelain: matte(0xece2c9),
            metal: StandardMaterial::from_color(srgb(0x666461))
                .roughness(0.40)
                .metallic(0.60),
            rubber: matte(0x252631),
            shoji: StandardMaterial::matte(srgb(0xf7d5a2), 0.63)
                .emissive(Vec3::new(0.52, 0.234, 0.071)),
            lantern: StandardMaterial::matte(srgb(0xffbb5c), 0.42)
                .emissive(Vec3::new(4.25, 1.52, 0.26)),
            red: StandardMaterial::from_color(srgb(0xbc3533))
                .roughness(0.49)
                .metallic(0.10),
            green: matte(0x326d66),
            sky_blue: matte(0x599edb),
            trousers: matte(0x394861),
            straw: matte(0xe7bf6f),
            skin: matte(0xd7986d),
            cream: matte(0xfbebc8),
        }
    }
}

struct Group<'a> {
    world: &'a mut World,
    shapes: &'a Shapes,
    parent: Entity,
    mobility: ShadowMobility3d,
}

impl<'a> Group<'a> {
    fn new(world: &'a mut World, shapes: &'a Shapes, name: &str, position: Vec3) -> Self {
        let parent = world
            .spawn((
                Name::new(name.to_owned()),
                Transform::from_translation(position),
            ))
            .id();
        Self {
            world,
            shapes,
            parent,
            mobility: ShadowMobility3d::Static,
        }
    }

    fn mesh(
        &mut self,
        mesh: Arc<MeshAsset>,
        material: &StandardMaterial,
        transform: Transform,
    ) -> Entity {
        self.world
            .spawn((
                ChildOf(self.parent),
                Mesh3d::from_mesh(mesh),
                self.mobility,
                material.clone(),
                transform,
            ))
            .id()
    }

    fn block(&mut self, p: Vec3, size: Vec3, material: &StandardMaterial) -> Entity {
        self.mesh(
            self.shapes.cube.clone(),
            material,
            local_pose(p, Quat::IDENTITY, size),
        )
    }

    fn ellipsoid(&mut self, p: Vec3, radii: Vec3, material: &StandardMaterial) -> Entity {
        self.mesh(
            self.shapes.sphere.clone(),
            material,
            local_pose(p, Quat::IDENTITY, radii),
        )
    }

    fn column(&mut self, p: Vec3, radius: f32, height: f32, material: &StandardMaterial) -> Entity {
        self.mesh(
            self.shapes.cylinder.clone(),
            material,
            local_pose(p, Quat::IDENTITY, Vec3::new(radius, height, radius)),
        )
    }

    fn strut(&mut self, a: Vec3, b: Vec3, radius: f32, material: &StandardMaterial) -> Entity {
        self.mesh(
            self.shapes.cylinder.clone(),
            material,
            span(a, b, radius, radius),
        )
    }

    fn beam(&mut self, a: Vec3, b: Vec3, width: f32, material: &StandardMaterial) -> Entity {
        self.mesh(self.shapes.cube.clone(), material, span(a, b, width, width))
    }
}

fn local_pose(translation: Vec3, rotation: Quat, scale: Vec3) -> Transform {
    Transform {
        translation,
        rotation,
        scale,
    }
}

fn span(a: Vec3, b: Vec3, width: f32, depth: f32) -> Transform {
    let axis = b - a;
    local_pose(
        (a + b) * 0.5,
        Quat::from_rotation_arc(Vec3::Y, axis.normalize()),
        Vec3::new(width, axis.length(), depth),
    )
}

fn build_cafe(
    world: &mut World,
    shapes: &Shapes,
    palette: &Palette,
    field: &Heightfield3dAsset,
) -> DemoResult<[Vec3; 3]> {
    let site = ground(field, CAFE.x, CAFE.y);
    let mut cafe = Group::new(world, shapes, "Willow Cafe", site);
    cafe.block(
        Vec3::new(0., 0.01, 0.),
        Vec3::new(8.1, 0.75, 5.6),
        &palette.stone,
    );
    cafe.block(
        Vec3::new(0., 1.61, 0.),
        Vec3::new(7.7, 2.55, 5.16),
        &palette.plaster,
    );
    cafe.block(
        Vec3::new(0., 0.31, 3.08),
        Vec3::new(8.6, 0.22, 1.28),
        &palette.cedar,
    );
    for (y, z, depth) in [(0.06, 3.95, 0.47), (0.17, 3.71, 0.43)] {
        cafe.block(
            Vec3::new(0., y, z),
            Vec3::new(2.37, 0.13, depth),
            &palette.stone,
        );
    }
    for x in [-3.83, -2.55, -1.20, 1.20, 2.55, 3.83] {
        cafe.block(
            Vec3::new(x, 1.56, 2.62),
            Vec3::new(0.15, 2.59, 0.16),
            &palette.timber,
        );
    }
    for y in [0.44, 1.02, 2.33, 2.82] {
        cafe.block(
            Vec3::new(0., y, 2.62),
            Vec3::new(7.84, 0.14, 0.15),
            &palette.timber,
        );
    }
    for x in [-2.94, -1.78, 1.78, 2.94] {
        shoji(
            &mut cafe,
            Vec3::new(x, 1.64, 2.67),
            &palette.shoji,
            &palette.timber,
        );
    }
    cafe.block(
        Vec3::new(0., 1.36, 2.655),
        Vec3::new(1.97, 1.96, 0.14),
        &palette.timber,
    );
    for x in [-0.49, 0.49] {
        shoji(
            &mut cafe,
            Vec3::new(x, 1.64, 2.75),
            &palette.shoji,
            &palette.cedar,
        );
        cafe.block(
            Vec3::new(x, 0.68, 2.76),
            Vec3::new(0.89, 0.52, 0.08),
            &palette.cedar,
        );
    }
    for x in [-0.12, 0.12] {
        cafe.block(
            Vec3::new(x, 1.19, 2.83),
            Vec3::new(0.055, 0.15, 0.055),
            &palette.metal,
        );
    }
    // Green noren with a small sun-and-water emblem over the double door.
    for x in [-0.65, 0., 0.65] {
        cafe.block(
            Vec3::new(x, 2.26, 2.91),
            Vec3::new(0.63, 0.48, 0.035),
            &palette.green,
        );
        cafe.ellipsoid(
            Vec3::new(x, 2.31, 2.934),
            Vec3::new(0.077, 0.077, 0.009),
            &palette.cream,
        );
        cafe.block(
            Vec3::new(x, 2.18, 2.934),
            Vec3::new(0.26, 0.024, 0.014),
            &palette.cream,
        );
    }
    cafe.strut(
        Vec3::new(-1.15, 2.52, 2.91),
        Vec3::new(1.15, 2.52, 2.91),
        0.039,
        &palette.cedar,
    );
    for z in [-1.48, 0.0, 1.48] {
        cafe.block(
            Vec3::new(3.89, 1.63, z),
            Vec3::new(0.13, 2.54, 0.13),
            &palette.timber,
        );
        let x = 3.97;
        cafe.block(
            Vec3::new(x, 1.6, z + 0.53),
            Vec3::new(0.10, 1.13, 0.83),
            &palette.shoji,
        );
        for y in [1.13, 1.59, 2.07] {
            cafe.block(
                Vec3::new(x + 0.053, y, z + 0.53),
                Vec3::new(0.05, 0.055, 0.94),
                &palette.timber,
            );
        }
    }
    for x in [-4.03, 4.03] {
        cafe.block(
            Vec3::new(x, 1.58, 3.40),
            Vec3::new(0.16, 2.48, 0.16),
            &palette.timber,
        );
    }
    cafe.block(
        Vec3::new(0., 2.77, 3.40),
        Vec3::new(8.7, 0.17, 0.18),
        &palette.timber,
    );

    // Triangular plaster gables, rolled tiles, eaves, and the center ridge cap.
    let eave = 2.88;
    let ridge = 4.46;
    let slope_depth = 3.62;
    let rise: f32 = ridge - eave;
    let roof_span = rise.hypot(slope_depth);
    for side in [-1.0, 1.0] {
        let x = side * 3.87;
        let mut vertices = vec![
            Vec3::new(x, eave - 0.08, -2.65),
            Vec3::new(x, ridge - 0.10, 0.0),
            Vec3::new(x, eave - 0.08, 2.65),
        ];
        if side < 0.0 {
            vertices.swap(0, 2);
        }
        let gable = MeshAsset::new(
            vertices,
            vec![0, 1, 2],
            MeshAttributes {
                normals: Some(vec![Vec3::X * side; 3]),
                ..Default::default()
            },
        )?;
        cafe.mesh(Arc::new(gable), &palette.plaster, Transform::default());
        let slab = local_pose(
            Vec3::new(0., (eave + ridge) * 0.5, side * slope_depth * 0.5),
            Quat::from_rotation_x(side * rise.atan2(slope_depth)),
            Vec3::new(9.0, 0.19, roof_span),
        );
        cafe.mesh(shapes.cube.clone(), &palette.roof, slab);
        cafe.block(
            Vec3::new(0., eave + 0.009, side * slope_depth),
            Vec3::new(9.14, 0.14, 0.14),
            &palette.roof_ridge,
        );
        for tile in -16..=16 {
            let x = tile as f32 * 0.277;
            cafe.strut(
                Vec3::new(x, ridge + 0.109, 0.0),
                Vec3::new(x, eave + 0.112, side * slope_depth),
                0.053,
                &palette.roof_ridge,
            );
        }
        for row in 1..7 {
            let f = row as f32 / 7.0;
            cafe.block(
                Vec3::new(0.0, ridge + 0.095 - rise * f, side * slope_depth * f),
                Vec3::new(9.00, 0.047, 0.046),
                &palette.roof,
            );
        }
    }
    cafe.strut(
        Vec3::new(-4.59, ridge + 0.13, 0.),
        Vec3::new(4.59, ridge + 0.13, 0.),
        0.145,
        &palette.roof_ridge,
    );
    for x in [-4.55, 4.55] {
        cafe.ellipsoid(
            Vec3::new(x, ridge + 0.18, 0.),
            Vec3::new(0.18, 0.22, 0.15),
            &palette.roof_ridge,
        );
    }

    let lamps = [
        Vec3::new(-2.98, 2.26, 3.18),
        Vec3::new(0.0, 2.58, 3.40),
        Vec3::new(2.98, 2.26, 3.18),
    ];
    for (index, p) in lamps.into_iter().enumerate() {
        cafe.strut(
            p + Vec3::Y * 0.21,
            p + Vec3::Y * 0.48,
            0.022,
            &palette.metal,
        );
        cafe.ellipsoid(p, Vec3::new(0.19, 0.25, 0.19), &palette.lantern);
        for y in [-0.205, 0.205] {
            cafe.column(p + Vec3::Y * y, 0.123, 0.042, &palette.timber);
        }
        for y in [-0.088, 0.0, 0.088] {
            cafe.column(p + Vec3::Y * y, 0.192 - y.abs() * 0.13, 0.015, &palette.red);
        }
        cafe.world.spawn((
            ChildOf(cafe.parent),
            Transform::from_translation(p + Vec3::Z * 0.21),
            PointLight {
                color: Color::rgb(1.0, 0.49, 0.16),
                intensity: if index == 1 { 27.0 } else { 43.0 },
                range: 7.5,
                ..Default::default()
            },
        ));
    }
    Ok(lamps.map(|local| site + local))
}

fn shoji(group: &mut Group<'_>, p: Vec3, paper: &StandardMaterial, wood: &StandardMaterial) {
    group.block(p, Vec3::new(0.86, 1.20, 0.065), paper);
    for x in [-0.43, -0.14, 0.14, 0.43] {
        group.block(
            p + Vec3::new(x, 0., 0.047),
            Vec3::new(0.036, 1.26, 0.047),
            wood,
        );
    }
    for y in [-0.60, -0.30, 0.0, 0.30, 0.60] {
        group.block(
            p + Vec3::new(0., y, 0.049),
            Vec3::new(0.90, 0.036, 0.047),
            wood,
        );
    }
}

fn build_bridge(world: &mut World, shapes: &Shapes, palette: &Palette, field: &Heightfield3dAsset) {
    let z = -10.5;
    let a = ground(field, -2.6, z) + Vec3::Y * 0.13;
    let b = ground(field, 12.2, z) + Vec3::Y * 0.12;
    let deck = |t: f32| a.lerp(b, t) + Vec3::Y * ((t * std::f32::consts::PI).sin() * 1.25);
    let mut bridge = Group::new(world, shapes, "Arched cedar footbridge", Vec3::ZERO);
    let planks = 35;
    let pitch = (b.x - a.x) / planks as f32;
    for i in 0..planks {
        let t = (i as f32 + 0.5) / planks as f32;
        let p = deck(t);
        let axis = deck((i + 1) as f32 / planks as f32) - deck(i as f32 / planks as f32);
        let plank = local_pose(
            p,
            Quat::from_rotation_z(axis.y.atan2(axis.x)),
            Vec3::new(pitch * 0.965, 0.105, 2.02),
        );
        bridge.mesh(
            shapes.cube.clone(),
            if i % 5 == 1 {
                &palette.timber
            } else {
                &palette.cedar
            },
            plank,
        );
    }
    for side in [-0.92, 0.92] {
        let offset = Vec3::Z * side;
        for i in 0..14 {
            let a = deck(i as f32 / 14.0) + offset;
            let b = deck((i + 1) as f32 / 14.0) + offset;
            for (height, width) in [(-0.14, 0.21), (0.45, 0.092), (0.86, 0.14)] {
                bridge.beam(
                    a + Vec3::Y * height,
                    b + Vec3::Y * height,
                    width,
                    &palette.timber,
                );
            }
        }
        for i in 0..=7 {
            let p = deck(i as f32 / 7.0) + offset;
            bridge.block(
                p + Vec3::Y * 0.36,
                Vec3::new(0.15, 1.16, 0.15),
                &palette.timber,
            );
            bridge.block(
                p + Vec3::Y * 0.95,
                Vec3::new(0.22, 0.075, 0.22),
                &palette.cedar,
            );
        }
        for t in [0.12, 0.88] {
            let p = deck(t) + offset;
            bridge.beam(
                p - Vec3::Y * 0.12,
                Vec3::new(p.x, WATER_LEVEL - 0.5, p.z),
                0.24,
                &palette.timber,
            );
        }
    }
    for p in [a, b] {
        bridge.block(
            p - Vec3::Y * 0.14,
            Vec3::new(0.85, 0.24, 2.11),
            &palette.stone,
        );
    }
}

fn build_roadside(
    world: &mut World,
    shapes: &Shapes,
    palette: &Palette,
    field: &Heightfield3dAsset,
) -> DemoResult<()> {
    let mut rng = DeterministicRng::from_seed(0x9E1A_1124);
    let mut road = Group::new(world, shapes, "Lane markers and verge flowers", Vec3::ZERO);
    for z in [-24.1, -15.5, -5.9, 0.9, 8.8, 15.6, 22.8] {
        let p = ground(field, lane_x(z) - 1.92, z);
        road.block(
            p + Vec3::Y * 0.16,
            Vec3::new(0.28, 0.49, 0.29),
            &palette.stone,
        );
        road.block(
            p + Vec3::Y * 0.36,
            Vec3::new(0.27, 0.10, 0.28),
            &palette.porcelain,
        );
    }
    for _ in 0..53 {
        let z = rng.range_f32(-13.0, 17.0);
        let side = if rng.next_u32().is_multiple_of(2) {
            -1.0
        } else {
            1.0
        };
        let x = lane_x(z) + rng.range_f32(1.85, 4.35) * side;
        let p = ground(field, x, z);
        if p.y < 0.20 {
            continue;
        }
        let h = rng.range_f32(0.16, 0.44);
        let stalk = p + Vec3::new(0.035, h, 0.018);
        road.strut(p, stalk, 0.013, &palette.green);
        for i in 0..4 {
            let angle = i as f32 * FRAC_PI_2;
            let offset = Vec3::new(angle.cos(), 0., angle.sin()) * 0.045;
            road.ellipsoid(
                stalk + offset,
                Vec3::new(0.044, 0.025, 0.044),
                &palette.cream,
            );
        }
        road.ellipsoid(stalk + Vec3::Y * 0.021, Vec3::splat(0.029), &palette.straw);
    }
    for _ in 0..33 {
        let angle = rng.range_f32(0.0, TAU);
        let p = POND + Vec2::new(angle.cos(), angle.sin()) * POND_RADII * rng.range_f32(0.94, 1.12);
        let p = ground(field, p.x, p.y);
        let size = rng.range_f32(0.11, 0.38);
        road.ellipsoid(p, Vec3::new(size * 1.5, size * 0.50, size), &palette.stone);
    }

    let origin = ground(field, lane_x(8.4) + 2.08, 8.4);
    let mut mail = Group::new(road.world, shapes, "Vermilion postbox", origin);
    mail.column(Vec3::new(0., 0.12, 0.), 0.32, 0.24, &palette.stone);
    mail.column(Vec3::new(0., 0.64, 0.), 0.24, 1.10, &palette.red);
    mail.ellipsoid(
        Vec3::new(0., 1.19, 0.),
        Vec3::new(0.279, 0.095, 0.279),
        &palette.red,
    );
    mail.block(
        Vec3::new(0.04, 0.99, 0.219),
        Vec3::new(0.29, 0.065, 0.069),
        &palette.rubber,
    );
    for (y, width) in [(0.85, 0.13), (0.80, 0.13), (0.76, 0.025)] {
        mail.block(
            Vec3::new(0.035, y, 0.230),
            Vec3::new(width, 0.025, 0.02),
            &palette.cream,
        );
    }

    let z = 2.0;
    let site = ground(field, lane_x(z) - 3.79, z);
    let mut stop = Group::new(mail.world, shapes, "Countryside bus stop", site);
    stop.block(
        Vec3::new(0., 0.035, 0.),
        Vec3::new(2.35, 0.17, 1.30),
        &palette.stone,
    );
    for x in [-1.04, 1.04] {
        for z in [-0.55, 0.55] {
            stop.block(
                Vec3::new(x, 1.12, z),
                Vec3::new(0.13, 2.22, 0.13),
                &palette.timber,
            );
        }
    }
    stop.mesh(
        shapes.cube.clone(),
        &palette.roof,
        local_pose(
            Vec3::new(0., 2.26, 0.),
            Quat::from_rotation_x(-0.15),
            Vec3::new(2.71, 0.16, 1.64),
        ),
    );
    for i in 0..9 {
        stop.block(
            Vec3::new(i as f32 * 0.226 - 0.90, 1.02, -0.55),
            Vec3::new(0.210, 1.52, 0.082),
            &palette.cedar,
        );
    }
    stop.block(
        Vec3::new(0., 0.51, -0.18),
        Vec3::new(1.88, 0.12, 0.48),
        &palette.timber,
    );
    stop.block(
        Vec3::new(0., 0.77, -0.39),
        Vec3::new(1.88, 0.13, 0.11),
        &palette.timber,
    );
    stop.column(Vec3::new(1.62, 0.95, 0.22), 0.046, 1.9, &palette.metal);
    stop.ellipsoid(
        Vec3::new(1.62, 1.91, 0.22),
        Vec3::new(0.24, 0.29, 0.043),
        &palette.green,
    );
    stop.block(
        Vec3::new(1.62, 1.95, 0.26),
        Vec3::new(0.24, 0.090, 0.020),
        &palette.porcelain,
    );
    for x in [1.55, 1.70] {
        stop.ellipsoid(
            Vec3::new(x, 1.885, 0.267),
            Vec3::new(0.027, 0.027, 0.014),
            &palette.porcelain,
        );
    }
    power_lines(stop.world, shapes, palette, field)
}

fn power_lines(
    world: &mut World,
    shapes: &Shapes,
    palette: &Palette,
    field: &Heightfield3dAsset,
) -> DemoResult<()> {
    let mut utility = Group::new(world, shapes, "Catenary power line", Vec3::ZERO);
    let mut tops = Vec::new();
    for (i, z) in [23.0, 11.5, -1.9, -17.0, -35.1, -56.3, -74.0]
        .into_iter()
        .enumerate()
    {
        let p = ground(field, lane_x(z) - 2.65, z);
        let top = p + Vec3::Y * (5.9 + (i % 3) as f32 * 0.32);
        utility.strut(
            p - Vec3::Y * 0.14,
            top + Vec3::Y * 0.29,
            0.132,
            &palette.timber,
        );
        utility.column(p + Vec3::Y * 0.20, 0.174, 0.58, &palette.stone);
        utility.block(top, Vec3::new(1.42, 0.125, 0.15), &palette.timber);
        utility.beam(
            top - Vec3::Y * 0.49,
            top + Vec3::X * 0.53,
            0.07,
            &palette.timber,
        );
        utility.beam(
            top - Vec3::Y * 0.49,
            top - Vec3::X * 0.53,
            0.07,
            &palette.timber,
        );
        let insulators = [
            Vec3::new(-0.56, 0.21, 0.),
            Vec3::new(0., 0.46, 0.),
            Vec3::new(0.56, 0.21, 0.),
        ]
        .map(|offset| top + offset);
        for p in insulators {
            utility.column(p - Vec3::Y * 0.062, 0.069, 0.138, &palette.porcelain);
            utility.ellipsoid(
                p - Vec3::Y * 0.021,
                Vec3::new(0.094, 0.039, 0.094),
                &palette.porcelain,
            );
        }
        tops.push(insulators);
    }
    for pairs in tops.windows(2) {
        for (a, b) in pairs[0].into_iter().zip(pairs[1]) {
            let length = Vec2::new(b.x - a.x, b.z - a.z).length();
            let sag = 0.06 * length;
            let catenary_scale = length * length / (8.0 * sag);
            let points = std::array::from_fn::<_, 7, _>(|i| {
                let t = i as f32 / 6.0;
                let y = catenary_scale
                    * (((t - 0.5) * length / catenary_scale).cosh()
                        - (0.5 * length / catenary_scale).cosh());
                a.lerp(b, t) + Vec3::Y * y
            });
            let spline = Spline3d::try_catmull_rom(points, CatmullRomKind::Centripetal, false)?;
            let cable = cable_mesh(&spline)?;
            utility.mesh(Arc::new(cable), &palette.rubber, Transform::default());
        }
    }
    Ok(())
}

fn cable_mesh(path: &Spline3d) -> DemoResult<MeshAsset> {
    const SIDES: u32 = 6;
    const SEGMENTS: u32 = 26;
    let mut positions = Vec::new();
    let mut normals = Vec::new();
    let mut indices = Vec::new();
    for segment in 0..=SEGMENTS {
        let frame = path.sample_frame(segment as f32 / SEGMENTS as f32);
        for side in 0..SIDES {
            let (s, c) = (TAU * side as f32 / SIDES as f32).sin_cos();
            let normal = frame.normal * c + frame.binormal * s;
            positions.push(frame.position + normal * 0.023);
            normals.push(normal.normalize());
            if segment < SEGMENTS {
                let a = segment * SIDES + side;
                let b = segment * SIDES + (side + 1) % SIDES;
                indices.extend_from_slice(&[a, b, a + SIDES, b, b + SIDES, a + SIDES]);
            }
        }
    }
    Ok(MeshAsset::new(
        positions,
        indices,
        MeshAttributes {
            normals: Some(normals),
            ..Default::default()
        },
    )?)
}

const WHEEL_RADIUS: f32 = 0.355;
const CYCLE_SPEED: f32 = 4.25;
const CRANK: Vec3 = Vec3::new(-0.13, 0.45, 0.0);
const SADDLE: Vec3 = Vec3::new(-0.32, 0.91, 0.0);
const REAR_HUB: Vec3 = Vec3::new(-0.73, WHEEL_RADIUS, 0.0);
const FRONT_HUB: Vec3 = Vec3::new(0.73, WHEEL_RADIUS, 0.0);

#[derive(Component)]
struct Cyclist {
    route: Spline3d,
    field: Arc<Heightfield3dAsset>,
}

impl Cyclist {
    fn pose(&self, distance: f32) -> Transform {
        let t = self.route.distance_to_t(distance);
        let p = self.route.sample_position(t);
        let direction = self.route.sample_tangent(t);
        let f = Vec3::new(direction.x, 0.0, direction.z).normalize();
        let position = ground(&self.field, p.x, p.z);
        let a = ground(&self.field, p.x - f.x * 0.63, p.z - f.z * 0.63);
        let b = ground(&self.field, p.x + f.x * 0.63, p.z + f.z * 0.63);
        let forward = (b - a).normalize();
        let side = forward.cross(Vec3::Y).normalize();
        let up = side.cross(forward);
        local_pose(
            position + Vec3::Y * 0.016,
            Quat::from_mat3(&Mat3::from_cols(forward, up, side)),
            Vec3::ONE,
        )
    }
}

#[derive(Clone, Copy, Component)]
enum CyclePart {
    Wheel(Vec3),
    Thigh(f32),
    Calf(f32),
    Shoe(f32),
    Ribbon(f32),
}

impl CyclePart {
    fn pose(self, seconds: f32) -> Transform {
        let crank_angle = -seconds * 6.4 + 0.66;
        let leg = |side: f32| {
            let (s, c) = (crank_angle
                + if side < 0.0 {
                    std::f32::consts::PI
                } else {
                    0.0
                })
            .sin_cos();
            let hip = Vec3::new(-0.25, 1.03, side * 0.15);
            let ankle = CRANK + Vec3::new(c * 0.16 + 0.045, s * 0.16 + 0.061, side * 0.17);
            // Two equal-length segments bend the knee forward in the sagittal plane.
            let axis = ankle - hip;
            let flex = (0.361_f32.powi(2) - 0.25 * axis.length_squared())
                .max(0.0)
                .sqrt();
            let knee = hip.lerp(ankle, 0.5) + Vec3::new(-axis.y, axis.x, 0.0).normalize() * flex;
            (hip, knee, ankle)
        };
        match self {
            Self::Wheel(hub) => local_pose(
                hub,
                Quat::from_rotation_z(-CYCLE_SPEED * seconds / WHEEL_RADIUS),
                Vec3::ONE,
            ),
            Self::Thigh(side) => {
                let (hip, knee, _) = leg(side);
                span(hip, knee, 0.079, 0.081)
            }
            Self::Calf(side) => {
                let (_, knee, ankle) = leg(side);
                span(knee, ankle, 0.047, 0.049)
            }
            Self::Shoe(side) => {
                let (_, _, ankle) = leg(side);
                local_pose(
                    ankle + Vec3::new(0.039, -0.024, 0.0),
                    Quat::from_rotation_z(0.11 * crank_angle.sin()),
                    Vec3::new(0.143, 0.070, 0.104),
                )
            }
            Self::Ribbon(side) => {
                let start = Vec3::new(-0.081, 1.56, side * 0.041);
                let flutter = (seconds * 8.4 + side).sin() * 0.083;
                let end = Vec3::new(-0.49, 1.53 + flutter, side * 0.087 + flutter * 0.31);
                span(start, end, 0.027, 0.014)
            }
        }
    }
}

fn build_cyclist(
    world: &mut World,
    shapes: &Shapes,
    palette: &Palette,
    field: Arc<Heightfield3dAsset>,
) -> DemoResult<()> {
    let lane = [
        (8.7, -0.26),
        (4.0, -0.24),
        (-4.5, -0.14),
        (-13.0, 0.32),
        (-23.0, 0.26),
        (-33.0, 0.05),
        (-39.0, -4.8),
        (-29.0, -7.5),
        (-15.0, -6.1),
        (-1.0, -6.15),
        (12.5, -5.9),
        (21.3, -2.4),
        (17.0, 0.35),
    ];
    let points = lane.map(|(z, offset)| ground(&field, lane_x(z) + offset, z));
    let route = Spline3d::try_catmull_rom(points, CatmullRomKind::Centripetal, true)?;
    let cyclist = Cyclist { route, field };
    let transform = cyclist.pose(0.0);
    let mut bike = Group::new(
        world,
        shapes,
        "Cyclist on a vintage bicycle",
        transform.translation,
    );
    bike.mobility = ShadowMobility3d::Dynamic;
    bike.world
        .entity_mut(bike.parent)
        .insert((cyclist, transform));
    bike.world.spawn((
        ChildOf(bike.parent),
        Transform::from_translation(Vec3::new(0., 0.29, 0.)),
        WorldInteractor3d {
            shape: InteractorShape3d::Capsule {
                half_height: 0.73,
                radius: 0.66,
                axis: Vec3::X,
            },
            radius_falloff: 1.31,
            bend_strength: 1.6,
            wake_strength: 0.0,
            ..Default::default()
        },
    ));

    let tire = geometry::torus(0.329, 0.028, 36, 10)?;
    let rim = geometry::torus(0.312, 0.014, 34, 8)?;
    for hub in [REAR_HUB, FRONT_HUB] {
        let part = CyclePart::Wheel(hub);
        let root = bike
            .world
            .spawn((ChildOf(bike.parent), part, part.pose(0.0)))
            .id();
        let mut wheel = Group {
            world: bike.world,
            shapes,
            parent: root,
            mobility: bike.mobility,
        };
        let wheel_axis = Quat::from_rotation_x(FRAC_PI_2);
        wheel.mesh(
            tire.clone(),
            &palette.rubber,
            local_pose(Vec3::ZERO, wheel_axis, Vec3::ONE),
        );
        for z in [-0.025, 0.025] {
            wheel.mesh(
                rim.clone(),
                &palette.metal,
                local_pose(Vec3::Z * z, wheel_axis, Vec3::ONE),
            );
        }
        for i in 0..14 {
            let (s, c) = (TAU * i as f32 / 14.0).sin_cos();
            wheel.strut(
                Vec3::new(0.0, 0.0, if i % 2 == 0 { -0.054 } else { 0.054 }),
                Vec3::new(c * 0.307, s * 0.307, 0.0),
                0.0072,
                &palette.metal,
            );
        }
        wheel.mesh(
            shapes.cylinder.clone(),
            &palette.metal,
            local_pose(Vec3::ZERO, wheel_axis, Vec3::new(0.049, 0.146, 0.049)),
        );
    }
    let head_tube = Vec3::new(0.49, 0.79, 0.0);
    let stem = Vec3::new(0.42, 1.08, 0.0);
    for (a, b, radius) in [
        (SADDLE, CRANK, 0.042),
        (head_tube, CRANK, 0.040),
        (SADDLE, head_tube - Vec3::Y * 0.028, 0.033),
    ] {
        bike.strut(a, b, radius, &palette.green);
    }
    for z in [-0.060, 0.060] {
        let side = Vec3::Z * z;
        for (a, b) in [
            (CRANK, REAR_HUB),
            (SADDLE - Vec3::Y * 0.12, REAR_HUB),
            (head_tube, FRONT_HUB),
        ] {
            bike.strut(a + side, b + side, 0.024, &palette.green);
        }
    }
    bike.strut(head_tube, stem, 0.029, &palette.metal);
    bike.ellipsoid(
        SADDLE + Vec3::Y * 0.053,
        Vec3::new(0.142, 0.036, 0.092),
        &palette.rubber,
    );
    bike.mesh(
        shapes.cylinder.clone(),
        &palette.metal,
        local_pose(
            CRANK,
            Quat::from_rotation_x(FRAC_PI_2),
            Vec3::new(0.12, 0.043, 0.12),
        ),
    );
    for z in [-0.265, 0.265] {
        let grip = Vec3::new(0.43, 1.10, z);
        bike.strut(stem, grip, 0.021, &palette.metal);
        bike.strut(
            grip - Vec3::Z * z.signum() * 0.089,
            grip + Vec3::Z * z.signum() * 0.031,
            0.027,
            &palette.rubber,
        );
        let shoulder = Vec3::new(-0.15, 1.32, z.signum() * 0.125);
        let elbow = Vec3::new(0.053, 1.12, z.signum() * 0.225);
        bike.strut(shoulder, elbow, 0.059, &palette.sky_blue);
        bike.strut(elbow, grip, 0.035, &palette.skin);
        bike.ellipsoid(grip, Vec3::new(0.049, 0.043, 0.044), &palette.skin);
    }
    // Woven handlebar basket with open top and a small chrome headlamp below.
    let basket = Vec3::new(0.70, 0.96, 0.0);
    bike.block(
        basket - Vec3::Y * 0.11,
        Vec3::new(0.32, 0.045, 0.40),
        &palette.cedar,
    );
    for side in [-1.0, 1.0] {
        for i in 0..5 {
            let y = -0.093 + i as f32 * 0.049;
            let width = 0.167 + 0.18 * (y + 0.093);
            bike.block(
                basket + Vec3::new(0., y, side * (width + 0.027)),
                Vec3::new(width * 2.0, 0.033, 0.022),
                &palette.straw,
            );
            bike.block(
                basket + Vec3::new(side * width, y, 0.),
                Vec3::new(0.023, 0.032, (width + 0.027) * 2.0),
                &palette.cedar,
            );
        }
        for x in [-0.12, -0.06, 0.0, 0.06, 0.12] {
            bike.strut(
                basket + Vec3::new(x, -0.11, side * 0.184),
                basket + Vec3::new(x * 1.18, 0.116, side * 0.233),
                0.012,
                &palette.cedar,
            );
        }
    }
    bike.ellipsoid(
        Vec3::new(0.69, 0.73, 0.0),
        Vec3::new(0.065, 0.058, 0.061),
        &palette.metal,
    );
    bike.ellipsoid(
        Vec3::new(0.735, 0.739, 0.0),
        Vec3::new(0.026, 0.047, 0.051),
        &palette.cream,
    );

    bike.ellipsoid(
        Vec3::new(-0.24, 1.025, 0.0),
        Vec3::new(0.170, 0.098, 0.180),
        &palette.trousers,
    );
    bike.mesh(
        shapes.sphere.clone(),
        &palette.sky_blue,
        local_pose(
            Vec3::new(-0.12, 1.215, 0.0),
            Quat::from_rotation_z(-0.37),
            Vec3::new(0.132, 0.258, 0.175),
        ),
    );
    bike.strut(
        Vec3::new(-0.043, 1.36, 0.),
        Vec3::new(0.016, 1.47, 0.),
        0.048,
        &palette.skin,
    );
    bike.ellipsoid(
        Vec3::new(0.037, 1.515, 0.),
        Vec3::new(0.103, 0.128, 0.103),
        &palette.skin,
    );
    bike.ellipsoid(
        Vec3::new(-0.020, 1.545, 0.),
        Vec3::new(0.097, 0.110, 0.115),
        &palette.timber,
    );
    bike.ellipsoid(
        Vec3::new(0.127, 1.507, 0.),
        Vec3::new(0.034, 0.024, 0.025),
        &palette.skin,
    );
    for side in [-1.0, 1.0] {
        bike.ellipsoid(
            Vec3::new(0.100, 1.547, side * 0.074),
            Vec3::new(0.016, 0.013, 0.011),
            &palette.rubber,
        );
        for (part, mesh, material) in [
            (CyclePart::Thigh(side), &shapes.cylinder, &palette.trousers),
            (CyclePart::Calf(side), &shapes.cylinder, &palette.skin),
            (CyclePart::Shoe(side), &shapes.cube, &palette.cream),
            (CyclePart::Ribbon(side), &shapes.cube, &palette.red),
        ] {
            let entity = bike.mesh(mesh.clone(), material, part.pose(0.0));
            bike.world.entity_mut(entity).insert(part);
        }
    }
    bike.ellipsoid(
        Vec3::new(0.033, 1.602, 0.0),
        Vec3::new(0.216, 0.029, 0.193),
        &palette.straw,
    );
    bike.column(Vec3::new(0.033, 1.660, 0.), 0.117, 0.110, &palette.straw);
    bike.column(Vec3::new(0.033, 1.626, 0.), 0.120, 0.029, &palette.red);
    Ok(())
}

fn animate_cyclist(
    time: Res<VirtualTime>,
    mut cyclists: Query<(&Cyclist, &mut Transform)>,
    mut parts: Query<(&CyclePart, &mut Transform), Without<Cyclist>>,
) {
    if time.delta.is_zero() {
        return;
    }
    let seconds = time.elapsed_seconds() as f32;
    for (cyclist, mut transform) in &mut cyclists {
        *transform = cyclist.pose(seconds * CYCLE_SPEED);
    }
    for (part, mut transform) in &mut parts {
        *transform = part.pose(seconds);
    }
}

fn install_systems(app: &mut App, motion: SceneMotion) -> Result<(), PluginError> {
    if motion == SceneMotion::Interactive {
        app.add_systems(CoreStage::Update, handle_keys)?;
    }
    if motion != SceneMotion::Still {
        app.add_systems(CoreStage::Update, animate_cyclist)?;
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn painterly_world_schedules_have_no_ambiguities() {
    let mut app = App::new();
    install_systems(&mut app, SceneMotion::Interactive).unwrap();
    for stage in [Update, FixedUpdate] {
        let report = app.inspect_schedule(stage).unwrap();
        assert_eq!(
            report.health,
            nara::app::ScheduleHealth::Clean,
            "{report:#?}"
        );
    }
}

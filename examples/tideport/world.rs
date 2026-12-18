use std::sync::Arc;

use nara::prelude::*;

use crate::DemoResult;

pub const CHANNEL_LEFT: f32 = -18.0;
pub const CHANNEL_RIGHT: f32 = 18.0;
pub const SEA_LEVEL: f32 = -1.0;

#[derive(Resource, Clone, Copy, Debug)]
pub struct TideportWorld {
    pub water: Entity,
    pub clouds: Entity,
    pub sky: Entity,
    pub wind: Entity,
    pub camera: Entity,
}

#[derive(Component, Clone, Copy, Debug)]
pub struct TideportCamera {
    pub preset: u8,
    pub yaw: f32,
    pub pitch: f32,
}

pub fn spawn_world(world: &mut World, target: RenderTarget) -> DemoResult<TideportWorld> {
    let props = Props::new()?;
    let wind = world
        .spawn((
            Name::new("Typhoon world wind"),
            WorldWind3d {
                direction: Vec2::new(0.82, 0.57).normalize(),
                speed: 7.0,
                gust_strength: 0.18,
                ..Default::default()
            },
        ))
        .id();
    let water = world
        .spawn((
            Name::new("Tideport sea"),
            Transform3d::from_translation(Vec3::new(0.0, SEA_LEVEL, 0.0)),
            Water3d {
                size: Vec2::new(240.0, 150.0),
                subdivisions: 96,
                infinite_ocean: true,
                use_world_wind: true,
                wave_amplitude: 0.22,
                wave_frequency: 0.72,
                roughness: 0.24,
                ..Default::default()
            },
        ))
        .id();
    let clouds = world
        .spawn((
            Name::new("Typhoon cloud deck"),
            VolumetricClouds3d {
                planet_radius: 500_000.0,
                base_altitude: 220.0,
                layer_thickness: 180.0,
                coverage: 0.34,
                density: 0.012,
                cloud_scale: 0.0018,
                weather_scale: 1.0 / 6_000.0,
                weather_contrast: 1.55,
                detail_erosion: 0.58,
                forward_scattering: 0.48,
                ray_steps: 36,
                shadow_strength: 0.58,
                shadow_extent: 800.0,
                temporal_blend: 0.84,
                resolution_scale: 0.5,
                ..Default::default()
            },
        ))
        .id();
    world.spawn((
        Name::new("Sun"),
        DayNightSunLight,
        DirectionalLight {
            shadows_enabled: true,
            ..Default::default()
        },
    ));
    world.spawn(AmbientLight::default());

    spawn_island(
        world,
        &props,
        "West Port Island",
        -49.0,
        Color::rgb(0.28, 0.42, 0.32),
    )?;
    spawn_island(
        world,
        &props,
        "East Rail Island",
        49.0,
        Color::rgb(0.34, 0.39, 0.28),
    )?;
    spawn_channel_edges(world, &props)?;
    spawn_lighthouse(world, &props)?;
    spawn_trees(world)?;

    let camera_pose = Transform3d::from_translation(Vec3::new(0.0, 94.0, 112.0))
        .try_looking_at(Vec3::new(0.0, 0.0, 0.0), Vec3::Y)
        .ok_or("invalid Tideport camera pose")?;
    let sky = world
        .spawn((
            Name::new("Typhoon sky"),
            AtmosphericSky3d::noon(),
            DayNightCycle3d {
                time_of_day_hours: 16.0,
                paused: true,
                ..Default::default()
            },
        ))
        .id();
    let camera = world
        .spawn((
            Name::new("Tideport camera"),
            camera_pose,
            TideportCamera {
                preset: 1,
                yaw: 0.0,
                pitch: -0.58,
            },
            Camera3d::default().with_target(target),
            MotionVectors3d { enabled: true },
        ))
        .id();

    install_navigation(world)?;
    let handles = TideportWorld {
        water,
        clouds,
        sky,
        wind,
        camera,
    };
    world.insert_resource(handles);
    Ok(handles)
}

pub fn install_navigation(world: &mut World) -> DemoResult {
    let nav = NavMesh3dAsset::new(
        vec![
            Vec3::new(-82.0, 0.0, -46.0),
            Vec3::new(CHANNEL_LEFT, 0.0, -46.0),
            Vec3::new(CHANNEL_LEFT, 0.0, 46.0),
            Vec3::new(-82.0, 0.0, 46.0),
            Vec3::new(CHANNEL_RIGHT, 0.0, -46.0),
            Vec3::new(82.0, 0.0, -46.0),
            Vec3::new(82.0, 0.0, 46.0),
            Vec3::new(CHANNEL_RIGHT, 0.0, 46.0),
        ],
        vec![[0, 1, 2], [0, 2, 3], [4, 5, 6], [4, 6, 7]],
    )?;
    let mut nav_query = NavMesh3dQuery::new(Arc::new(nav))?;
    let bridge_link = nav_query.add_off_mesh_link(
        OffMeshLink3d {
            start: Vec3::new(CHANNEL_LEFT, 0.0, 0.0),
            end: Vec3::new(CHANNEL_RIGHT, 0.0, 0.0),
            bidirectional: true,
            cost_multiplier: 1.0,
            area: NavAreaId(0),
            tag: 51,
        },
        1.5,
    )?;
    world.insert_resource(nav_query);
    world.insert_resource(NavRepathConfig::new(32));
    world.insert_resource(crate::simulation::TideportSimulation::new(bridge_link));
    Ok(())
}

struct Props {
    cube: Arc<MeshAsset>,
    cylinder: Arc<MeshAsset>,
    cone: Arc<MeshAsset>,
}

impl Props {
    fn new() -> DemoResult<Self> {
        Ok(Self {
            cube: geometry::cuboid(Vec3::ONE)?,
            cylinder: geometry::cylinder(0.5, 1.0, 24)?,
            cone: geometry::cone(0.5, 1.0, 24)?,
        })
    }
}

fn material(color: Color, roughness: f32) -> StandardMaterial {
    StandardMaterial::matte(color, roughness)
}

fn spawn_island(
    world: &mut World,
    props: &Props,
    name: &str,
    center_x: f32,
    ground_color: Color,
) -> DemoResult {
    let island = world
        .spawn((
            Name::new(name),
            Transform3d::from_translation(Vec3::new(center_x, 0.0, 0.0)),
        ))
        .id();
    world.spawn((
        ChildOf(island),
        Mesh3d::from_mesh(Arc::clone(&props.cube)),
        material(ground_color, 0.92),
        Transform3d {
            scale: Vec3::new(64.0, 2.2, 92.0),
            translation: Vec3::new(0.0, -1.1, 0.0),
            ..Default::default()
        },
    ));
    // Raised railway embankment leading into the central drawbridge.
    world.spawn((
        ChildOf(island),
        Mesh3d::from_mesh(Arc::clone(&props.cube)),
        material(Color::rgb(0.32, 0.30, 0.28), 0.88),
        Transform3d {
            scale: Vec3::new(60.0, 0.6, 5.2),
            translation: Vec3::new(0.0, 0.3, if center_x < 0.0 { 4.5 } else { -3.5 }),
            ..Default::default()
        },
    ));
    for (offset, size, color, roof_color) in [
        (
            Vec3::new(-16.0, 4.0, -16.0),
            Vec3::new(11.0, 8.0, 10.0),
            Color::rgb(0.86, 0.82, 0.74),
            Color::rgb(0.62, 0.24, 0.16),
        ),
        (
            Vec3::new(8.0, 3.2, 18.0),
            Vec3::new(16.0, 6.4, 9.5),
            Color::rgb(0.76, 0.80, 0.84),
            Color::rgb(0.22, 0.34, 0.44),
        ),
        (
            Vec3::new(18.0, 2.5, -19.0),
            Vec3::new(10.0, 5.0, 12.0),
            Color::rgb(0.84, 0.78, 0.66),
            Color::rgb(0.56, 0.36, 0.18),
        ),
        (
            Vec3::new(-10.0, 2.4, 24.0),
            Vec3::new(12.0, 4.8, 8.0),
            Color::rgb(0.80, 0.79, 0.73),
            Color::rgb(0.28, 0.42, 0.36),
        ),
    ] {
        world.spawn((
            ChildOf(island),
            Mesh3d::from_mesh(Arc::clone(&props.cube)),
            material(color, 0.76),
            Transform3d {
                translation: offset,
                scale: size,
                ..Default::default()
            },
        ));
        world.spawn((
            ChildOf(island),
            Mesh3d::from_mesh(Arc::clone(&props.cube)),
            material(roof_color, 0.65),
            Transform3d {
                translation: offset + Vec3::Y * (size.y * 0.5 + 0.55),
                scale: Vec3::new(size.x + 1.0, 1.1, size.z + 1.0),
                ..Default::default()
            },
        ));
    }
    Ok(())
}

fn spawn_channel_edges(world: &mut World, props: &Props) -> DemoResult {
    let quay = material(Color::rgb(0.32, 0.34, 0.33), 0.84);
    let tower = material(Color::rgb(0.58, 0.20, 0.14), 0.52);
    for x in [CHANNEL_LEFT - 2.5, CHANNEL_RIGHT + 2.5] {
        world.spawn((
            Mesh3d::from_mesh(Arc::clone(&props.cube)),
            quay.clone(),
            Transform3d {
                translation: Vec3::new(x, 0.7, 0.0),
                scale: Vec3::new(5.0, 1.4, 48.0),
                ..Default::default()
            },
        ));
        for z in [-4.5, 4.5] {
            world.spawn((
                Mesh3d::from_mesh(Arc::clone(&props.cube)),
                tower.clone(),
                Transform3d {
                    translation: Vec3::new(x, 5.5, z),
                    scale: Vec3::new(2.2, 10.0, 2.2),
                    ..Default::default()
                },
            ));
        }
    }
    Ok(())
}

fn spawn_lighthouse(world: &mut World, props: &Props) -> DemoResult {
    let root = world
        .spawn((
            Name::new("West lighthouse"),
            Transform3d::from_translation(Vec3::new(-68.0, 0.0, 27.0)),
        ))
        .id();
    world.spawn((
        ChildOf(root),
        Mesh3d::from_mesh(Arc::clone(&props.cylinder)),
        material(Color::rgb(0.82, 0.80, 0.69), 0.56),
        Transform3d {
            translation: Vec3::new(0.0, 8.0, 0.0),
            scale: Vec3::new(3.4, 16.0, 3.4),
            ..Default::default()
        },
    ));
    world.spawn((
        ChildOf(root),
        Mesh3d::from_mesh(Arc::clone(&props.cone)),
        material(Color::rgb(0.62, 0.10, 0.08), 0.47),
        Transform3d {
            translation: Vec3::new(0.0, 17.0, 0.0),
            scale: Vec3::new(4.6, 3.0, 4.6),
            ..Default::default()
        },
    ));
    Ok(())
}

fn spawn_trees(world: &mut World) -> DemoResult {
    for (index, (x, z)) in [(-60.0, -27.0), (-43.0, 29.0), (42.0, -31.0), (65.0, 25.0)]
        .into_iter()
        .enumerate()
    {
        let params = TreeParams::from_species(TreeSpecies3d::Yamazakura, 9000 + index as u64);
        spawn_procedural_tree(
            world,
            &params,
            Transform3d::from_translation(Vec3::new(x, 0.0, z)),
        )?;
    }
    Ok(())
}

pub fn update_weather(world: &mut World, seconds: f32) {
    let phase = (seconds / 720.0).clamp(0.0, 1.0);
    let handles = *world.resource::<TideportWorld>();
    if let Some(mut pose) = world.get_mut::<Transform3d>(handles.water) {
        pose.translation.y = SEA_LEVEL + 2.4 * phase * phase;
    }
    if let Some(mut water) = world.get_mut::<Water3d>(handles.water) {
        water.wave_amplitude = 0.22 + 0.78 * phase;
        water.wave_frequency = 0.72 + 0.55 * phase;
    }
    if let Some(mut wind) = world.get_mut::<WorldWind3d>(handles.wind) {
        wind.speed = 7.0 + 27.0 * phase;
        wind.gust_strength = 0.18 + 0.74 * phase;
    }
    if let Some(mut clouds) = world.get_mut::<VolumetricClouds3d>(handles.clouds) {
        clouds.coverage = 0.34 + 0.60 * phase;
        clouds.density = 0.012 + 0.030 * phase;
    }
    if let Some(mut sky) = world.get_mut::<AtmosphericSky3d>(handles.sky) {
        sky.sun_intensity = 8.0 - 5.8 * phase;
        sky.turbidity = 1.0 + 4.5 * phase;
        sky.horizon_haze = 0.28 + 0.52 * phase;
        sky.cirrus_coverage = 0.28 + 0.68 * phase;
    }
}

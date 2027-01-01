use super::*;
use nara_render_3d::Skybox;
use nara_vfx_3d::{Billboard3d, VfxLighting3d};
use nara_world_3d::Water3d;

fn aerial() -> VolumetricFog3d {
    let mut fog = VolumetricFog3d {
        base_density: 0.,
        max_distance: 160.,
        grid_dimensions: nara_world_3d::FogGridDimensions([32, 18, 16]),
        ..atmosphere()
    };
    fog.aerial_perspective.enabled = true;
    fog.aerial_perspective.horizon_blend_strength = 0.;
    fog.aerial_perspective.rayleigh_extinction_per_meter =
        nara_core::LinearRgb::new(0.0005, 0.001, 0.002);
    fog.aerial_perspective.mie_extinction_per_meter = 0.0005;
    fog
}

fn camera(
    world: &mut World,
    projection: CameraProjection,
    pose: Transform,
    sky: Color,
) -> TestView {
    let camera = world
        .spawn((
            Camera::pbr_3d().try_with_projection(projection).unwrap(),
            Skybox {
                color: sky,
                procedural: None,
                image: None,
            },
            GlobalTransform::from_transform(pose),
        ))
        .id();
    let mut view = TestView::new(camera, projection);
    view.pose = pose;
    view
}

#[test]
#[ignore = "requires a native GPU adapter"]
fn all_surface_paths_share_spectral_aerial_radiance_at_600m() {
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        SpatialPlugin,
        RenderPlugin::default(),
        Render3dCorePlugin,
        Vfx3dSimulationPlugin,
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
    let projection = CameraProjection::Orthographic {
        zoom: 1.,
        height: 4.,
        near: 0.1,
        far: 1000.,
    };
    let views = [camera(world, projection, Transform::IDENTITY, Color::WHITE)];
    // Black emitters isolate in-scattering from each path's own illumination.
    let black = Color::rgb(0., 0., 0.);
    let pose = |x| Transform::from_xyz(x, 0., -600.);
    let material = Material3dAsset::new(Material3dDescriptor {
        base_color: black,
        alpha_mode: AlphaMode::Blend(nara_asset::BlendMode::Premultiplied),
        shading_model: ShadingModel3d::Unlit,
        ..Default::default()
    })
    .unwrap();
    for (x, material) in [
        (-3., StandardMaterial::unlit(black)),
        (
            -1.,
            StandardMaterial::from_asset(std::sync::Arc::new(material)),
        ),
    ] {
        world.spawn((
            Mesh3d::from_mesh(geometry::cuboid(Vec3::new(1.4, 1.4, 0.05)).unwrap()),
            material,
            pose(x),
        ));
    }
    world.spawn((
        Billboard3d {
            color: black,
            size: Vec2::splat(1.4),
            ..Default::default()
        },
        VfxLighting3d {
            lit: true,
            reactive: false,
        },
        pose(1.),
    ));
    world.spawn((
        GpuParticleEmitter3d {
            max_particles: 1,
            spawn_rate: 0.,
            initial_burst: 1,
            lifetime_range: Vec2::splat(4.),
            initial_velocity: Vec3::ZERO,
            velocity_spread: Vec3::ZERO,
            gravity: Vec3::ZERO,
            start_size: 1.4,
            end_size: 1.4,
            start_color: black,
            end_color: black,
            soft_depth: 0.,
            ..Default::default()
        },
        pose(3.),
    ));
    app.update_with_delta(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let mut render = FogRenderTest::new(256, 128);
    let clear = render.draw(app.world(), &views);
    app.world_mut().unwrap().spawn(aerial());
    let hazy = render.draw(app.world(), &views);
    let reference = hazy.pixel(32, 64);
    assert!(
        reference[0] > 90 && reference[2] > reference[0].saturating_add(20),
        "{reference:?}"
    );
    for x in [32, 96, 160, 224] {
        let before = clear.pixel(x, 64);
        let after = hazy.pixel(x, 64);
        assert!(before[0] < 15, "missing surface at {x}: {before:?}");
        for c in 0..3 {
            assert!(
                after[c].abs_diff(reference[c]) <= 5,
                "{x}: {after:?} vs {reference:?}"
            );
        }
    }
}

fn flat_water(world: &mut World, ocean: bool) -> Entity {
    world
        .spawn((
            Water3d {
                infinite_ocean: ocean,
                wave_amplitude: 0.,
                size: Vec2::splat(64.),
                ssr_strength: 0.,
                roughness: 0.32,
                ..Default::default()
            },
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ))
        .id()
}

#[test]
#[ignore = "requires a native GPU adapter"]
fn fully_faded_clipmap_preserves_the_sky_at_grazing_angles() {
    let mut world = World::new();
    let projection = CameraProjection::Perspective {
        fov_y: 0.5,
        near: 0.1,
        far: None,
    };
    // The central rays hit the plane between the 0.86 fade limit and the
    // 4096 m outer edge. A clear color brighter than the sky source exposes
    // depth contamination even when the water shader copies the background.
    let pose =
        Transform::from_looking_to(Vec3::Y * 380., Vec3::new(0., -0.1, -1.), Vec3::Y).unwrap();
    let view = camera(&mut world, projection, pose, Color::WHITE);
    world.entity_mut(view.camera).remove::<Skybox>();
    world.spawn(aerial());
    let mut render = FogRenderTest::new(193, 193);
    let baseline = render.draw_with_clear(&world, std::slice::from_ref(&view), Color::WHITE);
    flat_water(&mut world, true);
    let ocean = render.draw_with_clear(&world, std::slice::from_ref(&view), Color::WHITE);
    ocean.assert_region_within_1lsb(&baseline, 88..105, 95..98);
    assert!(ocean.pixel(96, 140)[0] < baseline.pixel(96, 140)[0].saturating_sub(20));
}

#[test]
#[ignore = "requires a native GPU adapter"]
fn submerged_floor_and_snell_window_share_the_camera_column() {
    let mut world = World::new();
    let projection = CameraProjection::Perspective {
        fov_y: 2.3,
        near: 0.05,
        far: Some(80.),
    };
    let views = [Vec3::NEG_Y, Vec3::Y].map(|direction| {
        let pose = Transform::from_looking_to(-2. * Vec3::Y, direction, Vec3::Z).unwrap();
        camera(&mut world, projection, pose, Color::WHITE)
    });
    let floor = cuboid(
        &mut world,
        Vec3::new(0., -6.1, 0.),
        Vec3::new(36., 0.2, 36.),
    );
    world
        .entity_mut(floor)
        .insert(StandardMaterial::unlit(Color::WHITE));
    let mut render = FogRenderTest::new(386, 193);
    let dry = render.draw(&world, &views);
    flat_water(&mut world, false);
    let wet = render.draw(&world, &views);
    let floor = wet.pixel(96, 96);
    assert!(
        dry.pixel(96, 96)[0] > 220 && floor[0] < 100 && floor[2] > 150,
        "{floor:?}"
    );
    // The critical angle projects to radius 48.5 px at this field of view.
    let center = wet.channel(285..294, 92..101, 2);
    let inner = wet.channel(325..330, 92..101, 2);
    let tir = wet.channel(351..360, 92..101, 2);
    assert!(
        center > tir + 65. && inner > tir + 50.,
        "{center}, {inner}, {tir}"
    );
}

#[test]
#[ignore = "requires a native GPU adapter"]
fn wind_gusts_vary_specular_radiance_on_flat_water() {
    let mut world = World::new();
    let pose = Transform::from_looking_to(Vec3::Y * 6., Vec3::NEG_Y, Vec3::Z).unwrap();
    let views = [camera(
        &mut world,
        CameraProjection::Orthographic {
            zoom: 1.,
            height: 12.,
            near: 0.1,
            far: 80.,
        },
        pose,
        Color::rgb(0., 0., 0.),
    )];
    let id = flat_water(&mut world, false);
    world.spawn((
        DirectionalLight {
            intensity: 0.4,
            shadows_enabled: false,
            ..Default::default()
        },
        GlobalTransform::from_transform(pose),
    ));
    world.spawn(nara_scene::WorldWind3d {
        speed: 9.,
        gust_strength: 1.,
        noise_scale: 6.,
        ..Default::default()
    });
    let mut render = FogRenderTest::new(128, 128);
    let gusts = render.draw(&world, &views);
    world.get_mut::<Water3d>(id).unwrap().use_world_wind = false;
    let calm = render.draw(&world, &views);
    let variance = |frame: &FogFrame| {
        let mean = frame.channel(16..112, 16..112, 0);
        (16..112)
            .flat_map(|x| (16..112).map(move |y| (f32::from(frame.pixel(x, y)[0]) - mean).powi(2)))
            .sum::<f32>()
            / (96. * 96.)
    };
    assert!(
        variance(&gusts) > variance(&calm) + 4.,
        "gusts {}, calm {}",
        variance(&gusts),
        variance(&calm)
    );
}

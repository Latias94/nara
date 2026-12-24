use super::*;
use nara_app::VirtualTime;
use nara_world_3d::FoliageSettings3d;

const EDGE: usize = 320;
type Pixel = [u8; 4];

fn capture_pair(name: &str, left: &[Pixel], right: &[Pixel]) {
    let Some(dir) = std::env::var_os("NARA_VISUAL_OUT_DIR") else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    let mut pixels = Vec::with_capacity(2 * EDGE * EDGE);
    for (a, b) in left
        .as_chunks::<EDGE>()
        .0
        .iter()
        .zip(right.as_chunks::<EDGE>().0)
    {
        pixels.extend_from_slice(a);
        pixels.extend_from_slice(b);
    }
    nara_render_host::write_rgba8_png(
        Path::new(&dir).join(name),
        2 * EDGE as u32,
        EDGE as u32,
        bytemuck::cast_slice(&pixels),
    )
    .unwrap();
}

fn changed(a: &[Pixel], b: &[Pixel]) -> usize {
    a.iter()
        .zip(b)
        .filter(|(x, y)| (0..3).any(|i| x[i].abs_diff(y[i]) > 3))
        .count()
}

fn scene(sun: Vec3) -> (World, Entity, Offscreen) {
    let mut world = World::new();
    let camera = world.spawn(Camera::pbr_3d()).id();
    world.spawn(AmbientLight {
        color: Color::WHITE,
        intensity: 0.4,
    });
    world.spawn((
        DirectionalLight {
            color: Color::WHITE,
            intensity: 1.6,
            shadows_enabled: false,
        },
        GlobalTransform::from_transform(
            Transform::from_looking_to(Vec3::ZERO, sun.normalize(), Vec3::NEG_Z).unwrap(),
        ),
    ));
    (
        world,
        camera,
        Offscreen::new(EDGE as u32, EDGE as u32).without_post_processing(),
    )
}

fn projection(height: f32) -> CameraProjection {
    CameraProjection::Orthographic {
        zoom: 1.0,
        height,
        near: 0.1,
        far: 40.0,
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn pixel_water_quantizes_ripples_and_steps_specular() {
    let (mut world, camera, mut render) = scene(Vec3::new(0.12, -1.0, 0.04));
    let water = world
        .spawn((Water3d::default(), GlobalTransform::IDENTITY))
        .id();
    // Eight meters across, five raster samples per ripple texel, aligned to the world origin.
    let mut draw = |world: &World| {
        render
            .render(world, camera, overhead_camera(), projection(8.0))
            .0
    };
    let smooth = draw(&world);
    world
        .get_mut::<Water3d>(water)
        .unwrap()
        .pixel_ripple_texels_per_meter = 8.0;
    let grid = draw(&world);
    world.get_mut::<Water3d>(water).unwrap().specular_steps = 3;
    let pixel = draw(&world);
    capture_pair("pixel_water.png", &smooth, &pixel);
    for frame in [&smooth, &grid, &pixel] {
        assert!(
            frame.iter().all(|p| p[..3].iter().all(|&c| c > 0)),
            "unexpected black or invalid water channel"
        );
    }
    // Interior samples of each texel must agree much more often than on smooth water.
    let flat = |frame: &[Pixel]| {
        frame
            .as_chunks::<5>()
            .0
            .iter()
            .filter(|block| block[1] == block[3])
            .count()
    };
    assert!(
        flat(&grid) > flat(&smooth) + EDGE,
        "smooth {}, grid {}",
        flat(&smooth),
        flat(&grid)
    );
    assert!(changed(&smooth, &grid) > EDGE * 3);
    assert!(changed(&grid, &pixel) > EDGE * 3);
    assert!(changed(&smooth, &pixel) > EDGE * 3);

    #[cfg(feature = "shader-wesl")]
    {
        use nara_render_core::shader::WeslSource;
        use nara_world_3d::WaterSurfaceHook;
        let hook = WaterSurfaceHook::from_wesl(
            WeslSource::new(
                "finite_water.wesl",
                include_str!("../shaders/finite_water.wesl"),
            ),
            |path, _| Err(path.to_string()),
        );
        assert!(hook.diagnostic().is_none(), "{:?}", hook.diagnostic());
        world.entity_mut(water).insert(hook);
        for density in [8.0, 0.0] {
            world
                .get_mut::<Water3d>(water)
                .unwrap()
                .pixel_ripple_texels_per_meter = density;
            assert!(
                draw(&world).iter().all(|p| p[1] > p[0]),
                "non-finite water at density {density}"
            );
        }
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn pixel_card_foliage_renders_stepped_lighting_and_quantized_sway() {
    let (mut world, camera, mut render) = scene(Vec3::new(0.85, -0.65, -0.25));
    let mut field = FoliageField3d::new(std::sync::Arc::new(
        Heightfield3dAsset::flat(17, 17, Vec2::splat(12.0), 0.0).unwrap(),
    ));
    field.settings = FoliageSettings3d {
        use_world_wind: false,
        ..FoliageSettings3d::pixel_card_preset()
    };
    let grass = world
        .spawn((
            field,
            GlobalTransform::from_transform(Transform::from_xyz(0.0, 0.8, 0.0)),
        ))
        .id();
    let pose = Transform::from_xyz(0.0, 4.0, 7.0)
        .try_looking_at(Vec3::Y, Vec3::Y)
        .unwrap();
    let mut draw = |world: &World| render.render(world, camera, pose, projection(4.0)).0;
    world.insert_resource(VirtualTime::default());
    let start = draw(&world);
    world.resource_mut::<VirtualTime>().elapsed = Duration::from_millis(1350);
    let breeze = draw(&world);
    capture_pair("pixel_foliage.png", &start, &breeze);
    for frame in [&start, &breeze] {
        let green = frame
            .iter()
            .filter(|p| p[1] > p[0].saturating_add(8) && p[1] > p[2])
            .count();
        assert!(green > EDGE * EDGE / 10, "only {green} green pixels");
    }
    assert!(changed(&start, &breeze) > EDGE * 3);
    world
        .get_mut::<FoliageField3d>(grass)
        .unwrap()
        .settings
        .lighting_bands = 0;
    let smooth_light = draw(&world);
    assert!(changed(&breeze, &smooth_light) > EDGE * 3);
    world
        .get_mut::<FoliageField3d>(grass)
        .unwrap()
        .settings
        .sway_quantize_steps = 0.0;
    let smooth_sway = draw(&world);
    assert!(changed(&smooth_light, &smooth_sway) > EDGE * 3);
}

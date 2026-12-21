use nara_core::{Color, Vec2};
use nara_render_2d::lighting::{
    LightOccluder2d, LightShadow2d, LightingDiagnostics2d, PointLight2d, SpotLight2d,
};
use nara_render_core::gpu::GpuFeatureTier;
use nara_render_data::{
    DirectionalLight2d, Emissive2d, LightInfluence2d, LightOccluderOptions2d, LightReceiver2d,
    LightSurface2d, LightingRaster2d, LocalLightOptics2d,
};
use nara_scene::spatial::Transform;

use super::{
    HdrFrame, PIXEL_CENTER, Probe, TOLERANCE, assert_pixel, assert_raster_settings, finish,
    rectangle, scene,
};

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn stock_light_and_shadow_literals_keep_their_pixels_with_default_companions() {
    let (mut app, image, camera) = scene(Color::rgb(0.06, 0.06, 0.06));
    let world = app.world_mut().unwrap();
    let floor = rectangle(world, Vec2::ZERO, Vec2::splat(12.0), Color::WHITE);
    // Night Relay's pilot light and soft source radius, scaled from pixels to scene units.
    let pilot = world
        .spawn((
            PointLight2d {
                color: Color::rgb(0.32, 0.90, 1.0),
                intensity: 1.05,
                radius: 9.5,
            },
            LightShadow2d {
                casts_shadows: true,
                source_radius: 0.5,
            },
            Transform::from_xy(-2.025, -0.025),
        ))
        .id();
    let wall = world
        .spawn((
            LightOccluder2d {
                half_extents: Vec2::new(0.15, 1.1),
            },
            Transform::from_xy(0.5, 0.0),
        ))
        .id();
    let mut probe = Probe::new(app, image);
    let baseline = HdrFrame::read(&mut probe);
    let clear = Vec2::new(-1.025, -0.025);
    let dark = Vec2::new(2.525, -0.025);
    let intensity = 1.05 * (1.0_f32 - 1.0 / 9.5).powi(2);
    assert_pixel(
        baseline.at(clear),
        [
            0.06 + intensity * 0.32,
            0.06 + intensity * 0.90,
            0.06 + intensity,
            1.0,
        ],
        0.018,
        "legacy quadratic falloff and RGB",
    );
    assert_pixel(
        baseline.at(dark),
        [0.06, 0.06, 0.06, 1.0],
        0.018,
        "legacy shadow behind the wall",
    );
    probe.edit(|world| {
        world
            .entity_mut(pilot)
            .insert((LightInfluence2d::default(), LocalLightOptics2d::default()));
        world
            .entity_mut(wall)
            .insert(LightOccluderOptions2d::default());
        world.entity_mut(floor).insert((
            LightReceiver2d::default(),
            LightSurface2d::default(),
            Emissive2d::default(),
        ));
        world.entity_mut(camera).insert(LightingRaster2d::default());
    });
    let defaults = HdrFrame::read(&mut probe);
    for position in [
        clear,
        dark,
        Vec2::new(-1.025, 2.475),
        Vec2::new(2.525, -3.475),
    ] {
        assert_pixel(
            defaults.at(position),
            baseline.at(position),
            0.018,
            "default companions preserve the stock image",
        );
    }
    finish(probe);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn forced_no_compute_shares_32_local_slots_and_keeps_four_directionals() {
    let (mut app, image, camera) = scene(Color::BLACK);
    let world = app.world_mut().unwrap();
    rectangle(world, PIXEL_CENTER, Vec2::ONE, Color::WHITE);
    let source = Transform::from_translation((PIXEL_CENTER - Vec2::X * 0.25).extend(0.0));
    for _ in 0..21 {
        world.spawn((
            PointLight2d {
                color: Color::rgb(1.0, 0.0, 0.0),
                intensity: 0.01,
                radius: 4.0,
            },
            source,
        ));
    }
    for _ in 0..19 {
        world.spawn((
            SpotLight2d {
                color: Color::rgb(1.0, 0.0, 0.0),
                intensity: 0.01,
                radius: 4.0,
                ..Default::default()
            },
            source,
        ));
    }
    for _ in 0..6 {
        world.spawn(DirectionalLight2d {
            color: Color::rgb(0.0, 1.0, 0.0),
            intensity: 0.05,
            casts_shadows: false,
            ..Default::default()
        });
    }
    let mut probe = Probe::with_tier(app, image, Some(GpuFeatureTier::DownlevelNoCompute));
    let actual = HdrFrame::read(&mut probe).at(PIXEL_CENTER);
    assert_raster_settings(&mut probe, camera, 1, false, true);
    assert_pixel(
        actual,
        [0.32 * (1.0_f32 - 0.25 / 4.0).powi(2), 0.2, 0.0, 1.0],
        TOLERANCE,
        "fallback adds each admitted light exactly once",
    );
    let diagnostics = probe
        .runtime
        .world()
        .resource::<LightingDiagnostics2d>()
        .views();
    assert_eq!(diagnostics.len(), 1);
    let counts = diagnostics[0].counts;
    assert_eq!(counts.point_lights.submitted, 21);
    assert_eq!(counts.spot_lights.submitted, 19);
    assert_eq!(counts.point_lights.applied + counts.spot_lights.applied, 32);
    assert_eq!(counts.directional_lights.submitted, 6);
    assert_eq!(counts.directional_lights.applied, 4);
    finish(probe);
}

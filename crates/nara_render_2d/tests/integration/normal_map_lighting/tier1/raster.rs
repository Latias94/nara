use nara_core::{Color, Vec2};
use nara_render_2d::{
    BackBufferCopy2d, Camera, CanvasGroup2d, RenderLayers, SpriteMask2d, SpriteMaskReceiver2d,
    lighting::PointLight2d, material::AlphaMode, sprite::Sprite,
};
use nara_render_core::{Extent2d, PostProcessMode, RenderImage2d, RenderImagePacket, RenderTarget};
use nara_render_data::{LightReceiver2d, Lighting2d, LightingRaster2d, LightingSnap2d, Msaa2d};
use nara_scene::spatial::{ChildOf, Transform};

use super::{
    HdrFrame, PIXEL_CENTER, Probe, TOLERANCE, assert_pixel, assert_raster_settings, finish,
    rectangle, scene,
};
use crate::normal_map_lighting::{HEIGHT, PIXELS_PER_UNIT, WIDTH};

#[test]
#[ignore = "requires a native WGPU adapter"]
fn world_texel_snap_is_stable_under_pan_and_expands_light_bins() {
    let (mut app, image, camera) = scene(Color::BLACK);
    let world = app.world_mut().unwrap();
    let receiver = rectangle(world, Vec2::ZERO, Vec2::splat(12.0), Color::WHITE);
    world
        .entity_mut(receiver)
        .insert(LightReceiver2d::default());
    let light = world
        .spawn((
            PointLight2d {
                radius: 5.0,
                intensity: 0.8,
                color: Color::WHITE,
            },
            Transform::from_xy(-1.4, 0.5),
        ))
        .id();
    world.entity_mut(camera).insert(LightingRaster2d {
        snap: LightingSnap2d::WorldTexel {
            size: 1.0,
            origin: Vec2::ZERO,
        },
        ..Default::default()
    });
    let mut probe = Probe::new(app, image);
    let first = Vec2::new(0.125, 0.125);
    let second = Vec2::new(0.625, 0.625);
    let expected = 0.8 * (1.0_f32 - 1.9 / 5.0).powi(2);
    let reference = [expected, expected, expected, 1.0];
    let frame = HdrFrame::read(&mut probe);
    assert_pixel(
        frame.at(first),
        reference,
        TOLERANCE,
        "first receiver in snap cell",
    );
    assert_pixel(
        frame.at(second),
        reference,
        TOLERANCE,
        "entire cell shares one lighting sample",
    );
    for pan in [
        Vec2::new(0.05, 0.1),
        Vec2::new(0.3, 0.25),
        Vec2::new(1.35, -0.75),
    ] {
        probe.edit(|world| world.get_mut::<Transform>(camera).unwrap().set_xy(pan));
        assert_pixel(
            HdrFrame::read(&mut probe).at(first - pan),
            reference,
            TOLERANCE,
            "tracked world point remains in same lighting cell",
        );
    }
    probe.edit(|world| {
        world
            .get_mut::<Transform>(camera)
            .unwrap()
            .set_xy(Vec2::ZERO);
        world.get_mut::<LightingRaster2d>(camera).unwrap().snap = LightingSnap2d::Continuous;
    });
    let frame = HdrFrame::read(&mut probe);
    assert!(
        (frame.at(first)[0] - frame.at(second)[0]).abs() > 0.05,
        "control must have a continuous falloff gradient"
    );

    // Center a narrow light inside its 16-pixel bin. The snapped cell crosses both bin edges.
    let bin_center = PIXEL_CENTER + Vec2::X * 0.4;
    probe.edit(|world| {
        world
            .get_mut::<Transform>(light)
            .unwrap()
            .set_xy(bin_center);
        world.get_mut::<PointLight2d>(light).unwrap().radius = 0.1;
        world.get_mut::<LightingRaster2d>(camera).unwrap().snap = LightingSnap2d::WorldTexel {
            size: 1.6,
            origin: bin_center - Vec2::splat(0.8),
        };
    });
    let frame = HdrFrame::read(&mut probe);
    for offset in [-0.7, 0.0, 0.7] {
        assert_pixel(
            frame.at(bin_center + Vec2::X * offset),
            [0.8, 0.8, 0.8, 1.0],
            TOLERANCE,
            "light survives bin expansion outside unsnapped radius",
        );
    }
    finish(probe);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn msaa_x4_resolves_lighting_and_partial_geometry_coverage_together() {
    let (mut app, image, camera) = scene(Color::rgb(0.25, 0.25, 0.25));
    let world = app.world_mut().unwrap();
    world.get_mut::<Camera>(camera).unwrap().clear_color = Some(Color::BLACK);
    world.entity_mut(camera).insert(LightingRaster2d::default());
    let receiver = rectangle(
        world,
        PIXEL_CENTER,
        Vec2::new(3.1, 1.6),
        Color::rgb(0.8, 0.4, 0.2),
    );
    world.entity_mut(receiver).insert((
        LightReceiver2d::default(),
        Transform::from_translation(PIXEL_CENTER.extend(0.0)).with_rotation_z(0.37),
    ));
    let mut probe = Probe::new(app, image);
    assert!(
        probe.renderer.context().capabilities().msaa_4x,
        "GPU lane must support 4x sampling"
    );
    let off = HdrFrame::read(&mut probe);
    assert_raster_settings(&mut probe, camera, 1, false, false);
    probe.edit(|world| world.get_mut::<LightingRaster2d>(camera).unwrap().msaa = Msaa2d::X4);
    let x4 = HdrFrame::read(&mut probe);
    assert_raster_settings(&mut probe, camera, 4, false, false);
    assert_pixel(
        x4.at(PIXEL_CENTER),
        [0.2, 0.1, 0.05, 1.0],
        TOLERANCE,
        "lit interior resolves unchanged",
    );
    let mut partial = 0;
    for row in 0..HEIGHT {
        for column in 0..WIDTH {
            let position = Vec2::new(
                (column as f32 + 0.5 - WIDTH as f32 * 0.5) / PIXELS_PER_UNIT,
                (HEIGHT as f32 * 0.5 - row as f32 - 0.5) / PIXELS_PER_UNIT,
            );
            let single = off.at(position)[0];
            assert!(
                single < 0.004 || (single - 0.2).abs() < 0.004,
                "single-sample control has unexpected filtering: {single}"
            );
            let resolved = x4.at(position);
            if (0.01..0.19).contains(&resolved[0]) {
                partial += 1;
                assert!((resolved[1] * 2.0 - resolved[0]).abs() < 0.004);
                assert!((resolved[2] * 4.0 - resolved[0]).abs() < 0.004);
            }
        }
    }
    assert!(
        partial > 30,
        "4x resolve must produce partial silhouette pixels, observed {partial}"
    );
    finish(probe);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn msaa_load_prefill_preserves_background_and_transparent_painter_order() {
    let (mut app, image, first_camera) = scene(Color::WHITE);
    let world = app.world_mut().unwrap();
    world.get_mut::<Camera>(first_camera).unwrap().render_layers = RenderLayers::DEFAULT;
    let background = rectangle(
        world,
        Vec2::ZERO,
        Vec2::splat(12.0),
        Color::rgb(0.08, 0.12, 0.16),
    );
    world.entity_mut(background).insert(RenderLayers::layer(0));
    let second_camera = world
        .spawn((
            Camera::default()
                .with_target(nara_render_core::RenderTarget::Image(image.image()))
                .try_with_projection(nara_render_data::CameraProjection::Orthographic {
                    height: super::super::VIEW_HEIGHT,
                    zoom: 1.0,
                    near: 0.1,
                    far: 1000.0,
                })
                .unwrap()
                .with_order(1)
                .without_clear_color()
                .with_render_layers(RenderLayers::layer(1)),
            LightingRaster2d {
                msaa: Msaa2d::X4,
                ..Default::default()
            },
        ))
        .id();
    for (layer, z, color) in [
        (1, 20.0, Color::rgba(0.8, 0.0, 0.0, 0.5)),
        (2, -20.0, Color::rgba(0.0, 0.6, 0.0, 0.5)),
    ] {
        world.spawn((
            Sprite::from_color(Vec2::new(3.0, 1.6), color)
                .with_layer(layer)
                .with_alpha_mode(AlphaMode::Blend(nara_asset::BlendMode::Straight)),
            LightReceiver2d::default(),
            RenderLayers::layer(1),
            Transform::from_translation(PIXEL_CENTER.extend(0.0)).with_rotation_z(0.37),
            nara_scene::spatial::RenderOrder2d {
                sub_order: z,
                ..Default::default()
            },
        ));
    }
    let mut probe = Probe::new(app, image);
    let (frame, report) = HdrFrame::read_report(&mut probe);
    let graph = report
        .graph_inspection(nara_render_core::RenderFrameTarget::Image(image))
        .unwrap();
    for name in ["nara.2d.msaa_prefill", "nara.2d.msaa_resolve"] {
        assert!(graph.passes.iter().any(|p| p.name == name));
    }
    assert!(
        graph
            .passes
            .iter()
            .flat_map(|p| &p.attachments)
            .all(|a| !a.attachment_eligible_for_memoryless)
    );
    assert_raster_settings(&mut probe, second_camera, 4, false, false);
    assert_pixel(
        frame.at(PIXEL_CENTER),
        [0.22, 0.33, 0.04, 1.0],
        TOLERANCE,
        "painter layers override contradictory depth after resolve",
    );
    for position in [
        Vec2::new(-4.0, 3.0),
        Vec2::new(4.0, -3.0),
        Vec2::new(0.0, 2.5),
    ] {
        assert_pixel(
            frame.at(position),
            [0.08, 0.12, 0.16, 1.0],
            TOLERANCE,
            "Load prefill preserves the previous camera outside coverage",
        );
    }
    finish(probe);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn inherit_load_msaa_additive_preserves_background() {
    let image = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(WIDTH, HEIGHT).unwrap(),
    )
    .unwrap()
    .with_post_process_mode(PostProcessMode::Inherit)
    .with_hdr();
    let (mut app, first) = super::fixture_for(image, super::VIEW_HEIGHT);
    let world = app.world_mut().unwrap();
    world.insert_resource(nara_render_2d::lighting::LightingDefaults2d(
        Lighting2d::default(),
    ));
    let background = Color::rgb(0.08, 0.24, 0.36);
    world.get_mut::<Camera>(first).unwrap().clear_color = Some(background);
    world.get_mut::<Camera>(first).unwrap().render_layers = RenderLayers::DEFAULT;
    let second = world
        .spawn((
            Camera::default()
                .with_target(RenderTarget::Image(image.image()))
                .try_with_projection(nara_render_data::CameraProjection::Orthographic {
                    height: super::VIEW_HEIGHT,
                    zoom: 1.0,
                    near: 0.1,
                    far: 1000.0,
                })
                .unwrap()
                .with_order(1)
                .without_clear_color()
                .with_render_layers(RenderLayers::layer(1)),
            LightingRaster2d {
                msaa: Msaa2d::X4,
                ..Default::default()
            },
        ))
        .id();
    world.spawn((
        Sprite::from_color(Vec2::splat(3.0), Color::rgba(0.6, 0.0, 0.0, 0.5))
            .with_alpha_mode(AlphaMode::Blend(nara_asset::BlendMode::Additive)),
        RenderLayers::layer(1),
        Transform::IDENTITY,
    ));
    let mut probe = Probe::new(app, image);
    let frame = HdrFrame::read(&mut probe);
    assert_raster_settings(&mut probe, second, 4, false, false);
    assert_pixel(
        frame.at(PIXEL_CENTER),
        [0.38, 0.24, 0.36, 1.0],
        TOLERANCE,
        "additive sprite over the shared HDR scene",
    );
    assert_pixel(
        frame.at(Vec2::new(4.0, 0.0)),
        [0.08, 0.24, 0.36, 1.0],
        TOLERANCE,
        "previous camera outside the sprite",
    );
    finish(probe);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn msaa_unsupported_canvas_stencil_and_backbuffer_views_keep_single_sample_pixels() {
    let (mut app, image, camera) = scene(Color::rgb(0.3, 0.3, 0.3));
    let world = app.world_mut().unwrap();
    world.entity_mut(camera).insert(LightingRaster2d::default());
    let group = world
        .spawn((CanvasGroup2d::default(), Transform::IDENTITY))
        .id();
    let receiver = rectangle(
        world,
        PIXEL_CENTER,
        Vec2::splat(2.0),
        Color::rgb(0.8, 0.5, 0.2),
    );
    world
        .entity_mut(receiver)
        .insert((ChildOf(group), LightReceiver2d::default()));
    let mut probe = Probe::new(app, image);
    for kind in 0..3 {
        if kind == 1 {
            probe.edit(|world| {
                world.entity_mut(receiver).remove::<ChildOf>();
                world.entity_mut(group).remove::<CanvasGroup2d>();
                let mask = rectangle(world, PIXEL_CENTER, Vec2::splat(3.0), Color::WHITE);
                world.entity_mut(mask).insert(SpriteMask2d::default());
                world
                    .entity_mut(receiver)
                    .insert(SpriteMaskReceiver2d::default());
            });
        } else if kind == 2 {
            probe.edit(|world| {
                let masks = world
                    .query_filtered::<nara_ecs::Entity, nara_ecs::With<SpriteMask2d>>()
                    .iter(world)
                    .collect::<Vec<_>>();
                for mask in masks {
                    world.despawn(mask);
                }
                world.entity_mut(receiver).remove::<SpriteMaskReceiver2d>();
                world.spawn(BackBufferCopy2d::default());
            });
        }
        probe.edit(|world| world.get_mut::<LightingRaster2d>(camera).unwrap().msaa = Msaa2d::Off);
        let single = HdrFrame::read(&mut probe);
        probe.edit(|world| world.get_mut::<LightingRaster2d>(camera).unwrap().msaa = Msaa2d::X4);
        let requested = HdrFrame::read(&mut probe);
        assert_raster_settings(&mut probe, camera, 1, true, false);
        assert_pixel(
            requested.at(PIXEL_CENTER),
            single.at(PIXEL_CENTER),
            TOLERANCE,
            "unsupported view downgrades instead of rejecting or clearing",
        );
        assert!(requested.at(PIXEL_CENTER)[0] > 0.1);
    }
    finish(probe);
}

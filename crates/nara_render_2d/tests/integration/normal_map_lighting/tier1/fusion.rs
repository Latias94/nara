use super::{
    HdrFrame, PIXEL_CENTER, Probe, VIEW_HEIGHT, assert_raster_settings, finish, fixture_for,
    rectangle, scene,
};
use crate::normal_map_lighting::{HEIGHT, WIDTH, assert_no_allocations};
use nara_core::{Color, Vec2};
use nara_render_2d::{
    BackBufferCopy2d, BackBufferSprite2d, Camera, CanvasGroup2d, LightingRaster2d, Msaa2d,
    RenderLayers,
    material::AlphaMode,
    sprite::Sprite,
    tilemap::{TileCell, TileCoord, TileIndex, Tilemap},
};
use nara_render_core::{
    Extent2d, PostProcessMode, RenderFrameTarget, RenderImage2d, RenderImagePacket, ViewportRect,
    gpu::{GpuDeviceRequirements, GraphResourceKey, RenderGraphInspection, RenderReport},
};
use nara_scene::spatial::{ChildOf, Transform};

const RED: Color = Color::rgb(1.0, 0.0, 0.0);
const GREEN: Color = Color::rgb(0.0, 1.0, 0.0);
const BLUE: Color = Color::rgb(0.0, 0.0, 1.0);

fn x4() -> LightingRaster2d {
    LightingRaster2d {
        msaa: Msaa2d::X4,
        ..Default::default()
    }
}

fn graph(report: &RenderReport, image: RenderImagePacket) -> &RenderGraphInspection {
    report
        .graph_inspection(RenderFrameTarget::Image(image))
        .unwrap()
}

fn steady(probe: &mut Probe) -> (HdrFrame, RenderReport) {
    let first = HdrFrame::read(probe);
    for _ in 0..3 {
        HdrFrame::read(probe);
    }
    let (frame, report) = HdrFrame::read_report(probe);
    assert_no_allocations(report.work);
    assert_eq!(report.work.created_pipeline_calls, 0);
    assert!(first.0 == frame.0, "steady HDR pixels changed");
    (frame, report)
}

fn assert_inline(probe: &Probe, report: &RenderReport) {
    let graph = graph(report, probe.image);
    let sprites = graph
        .passes
        .iter()
        .find(|p| p.name == "nara.2d.sprites")
        .unwrap();
    assert!(
        !graph
            .passes
            .iter()
            .any(|p| matches!(p.name, "nara.2d.msaa_prefill" | "nara.2d.msaa_resolve"))
    );
    let key = GraphResourceKey::new("nara.2d", "2d.msaa_color");
    assert!(sprites.write_is_discardable(key));
    let saves = probe
        .renderer
        .context()
        .adapter()
        .get_info()
        .transient_saves_memory
        == Some(true);
    assert_eq!(sprites.attachment_eligible_for_memoryless(key), saves);
    assert!(
        sprites
            .attachments
            .iter()
            .any(|a| a.key == Some(GraphResourceKey::SCENE_COLOR))
    );
    // The simple HDR scene has one 1x scene, one 1x output and one 4x scratch.
    let bytes = u64::from(WIDTH * HEIGHT) * 8;
    assert_eq!(probe.renderer.texture_cache_stats().idle, 3);
    assert_eq!(
        probe.renderer.estimated_idle_texture_bytes(),
        bytes * if saves { 2 } else { 6 }
    );
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn msaa_inline_clear_resolves_draws_and_empty_frames_without_backing_on_tile_gpus() {
    let (mut app, image, camera) = scene(Color::WHITE);
    let world = app.world_mut().unwrap();
    world.get_mut::<Camera>(camera).unwrap().clear_color = Some(BLUE);
    world.entity_mut(camera).insert(x4());
    let sprite = rectangle(world, Vec2::ZERO, Vec2::splat(2.0), RED);
    let mut probe = Probe::new(app, image);
    let (drawn, report) = steady(&mut probe);
    assert_raster_settings(&mut probe, camera, 4, false, false);
    assert_inline(&probe, &report);
    assert_eq!(drawn.at(PIXEL_CENTER), [1., 0., 0., 1.]);
    assert_eq!(drawn.at(Vec2::X * 3.), [0., 0., 1., 1.]);
    probe.edit(|world| {
        world.despawn(sprite);
        world.get_mut::<Camera>(camera).unwrap().clear_color = Some(GREEN);
    });
    let (empty, report) = steady(&mut probe);
    assert_inline(&probe, &report);
    assert_eq!(report.world_instances(RenderFrameTarget::Image(image)), 0);
    assert_eq!(empty.at(PIXEL_CENTER), [0., 1., 0., 1.]);
    let (pixels, tail) = empty.0.as_chunks::<8>();
    assert!(tail.is_empty() && pixels.iter().all(|p| *p == pixels[0]));
    finish(probe);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn msaa_immediate_tiles_interleaved_with_sprites_resolve_in_painter_order() {
    let (mut app, image, camera) = scene(Color::WHITE);
    let world = app.world_mut().unwrap();
    world.entity_mut(camera).insert(x4());
    world.spawn(Sprite::from_color(Vec2::splat(8.), RED).with_layer(-1));
    let mut map = Tilemap::new(Vec2::splat(4.));
    map.set_cell(
        TileCoord::new(0, 0),
        TileCell::new(TileIndex::new(0)).with_color(GREEN),
    );
    world.spawn((map, Transform::from_xy(-2., -2.)));
    world.spawn(Sprite::from_color(Vec2::splat(1.), BLUE).with_layer(1));
    let requirements = world.resource::<GpuDeviceRequirements>().clone();
    assert!(requirements.optional_immediate_size > 0);
    let mut probe = Probe::with_device(app, image, requirements);
    let gpu = probe.renderer.context();
    if gpu.adapter().get_info().backend == wgpu::Backend::Metal {
        assert!(gpu.device().features().contains(wgpu::Features::IMMEDIATES));
    }
    let (frame, report) = steady(&mut probe);
    assert_inline(&probe, &report);
    assert_eq!(frame.at(Vec2::X * 3.), [1., 0., 0., 1.]);
    assert_eq!(frame.at(Vec2::X), [0., 1., 0., 1.]);
    assert_eq!(frame.at(PIXEL_CENTER), [0., 0., 1., 1.]);
    finish(probe);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn msaa_viewport_prefill_preserves_shared_and_isolated_camera_backgrounds() {
    for mode in [PostProcessMode::Disabled, PostProcessMode::Inherit] {
        let image = RenderImagePacket::new(
            RenderImage2d::allocate_handle().unwrap(),
            Extent2d::new(WIDTH, HEIGHT).unwrap(),
        )
        .unwrap()
        .with_post_process_mode(mode)
        .with_hdr();
        let (mut app, first) = fixture_for(image, VIEW_HEIGHT);
        let world = app.world_mut().unwrap();
        let mut camera = world.get_mut::<Camera>(first).unwrap();
        camera.clear_color = Some(BLUE);
        camera.render_layers = RenderLayers::layer(0);
        let second = Camera {
            viewport: ViewportRect::new(WIDTH / 4, HEIGHT / 4, WIDTH / 2, HEIGHT / 2),
            ..(*camera)
                .with_order(1)
                .with_render_layers(RenderLayers::layer(1))
                .with_clear_color(GREEN)
                .with_viewport_clear(true)
        };
        let second = world.spawn((second, x4())).id();
        let mut probe = Probe::new(app, image);
        let (frame, report) = steady(&mut probe);
        assert_raster_settings(&mut probe, second, 4, false, false);
        let graph = graph(&report, image);
        let clear = graph
            .passes
            .iter()
            .find(|p| p.name == "nara.2d.clear_viewport")
            .unwrap();
        assert_eq!(clear.reads.is_empty(), mode == PostProcessMode::Inherit);
        for name in ["nara.2d.msaa_prefill", "nara.2d.msaa_resolve"] {
            assert!(graph.passes.iter().any(|p| p.name == name));
        }
        assert!(
            !graph
                .passes
                .iter()
                .any(|p| p.name == "nara.view.layer_clear")
        );
        assert_eq!(frame.at(PIXEL_CENTER), [0., 1., 0., 1.]);
        for point in [Vec2::X, -Vec2::X, Vec2::Y, -Vec2::Y] {
            assert_eq!(frame.at(point * 3.), [0., 0., 1., 1.]);
        }
        finish(probe);
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn composited_additive_light_blends_rgb_and_coverage_once() {
    let (mut app, image, camera) = scene(Color::rgb(0.5, 0.5, 0.5));
    let world = app.world_mut().unwrap();
    world.get_mut::<Camera>(camera).unwrap().clear_color = Some(BLUE.with_alpha(0.5));
    world.spawn(
        Sprite::from_color(Vec2::splat(2.), RED.with_alpha(0.5))
            .with_alpha_mode(AlphaMode::Blend(nara_asset::BlendMode::Additive)),
    );
    let mut probe = Probe::new(app, image);
    let (frame, report) = steady(&mut probe);
    let graph = graph(&report, image);
    assert_eq!(
        graph
            .passes
            .iter()
            .filter(|p| p.name == "nara.2d.lighting")
            .count(),
        1
    );
    assert!(graph.passes.iter().any(|p| p.name == "nara.2d.unlit"));
    // One sprite per layer, two composite draws and one scene output.
    assert_eq!(report.draw_calls(RenderFrameTarget::Image(image)), 5);
    assert_eq!(frame.at(PIXEL_CENTER), [0.25, 0., 0.5, 0.75]);
    assert_eq!(frame.at(Vec2::X * 3.), [0., 0., 0.5, 0.5]);
    finish(probe);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn canvas_draw_copy_composite_and_empty_scopes_keep_clear_pixels() {
    for (draw_first, copy_first, empty) in [
        (true, false, false),
        (false, true, false),
        (false, false, false),
        (false, false, true),
    ] {
        let (mut app, image, camera) = scene(Color::WHITE);
        let world = app.world_mut().unwrap();
        world.get_mut::<Camera>(camera).unwrap().clear_color = Some(BLUE);
        let group = world
            .spawn((
                CanvasGroup2d::default().with_opacity(if empty { 0. } else { 0.5 }),
                Transform::IDENTITY,
            ))
            .id();
        let child = rectangle(world, Vec2::ZERO, Vec2::splat(2.), RED);
        world.entity_mut(child).insert(ChildOf(group));
        if draw_first {
            world.spawn((
                Sprite::from_color(Vec2::splat(1.), GREEN).with_layer(-1),
                Transform::from_xy(-3., 0.),
            ));
        }
        if copy_first {
            world.spawn(BackBufferCopy2d {
                layer: -1,
                ..Default::default()
            });
            world.spawn((
                Sprite::from_color(Vec2::splat(1.), Color::WHITE).with_layer(1),
                BackBufferSprite2d,
                Transform::from_xy(3., 0.),
            ));
        }
        let mut probe = Probe::new(app, image);
        let (frame, report) = steady(&mut probe);
        assert!(
            graph(&report, image)
                .passes
                .iter()
                .any(|p| p.name == "nara.2d.canvas")
        );
        let blue = [0., 0., 1., 1.];
        assert_eq!(
            frame.at(PIXEL_CENTER),
            if empty { blue } else { [0.5, 0., 0.5, 1.] }
        );
        assert_eq!(frame.at(Vec2::X * 3.), blue);
        assert_eq!(
            frame.at(Vec2::X * -3.),
            if draw_first { [0., 1., 0., 1.] } else { blue }
        );
        finish(probe);
    }
}

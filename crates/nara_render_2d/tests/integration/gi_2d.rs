//! Native offscreen end-to-end tests. Set NARA_GI_CAPTURE_DIR to keep the readbacks.
use crate::{Gi2dBudget, Gi2dDiagnostics, Gi2dViewDiagnostics, prelude::*};
use nara_app::App;
use nara_asset::{AssetPlugin, add_asset};
use nara_core::{Color, Vec2};
use nara_ecs::{Entity, World};
use nara_render_core::{
    Extent2d, ExtractedViews, PostProcessMode, RenderImage2d, RenderImagePacket, RenderPlugin,
    RenderTarget, ViewportRect,
    gpu::{GpuContext, GpuDeviceRequirements, GpuFeatureTier},
    image::{ImageColorSpace, ImageExtent, ImageFormat, ImagePreparePlugin},
};
use nara_render_host::{OffscreenRunner, RenderThreadingMode, write_rgba8_png};
use nara_scene::spatial::{SpatialPlugin, Transform};
use std::time::Duration;

const W: u32 = 320;
const H: u32 = 192;
const STEP: Duration = Duration::from_millis(17);
const RED: Color = Color::rgb(1., 0., 0.);
const BLUE: Color = Color::rgb(0., 0., 1.);
fn settings() -> Gi2dSettings {
    Gi2dSettings {
        enabled: true,
        ..Default::default()
    }
}
fn fixture() -> (App, RenderImagePacket, Entity) {
    let packet = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(W, H).unwrap(),
    )
    .unwrap()
    .with_post_process_mode(PostProcessMode::Disabled);
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        SpatialPlugin,
        RenderPlugin::default(),
        FlatViewPlugin,
        ImagePreparePlugin,
        SpriteRenderPlugin,
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(LightingDefaults2d(Lighting2d {
        ambient: Color::BLACK,
    }));
    let camera = world
        .spawn((
            Camera::default()
                .with_target(RenderTarget::Image(packet.image()))
                .try_with_projection(nara_render_data::CameraProjection::Orthographic {
                    height: 6.,
                    zoom: 1.,
                    near: 0.1,
                    far: 1000.,
                })
                .unwrap()
                .with_clear_color(Color::BLACK),
            settings(),
        ))
        .id();
    (app, packet, camera)
}
fn run(app: App, packet: RenderImagePacket, tier: Option<GpuFeatureTier>) -> OffscreenRunner {
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
    descriptor.backends = if cfg!(target_os = "macos") {
        wgpu::Backends::METAL
    } else {
        wgpu::Backends::VULKAN
    };
    let gpu = GpuContext::request_with_requirements(
        wgpu::Instance::new(descriptor),
        None,
        GpuDeviceRequirements {
            max_feature_tier: tier,
            ..Default::default()
        },
    )
    .unwrap();
    eprintln!(
        "GI device {:?}, {:?}",
        gpu.adapter().get_info(),
        gpu.feature_tier()
    );
    OffscreenRunner::new(gpu, app, Some(packet), Default::default()).unwrap()
}
fn edit(runner: &mut OffscreenRunner, edit: impl FnOnce(&mut World)) {
    let result = runner
        .runtime_mut()
        .with_driver_scope(|scope| scope.with_world_mut(edit))
        .unwrap();
    assert!(result.post_operation_fault.is_none());
}
fn draw(runner: &mut OffscreenRunner) -> Vec<u8> {
    let output = runner.step(STEP).unwrap();
    runner.readback_primary(&output).unwrap()
}
fn info(
    runner: &mut OffscreenRunner,
    packet: RenderImagePacket,
    camera: Entity,
) -> Gi2dViewDiagnostics {
    let world = runner.runtime_mut().world();
    let view = world
        .resource::<ExtractedViews>()
        .as_slice()
        .iter()
        .find(|v| v.camera_entity == camera)
        .unwrap();
    world
        .resource::<Gi2dDiagnostics>()
        .view(RenderTarget::Image(packet.image()), view.id)
        .unwrap()
}
fn pixel(frame: &[u8], x: u32, y: u32) -> [u8; 3] {
    let start = ((y * W + x) * 4) as usize;
    frame[start..start + 3].try_into().unwrap()
}
fn save(name: &str, width: u32, rgba: &[u8]) {
    if let Some(dir) = std::env::var_os("NARA_GI_CAPTURE_DIR") {
        std::fs::create_dir_all(&dir).unwrap();
        write_rgba8_png(std::path::PathBuf::from(dir).join(name), width, H, rgba).unwrap();
    }
}
fn receiver(world: &mut World) -> Entity {
    world
        .spawn(Sprite::from_color(
            Vec2::new(11., 7.),
            Color::rgb(0.55, 0.55, 0.55),
        ))
        .id()
}
fn emitter(world: &mut World, x: f32, color: Color) -> Entity {
    world
        .spawn((
            Sprite::from_color(Vec2::new(0.55, 3.5), Color::BLACK).with_layer(1),
            Transform::from_xy(x, 0.),
            Emissive2d {
                color,
                intensity: 1.,
                gi_strength: 4.,
                ..Default::default()
            },
        ))
        .id()
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn emissive_only_wall_break_and_repair() {
    let (mut app, packet, camera) = fixture();
    let world = app.world_mut().unwrap();
    receiver(world);
    let lava = emitter(world, -3., Color::rgb(1., 0.18, 0.025));
    let wall = |height| LightOccluder2d::rect(Vec2::new(0.22, height));
    for y in [-3., 3.] {
        world.spawn((wall(4.), Transform::from_xy(0., y)));
    }
    // The destructible center is a single collision cell just 0.1 texel wide.
    let width = 0.1 / 32.;
    let mut map = Tilemap::new(Vec2::new(width, 2.));
    map.set_tile_definitions(&[TileDefinition {
        solid: true,
        ..Default::default()
    }]);
    let coord = TileCoord::new(0, 0);
    map.set_cell(coord, TileCell::new(TileIndex::new(0)));
    let middle = world
        .spawn((
            map,
            TilemapOccluder2d::default(),
            Transform::from_xy(-width * 0.5, -1.),
        ))
        .id();
    let mut runner = run(app, packet, None);
    let intact = draw(&mut runner);
    let active = info(&mut runner, packet, camera);
    assert_eq!(
        active.status,
        Gi2dViewStatus {
            solver: Gi2dSolver::RadianceCascades,
            fallback: None
        }
    );
    assert_eq!(active.cascade_count, 4);
    assert!(active.probe_extent[0] >= W / 2 && active.probe_extent[1] >= H / 2);
    edit(&mut runner, |world| {
        assert!(
            world
                .get_mut::<Tilemap>(middle)
                .unwrap()
                .remove_cell(coord)
                .is_some()
        );
    });
    let broken = draw(&mut runner);
    let row = W as usize * 4;
    let pair: Vec<u8> = intact
        .chunks_exact(row)
        .zip(broken.chunks_exact(row))
        .flat_map(|(a, b)| a.iter().chain(b).copied())
        .collect();
    save("gi_wall_intact_vs_broken.png", 2 * W, &pair);
    let steady = runner.step(STEP).unwrap();
    assert_eq!(steady.report.work.created_texture_calls, 0);
    assert_eq!(steady.report.work.created_buffer_calls, 0);
    assert!(runner.readback_primary(&steady).unwrap() == broken);
    let warm = pixel(&intact, 104, 96);
    let dark = pixel(&intact, 206, 96);
    let lit = pixel(&broken, 206, 96);
    eprintln!("warm {warm:?}, blocked {dark:?}, after destruction {lit:?}");
    assert!(warm[0] > 120 && warm[0] > warm[1] && warm[1] > warm[2]);
    assert!(dark[0] < 6 && lit[0] > 70 && lit[0] > lit[1]);
    edit(&mut runner, |world| {
        world
            .get_mut::<Tilemap>(middle)
            .unwrap()
            .set_cell(coord, TileCell::new(TileIndex::new(0)));
    });
    assert!(draw(&mut runner) == intact);
    edit(&mut runner, |world| {
        world.get_mut::<Emissive2d>(lava).unwrap().gi_strength = 0.
    });
    let off = draw(&mut runner);
    assert_eq!(pixel(&off, 104, 96), [0; 3]);
    assert_eq!(pixel(&off, 64, 96), pixel(&intact, 64, 96));
    // The host includes per-scope samples when built with gpu-timestamps.
    eprintln!("{}", runner.timing_summary());
    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn rgb_l1_normals_and_omnidirectional_control() {
    let (mut app, packet, camera) = fixture();
    let world = app.world_mut().unwrap();
    let surface = receiver(world);
    let normals = (0..64)
        .flat_map(|x| [if x < 32 { 3 } else { 252 }, 128, 153, 255])
        .collect();
    let map = add_asset(
        world,
        ImageAsset::new(
            ImageExtent::new(64, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            normals,
        )
        .unwrap(),
    )
    .unwrap();
    world.get_mut::<Sprite>(surface).unwrap().normal_map = Some(map);
    let red = emitter(world, -3.5, RED);
    let blue = emitter(world, 3.5, BLUE);
    let mut runner = run(app, packet, None);
    let frame = draw(&mut runner);
    save("gi_rgb_l1_normals.png", W, &frame);
    edit(&mut runner, |world| {
        world
            .get_mut::<Gi2dSettings>(camera)
            .unwrap()
            .use_normal_direction = false
    });
    let flat = draw(&mut runner);
    for (x, dominant, other) in [(155, 0, 2), (164, 2, 0)] {
        let p = pixel(&frame, x, 96);
        let q = pixel(&flat, x, 96);
        eprintln!("x={x} directional {p:?} L0 {q:?}");
        assert!(p[dominant] > 100 && p[dominant].saturating_sub(p[other]) > 65);
        assert!(q[0].abs_diff(q[2]) < 30 && q[other] > p[other] + 25);
    }
    // Rotate the light axis and change only tangent-space green. This catches
    // swapped layers, a missing L1y term and image-space Y sign mistakes.
    edit(&mut runner, |world| {
        world.entity_mut(camera).insert(Gi2dSettings {
            cascade_count: 6,
            ..settings()
        });
        for (entity, y) in [(red, 2.), (blue, -2.)] {
            world.entity_mut(entity).insert(Transform::from_xy(0., y));
            world.get_mut::<Sprite>(entity).unwrap().size = Vec2::new(3.5, 0.55);
        }
        let pixels = (0..64)
            .flat_map(|x| [128, if x < 32 { 252 } else { 3 }, 153, 255])
            .collect();
        let map = add_asset(
            world,
            ImageAsset::new(
                ImageExtent::new(64, 1),
                ImageFormat::Rgba8,
                ImageColorSpace::Linear,
                pixels,
            )
            .unwrap(),
        )
        .unwrap();
        world.get_mut::<Sprite>(surface).unwrap().normal_map = Some(map);
    });
    let vertical = draw(&mut runner);
    let up = pixel(&vertical, 155, 96);
    let down = pixel(&vertical, 164, 96);
    assert!(
        up[0].saturating_sub(up[2]) > 65 && down[2].saturating_sub(down[0]) > 65,
        "{up:?} {down:?}"
    );
    assert_eq!(info(&mut runner, packet, camera).cascade_count, 6);
    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn two_views_with_identical_world_coordinates_are_isolated() {
    let (mut app, packet, a) = fixture();
    let world = app.world_mut().unwrap();
    let mut camera = *world.get::<Camera>(a).unwrap();
    camera.viewport = ViewportRect::new(0, 0, W / 2, H);
    camera.render_layers = RenderLayers::layer(0);
    world.entity_mut(a).insert(camera);
    camera.viewport = ViewportRect::new(W / 2, 0, W / 2, H);
    camera.render_layers = RenderLayers::layer(1);
    let b = world
        .spawn((
            camera.with_order(1).with_viewport_clear(true),
            Gi2dSettings {
                cascade_count: 5,
                resolution_scale: Gi2dResolutionScale::Full,
                ..settings()
            },
        ))
        .id();
    let floor = receiver(world);
    world.entity_mut(floor).insert(RenderLayers::ALL);
    for (layer, color) in [(0, RED), (1, Color::rgb(0., 1., 0.))] {
        let light = emitter(world, -1.5, color);
        world.entity_mut(light).insert(RenderLayers::layer(layer));
    }
    let mut runner = run(app, packet, None);
    let frame = draw(&mut runner);
    for x in [70, 80, 90] {
        let left = pixel(&frame, x, 96);
        let right = pixel(&frame, x + W / 2, 96);
        assert!(
            left[0] > 90 && left[1] == 0 && right[1] > 90 && right[0] == 0,
            "{left:?}, {right:?}"
        );
    }
    assert_eq!(info(&mut runner, packet, a).cascade_count, 4);
    assert_eq!(info(&mut runner, packet, b).cascade_count, 5);
    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn pipelined_world_texels_and_explicit_fallbacks() {
    for (tier, budget, reason) in [
        (None, Gi2dBudget::default(), None),
        (
            Some(GpuFeatureTier::DownlevelNoCompute),
            Gi2dBudget::default(),
            Some(Gi2dFallbackReason::NoCompute),
        ),
        (
            None,
            Gi2dBudget { bytes_per_view: 64 },
            Some(Gi2dFallbackReason::BudgetExceeded),
        ),
    ] {
        let (mut app, packet, camera) = fixture();
        let world = app.world_mut().unwrap();
        world.insert_resource(budget);
        world.entity_mut(camera).insert(LightingRaster2d {
            snap: LightingSnap2d::WorldTexel {
                size: 0.5,
                origin: Vec2::ZERO,
            },
            ..Default::default()
        });
        receiver(world);
        emitter(world, -3., RED);
        let mut runner = run(app, packet, tier);
        runner
            .set_threading_mode(RenderThreadingMode::Pipelined)
            .unwrap();
        let first = draw(&mut runner);
        edit(&mut runner, |world| {
            world
                .entity_mut(camera)
                .insert(Transform::from_xy(0.007, 0.));
        });
        let next = draw(&mut runner);
        let status = runner.threading_status();
        assert_eq!(
            status.effective,
            RenderThreadingMode::Pipelined,
            "{status:?}"
        );
        assert_eq!(status.fallback_reason, None);
        assert!(runner.worker_thread_id().is_some());
        assert_eq!(info(&mut runner, packet, camera).status.fallback, reason);
        let status = runner.runtime_mut().world().resource::<Gi2dStatus>();
        assert_eq!(status.views.len(), 1);
        assert_eq!(status.views.values().next().unwrap().fallback, reason);
        let center = pixel(&first, 160, 96);
        assert_eq!(center[0] > 90, reason.is_none(), "{center:?}");
        for x in 160..176 {
            assert_eq!(pixel(&next, x, 96), center);
        }
        if reason.is_none() {
            assert_ne!(pixel(&first, 96, 96), center);
            edit(&mut runner, |world| {
                world
                    .entity_mut(camera)
                    .insert(Transform::from_xy(1. / 32., 0.));
            });
            let panned = draw(&mut runner);
            for x in 100..220 {
                assert_eq!(pixel(&panned, x, 96), pixel(&first, x + 1, 96));
            }
            edit(&mut runner, |world| {
                world.entity_mut(camera).insert(Gi2dSettings::default());
            });
            assert_eq!(pixel(&draw(&mut runner), 160, 96), [0; 3]);
            assert_eq!(
                info(&mut runner, packet, camera).status.fallback,
                Some(Gi2dFallbackReason::Disabled)
            );
        }
        runner.finish().unwrap();
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn overscan_emitters_light_a_canvas_without_affecting_unlit_draws() {
    let (mut app, packet, camera) = fixture();
    let world = app.world_mut().unwrap();
    world.entity_mut(camera).insert(LightingRaster2d {
        msaa: Msaa2d::X4,
        ..Default::default()
    });
    let group = world
        .spawn((
            CanvasGroup2d::default().with_opacity(0.75),
            Transform::IDENTITY,
        ))
        .id();
    let floor = receiver(world);
    world
        .entity_mut(floor)
        .insert(nara_scene::spatial::ChildOf(group));
    world.spawn((
        Sprite::from_color(Vec2::ONE, Color::WHITE).with_layer(2),
        Unlit2d,
    ));
    // All emitters lie beyond the left viewport edge but within the JFA margin.
    // More than four leaves exercise both escape links and additive coverage.
    for y in -3..=3 {
        let source = emitter(world, -5.6, RED);
        world.get_mut::<Sprite>(source).unwrap().size = Vec2::splat(0.45);
        world
            .entity_mut(source)
            .insert(Transform::from_xy(-5.6, y as f32 * 0.5));
    }
    let mut runner = run(app, packet, None);
    let lit = draw(&mut runner);
    let glow = pixel(&lit, 32, 96);
    assert!(glow[0] > 90 && glow[1] == 0 && glow[2] == 0, "{glow:?}");
    edit(&mut runner, |world| {
        world.entity_mut(camera).insert(Gi2dSettings::default());
    });
    let dark = draw(&mut runner);
    assert_eq!(pixel(&dark, 32, 96), [0; 3]);
    assert_eq!(pixel(&lit, 160, 96), [255; 3]);
    assert_eq!(pixel(&lit, 160, 96), pixel(&dark, 160, 96));
    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn shape_emitters_use_local_contours_and_update_without_a_camera_move() {
    use nara_core::Vec4;
    use nara_render_data::{SdfPrimitive2d, SdfShape2d};
    let (mut app, packet, _) = fixture();
    let world = app.world_mut().unwrap();
    receiver(world);
    let lamp = world
        .spawn((
            Transform::from_xy(-2., 0.),
            SdfShape2d {
                primitive: SdfPrimitive2d::Circle { radius: 1. },
                ..Default::default()
            },
            Emissive2d {
                intensity: 1.,
                color: RED,
                gi_strength: 4.,
                ..Default::default()
            },
        ))
        .id();
    let mut runner = run(app, packet, None);
    let round = draw(&mut runner);
    assert!(pixel(&round, 160, 96)[0] > 90);
    edit(&mut runner, |world| {
        world.get_mut::<SdfShape2d>(lamp).unwrap().primitive = SdfPrimitive2d::RoundedRect {
            size: Vec2::splat(2.),
            radii: Vec4::ONE,
        };
    });
    let equivalent = draw(&mut runner);
    assert!(round == equivalent);
    edit(&mut runner, |world| {
        world.get_mut::<SdfShape2d>(lamp).unwrap().primitive = SdfPrimitive2d::RoundedRect {
            size: Vec2::splat(2.),
            radii: Vec4::ZERO,
        };
    });
    let square = draw(&mut runner);
    assert!(pixel(&square, 124, 68)[0] > pixel(&round, 124, 68)[0]);
    runner.finish().unwrap();
}

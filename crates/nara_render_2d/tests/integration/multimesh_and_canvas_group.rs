use std::{
    f32::consts::{FRAC_PI_2, FRAC_PI_4},
    path::PathBuf,
    time::Duration,
};

use nara_app::App;
use nara_asset::{AssetPlugin, Handle, add_asset};
use nara_core::{Color, Vec2};
use nara_ecs::{Entity, World, bevy_ecs::entity_disabling::Disabled};
use nara_picking::RayPickQuery2d;
use nara_render_2d::{
    BackBufferCopy2d, BackBufferSprite2d, Camera, CanvasBlendMode2d, CanvasGroup2d, ClipMask2d,
    FlatViewPlugin, MultiMesh2d, MultiMesh2dInstance, MultiMesh2dInstances, Pickable2d,
    RenderLayers, SpriteMask2d, SpriteMaskMode, SpriteMaskReceiver2d,
    lighting::{LightOccluder2d, LightShadow2d, Lighting2d, PointLight2d, Unlit2d},
    material::AlphaMode,
    sprite::{Sprite, TextureRegion},
    sprite_render::SpriteRenderPlugin,
};
use nara_render_core::{
    Extent2d, NormalizedViewport, PostProcessMode, RenderFrameTarget, RenderImage2d,
    RenderImagePacket, RenderPlugin, RenderTarget,
    gpu::{GpuDeviceRequirements, RenderFrameOutput, pass::GpuFeatureTier},
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, ImagePreparePlugin},
};
use nara_render_data::ParallaxLayer2d;
use nara_render_host::{OffscreenRunner, OffscreenRunnerConfig};
use nara_scene::spatial::{ChildOf, SpatialPlugin, Transform, Visibility};

#[test]
fn multimesh_batch_uses_unified_planar_transforms_and_rejects_shear_atomically() {
    use nara_core::Vec3;
    use nara_render_2d::MultiMesh2dInstancesError;

    let mut instances = MultiMesh2dInstances::new(vec![MultiMesh2dInstance::default()]).unwrap();
    let pose = Transform::from_xyz(11.0, 13.0, 19.0)
        .with_rotation_z(0.25)
        .with_scale(Vec3::new(-2.0, 3.0, 1.0));
    instances
        .edit_batch(|batch| batch.set_transform(0, pose).unwrap())
        .unwrap();
    let before = instances.as_slice()[0];
    assert_eq!(before.translation, pose.xy());
    assert!(before.scale.x * before.scale.y < 0.0);
    let shear = Transform::from_rotation_x(0.8).with_rotation(
        nara_core::Quat::from_rotation_x(0.8) * nara_core::Quat::from_rotation_z(0.5),
    );
    let expected = MultiMesh2dInstancesError::UnrepresentablePlanarTransform(0);
    let error = instances.edit_batch(|batch| {
        batch.set_transform(0, Transform::IDENTITY).unwrap();
        assert_eq!(batch.set_transform(0, shear), Err(expected));
    });
    assert_eq!(error, Err(expected));
    assert_eq!(instances.as_slice(), &[before]);
}

const WIDTH: u32 = 256;
const HEIGHT: u32 = 192;
const VIEW_HEIGHT: f32 = 12.0;
const STEP: Duration = Duration::from_millis(16);
const RED: Color = Color::rgb(1.0, 0.0, 0.0);
const GREEN: Color = Color::rgb(0.0, 1.0, 0.0);
const BLUE: Color = Color::rgb(0.0, 0.0, 1.0);

fn fixture() -> (App, RenderImagePacket) {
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
    let packet = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(WIDTH, HEIGHT).unwrap(),
    )
    .unwrap()
    .with_post_process_mode(PostProcessMode::Disabled);
    (app, packet)
}

fn camera(image: RenderImagePacket, clear: Color) -> Camera {
    Camera::default()
        .with_target(RenderTarget::Image(image.image()))
        .try_with_projection(nara_render_data::CameraProjection::Orthographic {
            height: VIEW_HEIGHT,
            zoom: 1.0,
            near: 0.1,
            far: 1000.0,
        })
        .unwrap()
        .with_clear_color(clear)
}

fn start(app: App, packet: RenderImagePacket) -> OffscreenRunner {
    start_tier(app, packet, None)
}

fn start_tier(
    app: App,
    packet: RenderImagePacket,
    tier: Option<GpuFeatureTier>,
) -> OffscreenRunner {
    let gpu = OffscreenRunner::request_gpu(
        Some(if cfg!(target_os = "macos") {
            wgpu::Backends::METAL
        } else {
            wgpu::Backends::VULKAN
        }),
        Some(GpuDeviceRequirements {
            max_feature_tier: tier,
            ..Default::default()
        }),
    )
    .unwrap();
    if let Some(tier) = tier {
        assert_eq!(gpu.feature_tier(), tier);
        assert!(!gpu.capabilities().compute_shaders);
    }
    let adapter = gpu.adapter().get_info();
    assert_eq!(
        adapter.backend,
        if cfg!(target_os = "macos") {
            wgpu::Backend::Metal
        } else {
            wgpu::Backend::Vulkan
        }
    );
    eprintln!("{:?} adapter: {}", adapter.backend, adapter.name);
    OffscreenRunner::new(
        gpu,
        app,
        Some(packet),
        OffscreenRunnerConfig {
            warmup_frames: 3,
            assert_zero_steady_allocations: true,
            ..Default::default()
        },
    )
    .unwrap()
}

fn edit(runner: &mut OffscreenRunner, edit: impl FnOnce(&mut World)) {
    let result = runner
        .runtime_mut()
        .with_driver_scope(|scope| scope.with_world_mut(edit))
        .unwrap();
    assert!(result.post_operation_fault.is_none());
}

fn capture(runner: &OffscreenRunner, output: &RenderFrameOutput, name: &str) {
    if let Some(directory) = std::env::var_os("NARA_2D_SUBTREE_CAPTURE") {
        runner
            .write_primary_png(output, PathBuf::from(directory).join(name))
            .unwrap();
    }
}

fn pixel(pixels: &[u8], x: u32, y: u32) -> [u8; 4] {
    let offset = ((y * WIDTH + x) * 4) as usize;
    pixels[offset..offset + 4].try_into().unwrap()
}

fn at(pixels: &[u8], x: f32, y: f32) -> [u8; 4] {
    let position = raster_position(x, y);
    pixel(pixels, position.x as u32, position.y as u32)
}

fn raster_position(x: f32, y: f32) -> Vec2 {
    let scale = HEIGHT as f32 / VIEW_HEIGHT;
    Vec2::new(
        WIDTH as f32 * 0.5 + x * scale,
        HEIGHT as f32 * 0.5 - y * scale,
    )
}

fn pick(
    runner: &OffscreenRunner,
    output: &RenderFrameOutput,
    packet: RenderImagePacket,
    position: Vec2,
) -> Option<Entity> {
    let presented = output
        .report
        .presented_packet(RenderFrameTarget::Image(packet))
        .unwrap();
    RayPickQuery2d::pick_presented_pointer(
        runner.runtime().world(),
        RenderTarget::Image(packet.image()),
        presented.presentation_stamp(),
        presented.views()[0].id,
        position,
    )
    .map(|hit| hit.entity)
}

fn srgb(value: f32) -> u8 {
    let value = if value <= 0.003_130_8 {
        value * 12.92
    } else {
        1.055 * value.powf(1.0 / 2.4) - 0.055
    };
    (value * 255.0).round() as u8
}

fn rgba_eq(actual: [u8; 4], expected: [u8; 4], tolerance: u8) {
    assert!(
        actual
            .iter()
            .zip(expected)
            .all(|(a, b)| a.abs_diff(b) <= tolerance),
        "actual={actual:?}, expected={expected:?}"
    );
}

fn texture(world: &mut World, pixels: &[[u8; 4]]) -> Handle<ImageAsset> {
    add_asset(
        world,
        ImageAsset::new(
            ImageExtent::new(pixels.len() as u32, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            pixels.as_flattened().to_vec(),
        )
        .unwrap(),
    )
    .unwrap()
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn translucent_render_target_preserves_coverage_for_all_stock_2d_geometry() {
    use nara_render_2d::mesh2d::{Mesh2d, Mesh2dAsset, Mesh2dPlugin};
    use nara_render_core::RenderImageTargets;

    let (mut app, output) = fixture();
    app.add_plugin(Mesh2dPlugin).unwrap();
    let source = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), output.extent())
        .unwrap()
        .with_post_process_mode(PostProcessMode::Disabled);
    let world = app.world_mut().unwrap();
    world.resource_mut::<RenderImageTargets>().insert(source);
    let source_layer = RenderLayers::layer(1);
    world.spawn(camera(source, Color::TRANSPARENT).with_render_layers(source_layer));
    world.spawn((
        Sprite::from_color(Vec2::splat(32.0), Color::rgba(1.0, 0.0, 0.0, 0.5)),
        source_layer,
    ));
    world.spawn(camera(output, Color::TRANSPARENT));

    let tint = Color::rgba(1.0, 1.0, 1.0, 0.5);
    let size = Vec2::splat(3.0);
    world.spawn((
        Sprite::from_image(source.image(), size).with_tint(tint),
        Transform::from_xy(-4.0, 0.0),
    ));
    let geometry = add_asset(world, Mesh2dAsset::try_rect(size, Color::WHITE).unwrap()).unwrap();
    world.spawn(
        Mesh2d::new(geometry)
            .with_texture(source.image())
            .with_tint(tint),
    );
    world.spawn((
        MultiMesh2d {
            instances: MultiMesh2dInstances::new(vec![MultiMesh2dInstance {
                color: tint,
                ..Default::default()
            }])
            .unwrap(),
            texture: Some(source.image().into()),
            ..MultiMesh2d::default().rect(size)
        },
        Transform::from_xy(4.0, 0.0),
    ));

    for (y, cutoff) in [(3.5, 0.2), (-3.5, 0.3)] {
        let mask = AlphaMode::Mask { cutoff };
        world.spawn((
            Sprite::from_image(source.image(), size)
                .with_tint(tint)
                .with_alpha_mode(mask),
            Transform::from_xy(-4.0, y),
        ));
        world.spawn((
            Mesh2d::new(geometry)
                .with_texture(source.image())
                .with_tint(tint)
                .with_alpha_mode(mask),
            Transform::from_xy(0.0, y),
        ));
        world.spawn((
            MultiMesh2d {
                instances: MultiMesh2dInstances::new(vec![MultiMesh2dInstance {
                    color: tint,
                    ..Default::default()
                }])
                .unwrap(),
                texture: Some(source.image().into()),
                alpha_mode: mask,
                ..MultiMesh2d::default().rect(size)
            },
            Transform::from_xy(4.0, y),
        ));
    }
    let mut runner = start(app, output);
    let frame = runner.step_frames(4, STEP).unwrap();
    capture(&runner, &frame, "translucent-target-stock-geometry.png");
    let pixels = runner.readback_primary(&frame).unwrap();
    for x in [-4.0, 0.0, 4.0] {
        rgba_eq(at(&pixels, x, 0.0), [srgb(0.25), 0, 0, 64], 2);
        rgba_eq(at(&pixels, x, 3.5), [255, 0, 0, 255], 2);
        assert_eq!(at(&pixels, x, -3.5), [0; 4]);
    }
    assert_eq!(at(&pixels, 0.0, 1.75), [0; 4]);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn text_and_animated_tiles_reuse_steady_gpu_resources() {
    use nara_render_2d::prelude::{
        Text2d, Text2dAnchor, TileAnimationFrame, TileAtlasLayout, TileCell, TileCoord, TileIndex,
        TileSet, Tilemap,
    };
    let (mut app, packet) = fixture();
    let world = app.world_mut().unwrap();
    world.spawn(
        camera(packet, Color::BLACK)
            .try_with_projection(nara_render_data::CameraProjection::Orthographic {
                height: HEIGHT as f32,
                zoom: 1.0,
                near: 0.1,
                far: 1000.0,
            })
            .unwrap(),
    );
    world.spawn((
        Text2d {
            anchor: Text2dAnchor::Center,
            font_size: 32.,
            color: Color::rgb(0.4, 0.9, 1.),
            ..Text2d::new("Hello!")
        },
        Transform::from_xy(0., 32.),
    ));
    let image = texture(
        world,
        &[[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255]],
    );
    let set = TileSet::from_image(image, TileAtlasLayout::grid(Vec2::ONE, 3, 1))
        .with_sampler(nara_asset::image::SamplerDescriptor::NEAREST_CLAMP)
        .with_tile_animation(
            0,
            [
                TileAnimationFrame {
                    tile_id: 0,
                    duration_ms: 16,
                },
                TileAnimationFrame {
                    tile_id: 1,
                    duration_ms: 16,
                },
            ],
        )
        .unwrap();
    let mut map = Tilemap::new(Vec2::splat(32.)).with_tileset(add_asset(world, set).unwrap());
    map.set_cell(TileCoord::new(0, 0), TileCell::new(TileIndex(0)));
    map.set_cell(TileCoord::new(1, 0), TileCell::new(TileIndex(2)));
    world.spawn((map, Transform::from_xy(-32., -48.)));
    let mut runner = start(app, packet);
    let frame = runner.step_frames(5, STEP).unwrap();
    capture(&runner, &frame, "text-animated-tiles.png");
    let a = runner.readback_primary(&frame).unwrap();
    drop(frame);
    let frame = runner.step_frames(1, STEP).unwrap();
    let b = runner.readback_primary(&frame).unwrap();
    assert_ne!(pixel(&a, 112, 128), pixel(&b, 112, 128));
    for pixels in [&a, &b] {
        rgba_eq(pixel(pixels, 144, 128), [0, 0, 255, 255], 2);
        assert!(
            pixels[..(WIDTH * 90 * 4) as usize]
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|p| p[1] > 180 && p[2] > 180)
                .count()
                > 200
        );
    }
}

fn child_sprite(
    world: &mut World,
    parent: Entity,
    size: Vec2,
    color: Color,
    x: f32,
    layer: i32,
) -> Entity {
    world
        .spawn((
            Sprite::from_color(size, color).with_layer(layer),
            Transform::from_xy(x, 0.0),
            ChildOf(parent),
        ))
        .id()
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn multimesh_50k_instances_reuse_the_upload_and_geometric_capacity() {
    let (mut app, packet) = fixture();
    let world = app.world_mut().unwrap();
    world.spawn(
        camera(packet, Color::BLACK)
            .try_with_projection(nara_render_data::CameraProjection::Orthographic {
                height: HEIGHT as f32,
                zoom: 1.0,
                near: 0.1,
                far: 1000.0,
            })
            .unwrap(),
    );
    let mut instances: Vec<_> = (0..50_000)
        .map(|i| MultiMesh2dInstance {
            translation: Vec2::new(i as f32 % 250.0 - 124.5, (i / 250) as f32 * 0.8 - 79.6),
            color: GREEN,
            ..Default::default()
        })
        .collect();
    instances[49_999] = MultiMesh2dInstance {
        translation: Vec2::new(0.5, -0.5),
        scale: Vec2::splat(6.0),
        color: BLUE,
        ..Default::default()
    };
    let entity = world
        .spawn(MultiMesh2d {
            instances: MultiMesh2dInstances::new(instances.clone()).unwrap(),
            alpha_mode: AlphaMode::Opaque,
            lit: false,
            ..Default::default()
        })
        .id();
    let mut runner = start(app, packet);
    let first = runner.step(STEP).unwrap();
    assert_eq!(
        first
            .report
            .world_instances(RenderFrameTarget::Image(packet)),
        50_000
    );
    assert_eq!(first.report.draw_calls(RenderFrameTarget::Image(packet)), 1);
    assert_eq!(first.report.work.dirty_draw_slots, 50_000);
    assert!(first.report.work.draw_data_uploaded_bytes >= 50_000 * 64);
    drop(first);
    let steady = runner.step_frames(8, STEP).unwrap();
    assert_eq!(steady.report.work.dirty_draw_slots, 0);
    assert_eq!(steady.report.work.draw_data_uploaded_bytes, 0);
    assert_eq!(steady.report.work.issued_texture_write_calls, 0);
    let pixels = runner.readback_primary(&steady).unwrap();
    assert_eq!(pixel(&pixels, WIDTH / 2, HEIGHT / 2), [0, 0, 255, 255]);
    assert_eq!(pixel(&pixels, 4, HEIGHT / 2), [0, 255, 0, 255]);
    capture(&runner, &steady, "50k-instances.png");
    let steady_writes = steady.report.work.issued_buffer_write_calls;
    drop(steady);

    for (indices, writes) in [
        (vec![10, 11], 1),
        (vec![0, 49_999], 2),
        ((0..16).map(|i| 100 + i * 100).collect(), 16),
    ] {
        edit(&mut runner, |world| {
            let mut mesh = world.get_mut::<MultiMesh2d>(entity).unwrap();
            for &index in &indices {
                instances[index].custom_data.x += 1.0;
                mesh.instances
                    .set_range(index, &instances[index..=index])
                    .unwrap();
            }
        });
        let frame = runner.step(STEP).unwrap();
        let work = &frame.report.work;
        assert_eq!(work.dirty_draw_slots, indices.len());
        assert_eq!(work.draw_data_uploaded_bytes, indices.len() as u64 * 32);
        assert_eq!(work.issued_buffer_write_calls, steady_writes + writes);
    }

    // The initial 50,000 instances reserve the next power of two. A small growth reuses it.
    instances.push(MultiMesh2dInstance {
        translation: Vec2::new(0.5, -0.5),
        color: RED,
        ..Default::default()
    });
    edit(&mut runner, |world| {
        world.get_mut::<MultiMesh2d>(entity).unwrap().instances =
            MultiMesh2dInstances::new(instances).unwrap()
    });
    let updated = runner.step(STEP).unwrap();
    assert_eq!(updated.report.work.dirty_draw_slots, 50_001);
    assert_eq!(
        updated
            .report
            .world_instances(RenderFrameTarget::Image(packet)),
        50_001
    );
    assert_eq!(
        pixel(
            &runner.readback_primary(&updated).unwrap(),
            WIDTH / 2,
            HEIGHT / 2
        ),
        [255, 0, 0, 255]
    );
    drop(updated);
    edit(&mut runner, |world| {
        world.get_mut::<Transform>(entity).unwrap().translation.x = 1_000.0
    });
    let culled = runner.step_frames(8, STEP).unwrap();
    assert_eq!(
        culled
            .report
            .world_instances(RenderFrameTarget::Image(packet)),
        0
    );
    assert_eq!(culled.report.work.draw_data_uploaded_bytes, 0);
    drop(culled);
    edit(&mut runner, |world| {
        world.get_mut::<Transform>(entity).unwrap().translation.x = 0.0
    });
    let visible_again = runner.step(STEP).unwrap();
    assert_eq!(
        visible_again
            .report
            .world_instances(RenderFrameTarget::Image(packet)),
        50_001
    );
    assert_eq!(visible_again.report.work.dirty_draw_slots, 0);
    assert_eq!(visible_again.report.work.draw_data_uploaded_bytes, 0);
    assert_eq!(
        pixel(
            &runner.readback_primary(&visible_again).unwrap(),
            WIDTH / 2,
            HEIGHT / 2
        ),
        [255, 0, 0, 255]
    );
    drop(visible_again);

    edit(&mut runner, |world| {
        world
            .get_mut::<MultiMesh2d>(entity)
            .unwrap()
            .instances
            .set_range(
                50_000,
                &[MultiMesh2dInstance {
                    translation: Vec2::new(0.5, -0.5),
                    color: Color::WHITE,
                    ..Default::default()
                }],
            )
            .unwrap();
    });
    let edited = runner.step(STEP).unwrap();
    assert_eq!(edited.report.work.dirty_draw_slots, 1);
    assert_eq!(edited.report.work.draw_data_uploaded_bytes, 16);
    assert_eq!(
        pixel(
            &runner.readback_primary(&edited).unwrap(),
            WIDTH / 2,
            HEIGHT / 2
        ),
        [255; 4]
    );
    drop(edited);

    edit(&mut runner, |world| {
        world.get_mut::<MultiMesh2d>(entity).unwrap().visible_count = Some(50_000);
    });
    let limited = runner.step(STEP).unwrap();
    assert_eq!(
        limited
            .report
            .world_instances(RenderFrameTarget::Image(packet)),
        50_000
    );
    assert_eq!(limited.report.work.draw_data_uploaded_bytes, 0);
    assert_eq!(
        pixel(
            &runner.readback_primary(&limited).unwrap(),
            WIDTH / 2,
            HEIGHT / 2
        ),
        [0, 0, 255, 255]
    );
    drop(limited);
    // Edits past the draw prefix must already be resident when the prefix grows.
    edit(&mut runner, |world| {
        let mut mesh = world.get_mut::<MultiMesh2d>(entity).unwrap();
        let mut last = mesh.instances.as_slice()[50_000];
        last.color = RED;
        mesh.instances.set_range(50_000, &[last]).unwrap();
    });
    let hidden = runner.step(STEP).unwrap();
    assert_eq!(hidden.report.work.draw_data_uploaded_bytes, 16);
    drop(hidden);
    edit(&mut runner, |world| {
        world.get_mut::<MultiMesh2d>(entity).unwrap().visible_count = None;
    });
    let restored = runner.step(STEP).unwrap();
    assert_eq!(restored.report.work.draw_data_uploaded_bytes, 0);
    assert_eq!(
        pixel(
            &runner.readback_primary(&restored).unwrap(),
            WIDTH / 2,
            HEIGHT / 2
        ),
        [255, 0, 0, 255]
    );
    drop(restored);
    runner.renderer_mut().check_errors().unwrap();
    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn multimesh_disjoint_color_writes_update_both_quads_and_preserve_the_middle() {
    let (mut app, packet) = fixture();
    let world = app.world_mut().unwrap();
    world.spawn(camera(packet, Color::BLACK));
    let mut instances: Vec<_> = (0..33)
        .map(|index| MultiMesh2dInstance {
            translation: Vec2::new((index as f32 - 16.0) * 0.45, 0.0),
            color: if index == 16 { GREEN } else { Color::WHITE },
            ..Default::default()
        })
        .collect();
    let entity = world
        .spawn(MultiMesh2d {
            instances: MultiMesh2dInstances::new(instances.clone()).unwrap(),
            size: Vec2::new(0.375, 2.0),
            alpha_mode: AlphaMode::Opaque,
            lit: false,
            ..Default::default()
        })
        .id();
    let centers = [4, 16, 28].map(|i| instances[i].translation.x);
    let sample = |pixels: &[u8]| centers.map(|x| at(pixels, x, 0.0));
    let mut runner = start(app, packet);
    let steady = runner.step_frames(8, STEP).unwrap();
    assert_eq!(steady.report.work.dirty_draw_slots, 0);
    let steady_writes = steady.report.work.issued_buffer_write_calls;
    let green = [0, 255, 0, 255];
    assert_eq!(
        sample(&runner.readback_primary(&steady).unwrap()),
        [[255; 4], green, [255; 4]]
    );
    drop(steady);

    instances[4].color = RED;
    instances[28].color = BLUE;
    edit(&mut runner, |world| {
        world
            .get_mut::<MultiMesh2d>(entity)
            .unwrap()
            .instances
            .set_ranges(&[(28, &instances[28..29]), (4, &instances[4..5])])
            .unwrap();
    });
    let frame = runner.step(STEP).unwrap();
    let work = &frame.report.work;
    assert_eq!(work.dirty_draw_slots, 2);
    assert_eq!(work.draw_data_uploaded_bytes, 32);
    assert_eq!(work.issued_buffer_write_calls, steady_writes + 2);
    assert_eq!(
        sample(&runner.readback_primary(&frame).unwrap()),
        [[255, 0, 0, 255], green, [0, 0, 255, 255]]
    );
    capture(&runner, &frame, "disjoint-colors.png");
    drop(frame);
    runner.renderer_mut().check_errors().unwrap();
    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn multimesh_grid_preserves_per_instance_transform_color_and_uv() {
    let (mut app, packet) = fixture();
    let world = app.world_mut().unwrap();
    world.spawn(camera(packet, Color::BLACK));
    let atlas = texture(
        world,
        &[[255; 4], [255; 4], [255, 255, 0, 255], [255, 255, 0, 255]],
    );
    // End each region at its last texel center to keep bilinear taps in the same color.
    let white = TextureRegion::new(Vec2::ZERO, Vec2::new(0.375, 1.0));
    let yellow = TextureRegion::new(Vec2::new(0.625, 0.0), Vec2::new(0.375, 1.0));
    let instances = [
        (-3.0, 2.0, 0.0, RED, white),
        (3.0, 2.0, FRAC_PI_2, GREEN, yellow),
        (-3.0, -2.0, FRAC_PI_2, Color::WHITE, yellow),
        (3.0, -2.0, 0.0, BLUE, white),
    ]
    .map(|(x, y, rotation, color, uv_rect)| MultiMesh2dInstance {
        translation: Vec2::new(x, y),
        rotation,
        color,
        uv_rect,
        ..Default::default()
    });
    let mesh = MultiMesh2d {
        instances: MultiMesh2dInstances::new(Vec::from(instances)).unwrap(),
        size: Vec2::new(2.0, 0.5),
        texture: Some(atlas.into()),
        ..Default::default()
    };
    world.spawn((mesh.clone(), Transform::from_xy(0.5, -0.25)));
    world.spawn((mesh, Transform::from_xy(5.0, -0.25)));
    let mut runner = start(app, packet);
    let first = runner.step(STEP).unwrap();
    assert_eq!(
        first
            .report
            .world_instances(RenderFrameTarget::Image(packet)),
        8
    );
    assert_eq!(first.report.work.dirty_draw_slots, 4);
    drop(first);
    let output = runner.step_frames(6, STEP).unwrap();
    assert_eq!(output.report.work.draw_data_uploaded_bytes, 0);
    let pixels = runner.readback_primary(&output).unwrap();
    assert_eq!(at(&pixels, -3.1, 1.75), [255, 0, 0, 255]);
    assert_eq!(at(&pixels, 3.5, 2.45), [0, 255, 0, 255]);
    assert_eq!(at(&pixels, -2.5, -2.25), [255, 255, 0, 255]);
    assert_eq!(at(&pixels, -2.5, -1.55), [255, 255, 0, 255]);
    assert_eq!(at(&pixels, 4.1, -2.25), [0, 0, 255, 255]);
    assert_eq!(at(&pixels, 4.1, 1.75), [0, 0, 0, 255]);
    assert_eq!(at(&pixels, -2.5, 2.45), [0, 0, 0, 255]);
    assert_eq!(at(&pixels, 2.0, 1.75), [255, 0, 0, 255]);
    capture(&runner, &output, "instance-grid.png");
    drop(output);
    runner.renderer_mut().check_errors().unwrap();
    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn multimesh_and_sprites_share_tangent_normals_tiled_lights_and_jfa() {
    let (mut app, packet) = fixture();
    let world = app.world_mut().unwrap();
    world.spawn((
        camera(packet, Color::BLACK),
        Lighting2d {
            ambient: Color::rgb(0.04, 0.04, 0.04),
        },
    ));
    let normal = texture(world, &[[245, 128, 180, 255]]);
    let tint = Color::rgb(0.63, 0.44, 0.24);
    let instances =
        [(-1.0, Vec2::ONE), (1.0, Vec2::new(-1.0, 1.0))].map(|(y, scale)| MultiMesh2dInstance {
            translation: Vec2::new(-1.0, y),
            scale,
            color: tint,
            ..Default::default()
        });
    let multi = world
        .spawn(MultiMesh2d {
            instances: MultiMesh2dInstances::new(Vec::from(instances)).unwrap(),
            size: Vec2::splat(1.5),
            normal_map: Some(normal.into()),
            normal_scale: 1.25,
            ..Default::default()
        })
        .id();
    world.spawn((
        PointLight2d {
            radius: 12.0,
            intensity: 2.5,
            ..Default::default()
        },
        LightShadow2d {
            source_radius: 0.4,
            ..Default::default()
        },
        Transform::from_xy(4.0, -1.0),
    ));
    let mut runner = start(app, packet);
    let output = runner.step_frames(6, STEP).unwrap();
    assert_eq!(output.report.work.draw_data_uploaded_bytes, 0);
    let lit = runner.readback_primary(&output).unwrap();
    let facing = at(&lit, -1.0, -1.0);
    let reflected = at(&lit, -1.0, 1.0);
    assert!(
        facing[0] > reflected[0] + 60,
        "normal orientation {facing:?} vs {reflected:?}"
    );
    drop(output);

    edit(&mut runner, |world| {
        world.entity_mut(multi).insert(CanvasGroup2d::default());
        world.spawn((
            LightOccluder2d {
                half_extents: Vec2::new(0.4, 0.55),
            },
            Transform::from_xy(1.5, -1.0),
        ));
    });
    runner.warm_up_again(3);
    let output = runner.step_frames(7, STEP).unwrap();
    let shadowed = runner.readback_primary(&output).unwrap();
    let shadow = at(&shadowed, -1.0, -1.0);
    assert!(
        shadow[0] + 50 < facing[0],
        "JFA shadow {shadow:?} vs {facing:?}"
    );
    capture(&runner, &output, "lit-shadow.png");
    drop(output);

    edit(&mut runner, |world| {
        world.entity_mut(multi).remove::<MultiMesh2d>();
        for instance in instances {
            world.spawn((
                Sprite::from_color(Vec2::splat(1.5), tint)
                    .with_normal_map(normal)
                    .with_normal_scale(1.25),
                Transform::from_xy(instance.translation.x, instance.translation.y)
                    .with_scale(instance.scale.extend(1.0)),
                ChildOf(multi),
            ));
        }
    });
    runner.warm_up_again(3);
    let output = runner.step_frames(6, STEP).unwrap();
    let sprites = runner.readback_primary(&output).unwrap();
    for y in [-1.5, -1.0, -0.5, 0.5, 1.0, 1.5] {
        rgba_eq(at(&shadowed, -1.0, y), at(&sprites, -1.0, y), 1);
    }
    drop(output);
    runner.renderer_mut().check_errors().unwrap();
    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn multimesh_normals_match_sprites_when_both_f32_orientation_products_overflow() {
    let (mut app, packet) = fixture();
    let world = app.world_mut().unwrap();
    world.spawn((
        camera(packet, Color::BLACK)
            .try_with_projection(nara_render_data::CameraProjection::Orthographic {
                height: 6e20,
                zoom: 1.0,
                near: 0.1,
                far: 1000.0,
            })
            .unwrap(),
        Lighting2d {
            ambient: Color::rgb(0.04, 0.04, 0.04),
        },
    ));
    world.spawn((
        PointLight2d {
            radius: 7e19,
            intensity: 3.0,
            ..Default::default()
        },
        Transform::from_xy(1.2e19, -1.2e19),
    ));
    let parent_transform = Transform::default()
        .with_rotation_z(FRAC_PI_4)
        .with_scale(Vec2::new(4e20, 2e19).extend(1.0));
    let parent = world.spawn(parent_transform).id();
    let reflected = MultiMesh2dInstance {
        rotation: FRAC_PI_4,
        scale: Vec2::new(1.0, -1.0),
        ..Default::default()
    };
    let basis = nara_core::Affine2::from_scale_angle_translation(
        parent_transform.scale.truncate(),
        FRAC_PI_4,
        Vec2::ZERO,
    )
    .matrix2
        * nara_core::Affine2::from_scale_angle_translation(
            reflected.scale,
            reflected.rotation,
            Vec2::ZERO,
        )
        .matrix2;
    assert!((basis.x_axis.x * basis.y_axis.y).is_infinite());
    assert!((basis.x_axis.y * basis.y_axis.x).is_infinite());
    assert!(basis.as_dmat2().determinant() < 0.0);
    let normal = texture(world, &[[128, 255, 180, 255]]);
    let multi = world
        .spawn((
            MultiMesh2d {
                instances: MultiMesh2dInstances::new(vec![reflected]).unwrap(),
                normal_map: Some(normal.into()),
                ..Default::default()
            },
            ChildOf(parent),
        ))
        .id();
    let mut runner = start(app, packet);
    let output = runner.step(STEP).unwrap();
    let instanced = pixel(
        &runner.readback_primary(&output).unwrap(),
        WIDTH / 2,
        HEIGHT / 2,
    );
    drop(output);
    edit(&mut runner, |world| {
        world.despawn(multi);
        world.spawn((
            Sprite::from_color(Vec2::ONE, Color::WHITE).with_normal_map(normal),
            Transform::default()
                .with_rotation_z(reflected.rotation)
                .with_scale(reflected.scale.extend(1.0)),
            ChildOf(parent),
        ));
    });
    runner.warm_up_again(3);
    let output = runner.step(STEP).unwrap();
    let sprite = pixel(
        &runner.readback_primary(&output).unwrap(),
        WIDTH / 2,
        HEIGHT / 2,
    );
    assert!(
        sprite[0] > 90,
        "the mirrored bitangent faces the light: {sprite:?}"
    );
    rgba_eq(instanced, sprite, 1);
    drop(output);
    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn static_multimeshes_share_one_dynamic_uniform_binding() {
    let (mut app, packet) = fixture();
    let world = app.world_mut().unwrap();
    world.spawn(camera(packet, Color::BLACK));
    let instances = MultiMesh2dInstances::new(vec![MultiMesh2dInstance::default()]).unwrap();
    let position = |column, row| Vec2::new(column as f32 * 0.6 - 7.2, row as f32 * 0.5 - 5.0);
    for row in 0..21 {
        for column in 0..25 {
            let point = position(column, row);
            world.spawn((
                MultiMesh2d {
                    instances: instances.clone(),
                    size: Vec2::splat(0.25),
                    lit: false,
                    ..Default::default()
                },
                Transform::from_xy(point.x, point.y),
            ));
        }
    }
    let mut runner = start(app, packet);
    let first = runner.step(STEP).unwrap();
    assert_eq!(first.report.work.created_geometry_bind_group_calls, 1);
    drop(first);
    let steady = runner.step_frames(8, STEP).unwrap();
    assert_eq!(steady.report.work.created_geometry_bind_group_calls, 0);
    assert_eq!(steady.report.work.draw_data_uploaded_bytes, 0);
    assert_eq!(
        steady
            .report
            .world_instances(RenderFrameTarget::Image(packet)),
        525
    );
    let pixels = runner.readback_primary(&steady).unwrap();
    for (column, row) in [(0, 0), (12, 10), (24, 20)] {
        let point = position(column, row);
        assert_eq!(at(&pixels, point.x, point.y), [255; 4]);
    }
    drop(steady);
    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn stale_multimesh_revisions_reload_after_aging_out_with_cpu_undo_history() {
    let (mut app, packet) = fixture();
    let world = app.world_mut().unwrap();
    world.spawn(camera(packet, Color::BLACK));
    let revision = |color| {
        MultiMesh2dInstances::new(vec![MultiMesh2dInstance {
            color,
            ..Default::default()
        }])
        .unwrap()
    };
    let previous = revision(RED);
    let current = revision(GREEN);
    let mesh = world
        .spawn(MultiMesh2d {
            instances: previous.clone(),
            lit: false,
            ..Default::default()
        })
        .id();
    let mut runner = start(app, packet);
    let change = |runner: &mut OffscreenRunner, revision: &MultiMesh2dInstances| {
        edit(runner, |world| {
            world.get_mut::<MultiMesh2d>(mesh).unwrap().instances = revision.clone()
        });
    };
    drop(runner.step(STEP).unwrap());
    change(&mut runner, &current);
    drop(runner.step(STEP).unwrap());
    change(&mut runner, &previous);
    let recent = runner.step(STEP).unwrap();
    assert_eq!(recent.report.work.draw_data_uploaded_bytes, 0);
    drop(recent);
    change(&mut runner, &current);
    drop(runner.step_frames(24, STEP).unwrap());
    change(&mut runner, &previous);
    runner.warm_up_again(1);
    let restored = runner.step(STEP).unwrap();
    assert_eq!(restored.report.work.dirty_draw_slots, 1);
    assert_eq!(
        at(&runner.readback_primary(&restored).unwrap(), 0.0, 0.0),
        [255, 0, 0, 255]
    );
    drop(restored);
    let steady = runner.step(STEP).unwrap();
    assert_eq!(steady.report.work.draw_data_uploaded_bytes, 0);
    drop(steady);
    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn canvas_opacity_applies_once_and_preserves_premultiplied_alpha() {
    let (mut app, packet) = fixture();
    let world = app.world_mut().unwrap();
    let camera_id = world.spawn(camera(packet, Color::BLACK)).id();
    let group = world
        .spawn(CanvasGroup2d {
            opacity: 0.5,
            ..Default::default()
        })
        .id();
    child_sprite(world, group, Vec2::splat(5.0), RED, -1.0, 0);
    child_sprite(world, group, Vec2::splat(5.0), BLUE, 1.0, 1);
    let mut runner = start(app, packet);
    let output = runner.step_frames(8, STEP).unwrap();
    let pixels = runner.readback_primary(&output).unwrap();
    rgba_eq(at(&pixels, -2.5, 0.0), [srgb(0.5), 0, 0, 255], 1);
    rgba_eq(at(&pixels, 0.0, 0.0), [0, 0, srgb(0.5), 255], 1);
    assert_eq!(at(&pixels, 0.0, 0.0), at(&pixels, 2.5, 0.0));
    capture(&runner, &output, "single-opacity.png");
    drop(output);
    edit(&mut runner, |world| {
        world.get_mut::<Camera>(camera_id).unwrap().clear_color = Some(Color::TRANSPARENT)
    });
    let output = runner.step(STEP).unwrap();
    let pixels = runner.readback_primary(&output).unwrap();
    rgba_eq(at(&pixels, 0.0, 0.0), [0, 0, srgb(0.5), 128], 1);
    assert_eq!(at(&pixels, 0.0, 0.0), at(&pixels, 2.5, 0.0));
    drop(output);
    runner.renderer_mut().check_errors().unwrap();
    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn nested_canvas_tint_multiplies_partial_backdrops_and_reuses_pool() {
    let (mut app, packet) = fixture();
    let world = app.world_mut().unwrap();
    world.spawn((
        camera(packet, Color::rgb(0.2, 0.2, 0.2)),
        Lighting2d {
            ambient: Color::rgb(0.5, 0.5, 0.5),
        },
    ));
    let outer = world
        .spawn(CanvasGroup2d {
            opacity: 0.5,
            tint: Color::rgb(0.5, 1.0, 1.0),
            ..Default::default()
        })
        .id();
    let background = child_sprite(
        world,
        outer,
        Vec2::splat(6.0),
        Color::rgba(0.8, 0.5, 0.4, 0.5),
        0.0,
        0,
    );
    world.entity_mut(background).insert(Unlit2d);
    let inner = world
        .spawn((
            CanvasGroup2d {
                opacity: 0.5,
                tint: Color::rgb(0.5, 1.0, 1.0),
                blend_mode: CanvasBlendMode2d::Multiply,
                ..Default::default()
            },
            ChildOf(outer),
        ))
        .id();
    child_sprite(
        world,
        inner,
        Vec2::splat(2.0),
        Color::rgb(2.0, 0.8, 0.4),
        0.0,
        1,
    );
    let additive = world
        .spawn((
            CanvasGroup2d {
                opacity: 0.5,
                blend_mode: CanvasBlendMode2d::Additive,
                ..Default::default()
            },
            Transform::from_xy(5.0, 0.0),
        ))
        .id();
    let sprite = child_sprite(
        world,
        additive,
        Vec2::splat(2.0),
        Color::rgb(0.0, 0.4, 0.0),
        0.0,
        2,
    );
    world.entity_mut(sprite).insert(Unlit2d);
    let mut runner = start(app, packet);
    let output = runner.step_frames(5, STEP).unwrap();
    let pixels = runner.readback_primary(&output).unwrap();
    rgba_eq(
        at(&pixels, 0.0, 0.0),
        [srgb(0.23125), srgb(0.2625), srgb(0.21), 255],
        1,
    );
    rgba_eq(
        at(&pixels, 2.0, 0.0),
        [srgb(0.25), srgb(0.275), srgb(0.25), 255],
        1,
    );
    rgba_eq(
        at(&pixels, 5.0, 0.0),
        [srgb(0.2), srgb(0.4), srgb(0.2), 255],
        1,
    );
    capture(&runner, &output, "nested-blend.png");
    let before = runner.renderer().texture_cache_stats();
    drop(output);
    let output = runner.step_frames(10, STEP).unwrap();
    assert_eq!(runner.readback_primary(&output).unwrap(), pixels);
    let after = runner.renderer().texture_cache_stats();
    assert_eq!(after.created, before.created);
    assert!(after.reused > before.reused);
    drop(output);
    runner.renderer_mut().check_errors().unwrap();
    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn clip_masks_preserve_order_and_intersect_scissor_rounded_and_inverted_masks() {
    let (mut app, packet) = fixture();
    let world = app.world_mut().unwrap();
    world.spawn(camera(packet, Color::BLACK));
    let scissor = world
        .spawn(ClipMask2d {
            size: Vec2::new(13.0, 7.0),
            ..Default::default()
        })
        .id();
    let rounded = world
        .spawn((
            ClipMask2d {
                size: Vec2::splat(4.0),
                corner_radius: 1.2,
                inverted: false,
            },
            Transform::from_xy(-3.0, 0.0),
            ChildOf(scissor),
        ))
        .id();
    let red = child_sprite(world, rounded, Vec2::splat(8.0), RED, 0.0, 0);
    let rotated = world
        .spawn((
            ClipMask2d {
                size: Vec2::new(5.0, 2.0),
                ..Default::default()
            },
            Transform::from_xy(3.0, 0.0).with_rotation_z(FRAC_PI_4),
            ChildOf(scissor),
        ))
        .id();
    let cutout = world
        .spawn((
            ClipMask2d {
                size: Vec2::splat(1.0),
                corner_radius: 0.2,
                inverted: true,
            },
            ChildOf(rotated),
        ))
        .id();
    let green = child_sprite(world, cutout, Vec2::splat(8.0), GREEN, 0.0, 0);
    world.spawn((
        Sprite::from_color(Vec2::splat(1.0), BLUE).with_layer(1),
        Transform::from_xy(-3.0, 0.0),
    ));
    child_sprite(world, rounded, Vec2::splat(0.6), GREEN, 0.0, 2);
    // A visible descendant of the aligned mask reaches beyond its scissor.
    let blue = child_sprite(world, scissor, Vec2::new(3.0, 10.0), BLUE, 0.0, 0);
    for entity in [red, green, blue] {
        world.entity_mut(entity).insert(Pickable2d);
    }
    let mut runner = start(app, packet);
    let output = runner.step_frames(8, STEP).unwrap();
    let pixels = runner.readback_primary(&output).unwrap();
    assert_eq!(at(&pixels, -3.0, 0.0), [0, 255, 0, 255]);
    assert_eq!(at(&pixels, -2.6, 0.0), [0, 0, 255, 255]);
    assert_eq!(at(&pixels, -4.0, 0.0), [255, 0, 0, 255]);
    assert_eq!(at(&pixels, -4.85, 1.85), [0, 0, 0, 255]);
    assert_eq!(at(&pixels, 4.0, 1.0), [0, 255, 0, 255]);
    assert_eq!(at(&pixels, 4.0, -1.0), [0, 0, 0, 255]);
    assert_eq!(at(&pixels, 3.0, 0.0), [0, 0, 0, 255]);
    assert_eq!(at(&pixels, 0.0, 3.0), [0, 0, 255, 255]);
    assert_eq!(at(&pixels, 0.0, 4.0), [0, 0, 0, 255]);
    for (x, y, expected) in [
        (-4.0, 0.0, Some(red)),
        (-4.85, 1.85, None),
        (4.0, 1.0, Some(green)),
        (4.0, -1.0, None),
        (3.0, 0.0, None),
        (0.0, 3.0, Some(blue)),
        (0.0, 4.0, None),
    ] {
        assert_eq!(
            pick(&runner, &output, packet, raster_position(x, y)),
            expected,
            "({x}, {y})"
        );
    }
    capture(&runner, &output, "clip-masks.png");
    drop(output);
    runner.renderer_mut().check_errors().unwrap();
    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn canvas_composite_order_remains_stable_through_culling_and_picking() {
    let (mut app, packet) = fixture();
    let world = app.world_mut().unwrap();
    let camera = world.spawn(camera(packet, Color::BLACK)).id();
    let group = world.spawn(CanvasGroup2d::default()).id();
    let edge = child_sprite(world, group, Vec2::ONE, GREEN, -7.5, 0);
    let inner = world.spawn((CanvasGroup2d::default(), ChildOf(group))).id();
    let center = child_sprite(world, inner, Vec2::splat(4.0), BLUE, 0.0, 2);
    world.entity_mut(center).insert(Pickable2d);
    let outside = world
        .spawn((
            Sprite::from_color(Vec2::splat(4.0), RED).with_layer(1),
            Pickable2d,
        ))
        .id();
    let mut runner = start(app, packet);
    let visible = runner.step_frames(4, STEP).unwrap();
    let pixels = runner.readback_primary(&visible).unwrap();
    assert_eq!(at(&pixels, -7.5, 0.0), [0, 255, 0, 255]);
    assert_eq!(at(&pixels, 0.0, 0.0), [255, 0, 0, 255]);
    assert_eq!(
        pick(&runner, &visible, packet, raster_position(0.0, 0.0)),
        Some(outside)
    );
    capture(&runner, &visible, "composite-order.png");
    drop(visible);

    edit(&mut runner, |world| {
        world.get_mut::<Transform>(camera).unwrap().translation.x = 1.5;
    });
    let culled = runner.step(STEP).unwrap();
    assert_eq!(
        culled
            .report
            .world_instances(RenderFrameTarget::Image(packet)),
        2
    );
    assert_eq!(
        at(&runner.readback_primary(&culled).unwrap(), -1.5, 0.0),
        [255, 0, 0, 255]
    );
    assert_eq!(
        pick(&runner, &culled, packet, raster_position(-1.5, 0.0)),
        Some(outside)
    );
    drop(culled);

    edit(&mut runner, |world| {
        world.despawn(outside);
        world.despawn(edge);
        world.get_mut::<CanvasGroup2d>(group).unwrap().opacity = 0.0;
    });
    let hidden = runner.step(STEP).unwrap();
    assert_eq!(
        at(&runner.readback_primary(&hidden).unwrap(), -1.5, 0.0),
        [0, 0, 0, 255]
    );
    assert_eq!(
        pick(&runner, &hidden, packet, raster_position(-1.5, 0.0)),
        None
    );
    drop(hidden);
    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn a_disabled_only_canvas_effect_keeps_its_subtree_hidden() {
    let (mut app, packet) = fixture();
    let world = app.world_mut().unwrap();
    world.spawn(camera(packet, Color::BLACK));
    let parent = world.spawn(CanvasGroup2d::default()).id();
    let child = child_sprite(world, parent, Vec2::ONE, RED, 0.0, 0);
    world.entity_mut(child).insert(Pickable2d);
    let mut runner = start(app, packet);
    let visible = runner.step(STEP).unwrap();
    assert_eq!(
        pick(&runner, &visible, packet, raster_position(0.0, 0.0)),
        Some(child)
    );
    drop(visible);
    edit(&mut runner, |world| {
        world.entity_mut(parent).insert(Disabled);
    });
    for clip_mask in [false, true] {
        if clip_mask {
            edit(&mut runner, |world| {
                world
                    .entity_mut(parent)
                    .remove::<CanvasGroup2d>()
                    .insert(ClipMask2d::default());
            });
        }
        let hidden = runner.step(STEP).unwrap();
        assert_eq!(
            at(&runner.readback_primary(&hidden).unwrap(), 0.0, 0.0),
            [0, 0, 0, 255]
        );
        assert_eq!(
            pick(&runner, &hidden, packet, raster_position(0.0, 0.0)),
            None
        );
    }
    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn hidden_multimeshes_upload_only_when_the_group_becomes_visible() {
    let (mut app, packet) = fixture();
    let world = app.world_mut().unwrap();
    world.spawn(camera(packet, Color::BLACK));
    let group = world
        .spawn(CanvasGroup2d {
            opacity: 0.0,
            ..Default::default()
        })
        .id();
    world.spawn((
        MultiMesh2d {
            instances: MultiMesh2dInstances::new(vec![MultiMesh2dInstance::default(); 1024])
                .unwrap(),
            lit: false,
            ..Default::default()
        },
        ChildOf(group),
    ));
    let mut runner = start(app, packet);
    let hidden = runner.step(STEP).unwrap();
    assert_eq!(
        hidden
            .report
            .world_instances(RenderFrameTarget::Image(packet)),
        0
    );
    assert_eq!(hidden.report.work.draw_data_uploaded_bytes, 0);
    assert_eq!(hidden.report.work.issued_buffer_write_calls, 0);
    drop(hidden);
    edit(&mut runner, |world| {
        world.get_mut::<CanvasGroup2d>(group).unwrap().opacity = 1.0;
    });
    let visible = runner.step(STEP).unwrap();
    assert_eq!(
        visible
            .report
            .world_instances(RenderFrameTarget::Image(packet)),
        1024
    );
    assert_eq!(visible.report.work.dirty_draw_slots, 1024);
    assert_eq!(
        at(&runner.readback_primary(&visible).unwrap(), 0.0, 0.0),
        [255; 4]
    );
    drop(visible);
    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn split_screen_keeps_canvas_masks_and_parallax_instancing_local_to_each_view() {
    let (mut app, packet) = fixture();
    let world = app.world_mut().unwrap();
    for (index, x, color) in [(0u8, -5.0, GREEN), (1, 5.0, BLUE)] {
        let layers = RenderLayers::layer(index);
        world.spawn((
            Camera {
                projection: nara_render_data::CameraProjection::Orthographic {
                    height: VIEW_HEIGHT,
                    zoom: 1.5,
                    near: 0.1,
                    far: 1000.0,
                },
                render_layers: layers,
                ..camera(packet, Color::BLACK)
            }
            .with_order(i32::from(index))
            .with_viewport_clear(true)
            .with_normalized_viewport(
                NormalizedViewport::horizontal_split(u32::from(index), 2).unwrap(),
            ),
            Transform::from_xy(x, 0.0).with_rotation_z(FRAC_PI_4),
        ));
        let group = world
            .spawn((
                CanvasGroup2d {
                    opacity: 0.5,
                    clip_rect: Some(Vec2::new(2.5, 3.5)),
                    ..Default::default()
                },
                ClipMask2d {
                    size: Vec2::splat(3.0),
                    corner_radius: 0.8,
                    inverted: false,
                },
                ParallaxLayer2d {
                    factor: Vec2::ONE,
                    offset: Vec2::ZERO,
                },
                layers,
            ))
            .id();
        world.spawn((
            MultiMesh2d {
                instances: MultiMesh2dInstances::new(vec![MultiMesh2dInstance {
                    color,
                    ..Default::default()
                }])
                .unwrap(),
                size: Vec2::splat(8.0),
                ..Default::default()
            },
            ChildOf(group),
            layers,
        ));
        world.spawn((
            Sprite::from_color(Vec2::splat(8.0), RED).with_layer(5),
            ChildOf(group),
            layers,
            Visibility::Hidden,
        ));
        // Matching draw layers alone cannot bypass an explicitly excluded ancestor group.
        world.spawn((
            Sprite::from_color(Vec2::splat(8.0), RED).with_layer(5),
            ChildOf(group),
            RenderLayers::layer(1 - index),
        ));
    }
    let mut runner = start(app, packet);
    let output = runner.step_frames(8, STEP).unwrap();
    assert_eq!(
        output.report.view_count(RenderFrameTarget::Image(packet)),
        2
    );
    assert_eq!(
        output
            .report
            .world_instances(RenderFrameTarget::Image(packet)),
        2
    );
    let pixels = runner.readback_primary(&output).unwrap();
    rgba_eq(pixel(&pixels, 64, 96), [0, srgb(0.5), 0, 255], 1);
    rgba_eq(pixel(&pixels, 192, 96), [0, 0, srgb(0.5), 255], 1);
    assert_eq!(pixel(&pixels, 88, 120), [0, 0, 0, 255]);
    assert_eq!(pixel(&pixels, 216, 120), [0, 0, 0, 255]);
    rgba_eq(pixel(&pixels, 88, 72), [0, srgb(0.5), 0, 255], 1);
    rgba_eq(pixel(&pixels, 216, 72), [0, 0, srgb(0.5), 255], 1);
    for x in [0, 10, 117, 127, 128, 139, 245, 255] {
        assert_eq!(
            pixel(&pixels, x, 96),
            [0, 0, 0, 255],
            "split isolation at {x}"
        );
    }
    capture(&runner, &output, "split-screen.png");
    drop(output);
    runner.renderer_mut().check_errors().unwrap();
    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn throughput_multi_mesh_50k_tint_and_transform() {
    let (mut app, packet) = fixture();
    let world = app.world_mut().unwrap();
    world.spawn(camera(packet, Color::BLACK));
    let mut instances: Vec<_> = (0..50_000)
        .map(|i| MultiMesh2dInstance {
            translation: Vec2::new((i % 250) as f32 - 125.0, (i / 250) as f32 - 100.0),
            ..Default::default()
        })
        .collect();
    let entity = world
        .spawn(MultiMesh2d {
            instances: MultiMesh2dInstances::new(instances.clone()).unwrap(),
            alpha_mode: AlphaMode::Opaque,
            lit: false,
            ..Default::default()
        })
        .id();
    let mut runner = start(app, packet);
    let steady = runner.step_frames(8, STEP).unwrap();
    let writes = steady.report.work.issued_buffer_write_calls;
    drop(steady);
    for (tint, stride) in [(true, 16), (false, 24)] {
        let mut samples = [Duration::ZERO; 31];
        for (i, sample) in samples.iter_mut().enumerate() {
            for item in &mut instances {
                if tint {
                    item.color = if i % 2 == 0 { RED } else { GREEN };
                } else {
                    item.rotation = (i + 1) as f32 * 0.01;
                }
            }
            let start = std::time::Instant::now();
            edit(&mut runner, |world| {
                world
                    .get_mut::<MultiMesh2d>(entity)
                    .unwrap()
                    .instances
                    .set_range(0, &instances)
                    .unwrap();
            });
            let frame = runner.step(STEP).unwrap();
            *sample = start.elapsed();
            let work = &frame.report.work;
            assert_eq!(work.dirty_draw_slots, 50_000);
            assert_eq!(work.draw_data_uploaded_bytes, 50_000 * stride);
            assert_eq!(work.issued_buffer_write_calls, writes + 1);
        }
        samples.sort_unstable();
        eprintln!(
            "50k tint={tint} bytes={} edit + step median {:?}",
            50_000 * stride,
            samples[15]
        );
    }
    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn multi_mesh_sparse_three_plane_edits_share_sixteen_writes() {
    let (mut app, packet) = fixture();
    let world = app.world_mut().unwrap();
    world.spawn(camera(packet, Color::BLACK));
    let mut items = vec![
        MultiMesh2dInstance {
            translation: Vec2::splat(100.),
            ..Default::default()
        };
        512
    ];
    for i in 0..16 {
        items[i * 32].translation = Vec2::new(i as f32 - 7.5, 1.);
        items[i * 32].color = GREEN;
        items[i * 32 + 1].translation = Vec2::new(i as f32 - 7.5, 0.);
        items[i * 32 + 1].color = BLUE;
    }
    let entity = world
        .spawn(MultiMesh2d {
            instances: MultiMesh2dInstances::new(items.clone()).unwrap(),
            alpha_mode: AlphaMode::Opaque,
            lit: false,
            ..MultiMesh2d::default().rect(Vec2::splat(0.5))
        })
        .id();
    let mut runner = start(app, packet);
    let steady = runner.step_frames(5, STEP).unwrap();
    let writes = steady.report.work.issued_buffer_write_calls;
    let before = runner.readback_primary(&steady).unwrap();
    drop(steady);
    edit(&mut runner, |world| {
        let mut mesh = world.get_mut::<MultiMesh2d>(entity).unwrap();
        for index in (0..512).step_by(32) {
            items[index].translation.y = -1.;
            items[index].color = RED;
            items[index].custom_data.x += 1.;
            mesh.instances
                .set_range(index, &items[index..=index])
                .unwrap();
        }
    });
    let edited = runner.step(STEP).unwrap();
    let work = &edited.report.work;
    assert_eq!(work.dirty_draw_slots, 16);
    assert_eq!(work.issued_buffer_write_calls - writes, 16);
    // All 15 tint and transform gaps, then only two of the larger attribute gaps.
    assert_eq!(
        work.draw_data_uploaded_bytes,
        16 * 72 + 31 * (15 * 40 + 2 * 32)
    );
    let pixels = runner.readback_primary(&edited).unwrap();
    capture(&runner, &edited, "sparse-three-plane.png");
    for i in 0..16 {
        let x = i as f32 - 7.5;
        assert_eq!(at(&before, x, 1.), [0, 255, 0, 255]);
        assert_eq!(at(&pixels, x, 1.), [0, 0, 0, 255]);
        assert_eq!(at(&pixels, x, 0.), [0, 0, 255, 255]);
        assert_eq!(at(&pixels, x, -1.), [255, 0, 0, 255]);
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn multi_mesh_shrinks_and_reuploads_only_on_low_frame_64() {
    let (mut app, packet) = fixture();
    let world = app.world_mut().unwrap();
    world.spawn(camera(packet, Color::BLACK));
    let mut items = vec![
        MultiMesh2dInstance {
            translation: Vec2::splat(100.),
            ..Default::default()
        };
        50_000
    ];
    items[31].translation = Vec2::ZERO;
    items[31].color = GREEN;
    let entity = world
        .spawn(MultiMesh2d {
            instances: MultiMesh2dInstances::new(items.clone()).unwrap(),
            alpha_mode: AlphaMode::Opaque,
            lit: false,
            ..Default::default()
        })
        .id();
    let mut runner = start(app, packet);
    runner.step_frames(5, STEP).unwrap();
    items.truncate(32);
    edit(&mut runner, |world| {
        world.get_mut::<MultiMesh2d>(entity).unwrap().instances =
            MultiMesh2dInstances::new(items).unwrap();
    });
    for frame in 1..=65 {
        if frame == 64 {
            runner.warm_up_again(1);
        }
        let output = runner.step(STEP).unwrap();
        let work = &output.report.work;
        assert_eq!(
            work.created_buffer_calls,
            if frame == 64 { 1 } else { 0 },
            "frame {frame}"
        );
        assert_eq!(
            work.draw_data_uploaded_bytes,
            if matches!(frame, 1 | 64) { 32 * 72 } else { 0 },
            "frame {frame}"
        );
        if frame >= 64 {
            assert_eq!(
                at(&runner.readback_primary(&output).unwrap(), 0., 0.),
                [0, 255, 0, 255]
            );
        }
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn downlevel_keeps_analytical_lights_and_shadows_without_gpu_particles() {
    let (mut app, packet) = fixture();
    let world = app.world_mut().unwrap();
    world.spawn((
        camera(packet, Color::BLACK),
        Lighting2d {
            ambient: Color::BLACK,
        },
    ));
    world.spawn(Sprite::from_color(Vec2::splat(6.0), GREEN));
    world.spawn((
        PointLight2d {
            radius: 10.0,
            ..Default::default()
        },
        LightShadow2d::default(),
        Transform::from_xy(-3.0, 0.0),
    ));
    world.spawn(LightOccluder2d {
        half_extents: Vec2::ONE,
    });
    world.spawn((
        nara_render_2d::GpuParticleEmitter2d {
            initial_burst: 32,
            ..Default::default()
        },
        Transform::from_xy(5.0, 0.0),
    ));
    let mut runner = start_tier(app, packet, Some(GpuFeatureTier::DownlevelNoCompute));
    let frame = runner.step_frames(7, STEP).unwrap();
    capture(&runner, &frame, "downlevel.png");
    let pixels = runner.readback_primary(&frame).unwrap();
    let half_pixel = 0.5 * VIEW_HEIGHT / HEIGHT as f32;
    let distance = Vec2::new(1.0 + half_pixel, -half_pixel).length();
    let green = srgb((1.0 - distance / 10.0).powi(2));
    rgba_eq(at(&pixels, -2., 0.), [0, green, 0, 255], 1);
    rgba_eq(at(&pixels, 2., 0.), [0, 0, 0, 255], 1);
    rgba_eq(at(&pixels, 5., 0.), [0, 0, 0, 255], 1);
    runner.renderer_mut().check_errors().unwrap();
    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn sprite_mask_alpha_inversion_and_unmasked_runs_on_both_tiers() {
    for tier in [None, Some(GpuFeatureTier::DownlevelNoCompute)] {
        let (mut app, packet) = fixture();
        let world = app.world_mut().unwrap();
        world.spawn(camera(packet, Color::BLACK));
        let alpha = texture(world, &[[255, 255, 255, 204], [255, 255, 255, 153]]);
        world.spawn((
            Sprite::from_image(alpha, Vec2::new(8., 10.))
                .with_alpha_mode(AlphaMode::Mask { cutoff: 0.9 }),
            SpriteMask2d {
                channel: 255,
                alpha_threshold: 0.75,
                ..Default::default()
            },
        ));
        // A second, overlapping channel cannot erase the first one.
        world.spawn((
            Sprite::from_color(Vec2::splat(6.), BLUE),
            SpriteMask2d::default(),
        ));
        world.spawn((
            Sprite::from_color(Vec2::new(14., 0.5), Color::WHITE),
            Transform::from_xy(0., 1.5),
            SpriteMaskReceiver2d::default(),
        ));
        for (y, color, mode) in [
            (3., RED, SpriteMaskMode::KeepInside),
            (0., GREEN, SpriteMaskMode::KeepOutside),
        ] {
            world.spawn((
                Sprite::from_color(Vec2::new(14., 2.), color),
                Transform::from_xy(0., y),
                SpriteMaskReceiver2d { channel: 255, mode },
            ));
        }
        world.spawn((
            Sprite::from_color(Vec2::new(14., 2.), BLUE),
            Transform::from_xy(0., -3.),
        ));
        let mut runner = start_tier(app, packet, tier);
        let frame = runner.step_frames(7, STEP).unwrap();
        capture(
            &runner,
            &frame,
            if tier.is_some() {
                "sprite-mask-downlevel.png"
            } else {
                "sprite-mask.png"
            },
        );
        let pixels = runner.readback_primary(&frame).unwrap();
        rgba_eq(at(&pixels, 2., 1.5), [255; 4], 1);
        rgba_eq(at(&pixels, 4., 1.5), [0, 0, 0, 255], 1);
        for x in [-6., -2., 2., 6.] {
            let inside = x == -2.;
            rgba_eq(
                at(&pixels, x, 3.),
                [if inside { 255 } else { 0 }, 0, 0, 255],
                1,
            );
            rgba_eq(
                at(&pixels, x, 0.),
                [0, if inside { 0 } else { 255 }, 0, 255],
                1,
            );
            rgba_eq(at(&pixels, x, -3.), [0, 0, 255, 255], 1);
        }
        runner.renderer_mut().check_errors().unwrap();
        runner.finish().unwrap();
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn back_buffer_snapshot_freezes_color_and_refreshes_at_next_sort_key() {
    for tier in [None, Some(GpuFeatureTier::DownlevelNoCompute)] {
        let (mut app, packet) = fixture();
        let world = app.world_mut().unwrap();
        world.spawn(camera(packet, Color::BLACK));
        for (x, color) in [(-4., RED), (4., GREEN)] {
            world.spawn((
                Sprite::from_color(Vec2::new(8., 12.), color),
                Transform::from_xy(x, 0.),
            ));
        }
        world.spawn(BackBufferCopy2d::default());
        world.spawn(Sprite::from_color(Vec2::new(16., 12.), BLUE).with_sort_key(1));
        world.spawn((
            Sprite::from_color(Vec2::new(16., 4.), Color::WHITE)
                .with_sort_key(2)
                .with_flip_x(true),
            BackBufferSprite2d,
            Transform::from_xy(0., 4.),
        ));
        world.spawn(BackBufferCopy2d {
            sort_key: 2,
            ..Default::default()
        });
        world.spawn((
            Sprite::from_color(Vec2::new(16., 4.), Color::WHITE).with_sort_key(3),
            BackBufferSprite2d,
            Transform::from_xy(0., -4.),
        ));
        let mut runner = start_tier(app, packet, tier);
        let frame = runner.step_frames(7, STEP).unwrap();
        capture(
            &runner,
            &frame,
            if tier.is_some() {
                "back-buffer-downlevel.png"
            } else {
                "back-buffer.png"
            },
        );
        let pixels = runner.readback_primary(&frame).unwrap();
        rgba_eq(at(&pixels, -4., 4.), [0, 255, 0, 255], 1);
        rgba_eq(at(&pixels, 4., 4.), [255, 0, 0, 255], 1);
        rgba_eq(at(&pixels, -4., 0.), [0, 0, 255, 255], 1);
        rgba_eq(at(&pixels, 4., -4.), [0, 0, 255, 255], 1);
        rgba_eq(at(&pixels, -4., -2.4), [0, 255, 0, 255], 1);
        runner.renderer_mut().check_errors().unwrap();
        runner.finish().unwrap();
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn back_buffer_replaces_self_and_missing_images_only_after_copy() {
    use nara_render_core::{RenderFramePacketError, gpu::WgpuRenderError};
    use nara_render_host::OffscreenRunnerError;
    let (mut app, packet) = fixture();
    let world = app.world_mut().unwrap();
    world.spawn(camera(packet, RED));
    world.spawn(BackBufferCopy2d::default());
    world.spawn(Sprite::from_color(Vec2::splat(20.), BLUE).with_sort_key(1));
    let mut add = |texture, x| {
        world
            .spawn((
                Sprite::from_image(texture, Vec2::splat(4.)).with_sort_key(2),
                BackBufferSprite2d,
                Transform::from_xy(x, 0.),
            ))
            .id()
    };
    let own = add(packet.image(), -3.);
    add(RenderImage2d::allocate_handle().unwrap(), 3.);
    let mut runner = start(app, packet);
    let output = runner.step_frames(6, STEP).unwrap();
    let pixels = runner.readback_primary(&output).unwrap();
    for x in [-3., 3.] {
        rgba_eq(at(&pixels, x, 0.), [255, 0, 0, 255], 1);
    }
    rgba_eq(at(&pixels, 0., 0.), [0, 0, 255, 255], 1);
    drop(output);
    edit(&mut runner, |world| {
        world
            .entity_mut(own)
            .insert(Sprite::from_image(packet.image(), Vec2::splat(4.)).with_sort_key(-1));
    });
    assert!(matches!(
        runner.step(STEP),
        Err(OffscreenRunnerError::Gpu(WgpuRenderError::Frame(
            RenderFramePacketError::TargetCycle { .. }
        )))
    ));
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn sprite_mask_writer_does_not_hide_or_stencil_a_tilemap_on_the_same_entity() {
    use nara_render_2d::prelude::{
        TileAtlasLayout, TileCell, TileCoord, TileIndex, TileSet, Tilemap,
    };
    let (mut app, packet) = fixture();
    let world = app.world_mut().unwrap();
    world.spawn(camera(packet, Color::BLACK));
    let image = texture(world, &[[0, 255, 0, 255]]);
    let set = TileSet::from_image(image, TileAtlasLayout::grid(Vec2::ONE, 1, 1));
    let mut map = Tilemap::new(Vec2::splat(4.)).with_tileset(add_asset(world, set).unwrap());
    map.set_cell(TileCoord::new(0, 0), TileCell::new(TileIndex(0)));
    world.spawn((
        map,
        Sprite::from_color(Vec2::splat(2.), RED),
        SpriteMask2d::default(),
        Transform::from_xy(-2., -2.),
    ));
    world.spawn((
        Sprite::from_color(Vec2::splat(12.), BLUE).with_sort_key(1),
        SpriteMaskReceiver2d::default(),
    ));
    let mut runner = start(app, packet);
    let frame = runner.step_frames(5, STEP).unwrap();
    let pixels = runner.readback_primary(&frame).unwrap();
    rgba_eq(at(&pixels, 0., 0.), [0, 255, 0, 255], 1);
    rgba_eq(at(&pixels, -2., -2.), [0, 0, 255, 255], 1);
    rgba_eq(at(&pixels, -4., -4.), [0, 0, 0, 255], 1);
    runner.renderer_mut().check_errors().unwrap();
    runner.finish().unwrap();
}

fn stock_sprite_app() -> (App, RenderImagePacket) {
    let (mut app, image) = fixture();
    app.add_plugins(nara_post_process::PostProcessPlugin)
        .unwrap();
    #[cfg(feature = "debug-draw")]
    app.add_plugins(nara_render_core::DebugDrawPlugin).unwrap();
    (app, image.with_post_process_mode(PostProcessMode::Inherit))
}

#[test]
fn stock_sprite_registry_supports_pipelined_execution() {
    let (app, _) = stock_sprite_app();
    assert!(
        app.world()
            .non_send::<nara_render_core::gpu::RenderPassRegistry>()
            .supports_pipelined_execution()
    );
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn split_screen_pipelined_2d_keeps_each_cameras_grading_and_overlay() {
    use nara_render_core::{
        ViewPipelineId,
        gpu::{
            ColorGradingSettings, FeaturePipeline, FxaaSettings, GeometryFeatureSpec,
            RenderPassRegistry, RenderPhase,
        },
    };
    use nara_render_host::{
        RenderThreadingMode::{Pipelined, SingleThreaded},
        RenderThreadingStatus,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let (mut app, packet) = stock_sprite_app();
    let world = app.world_mut().unwrap();
    let secondary =
        RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), packet.extent()).unwrap();
    world
        .resource_mut::<nara_render_core::RenderImageTargets>()
        .insert(secondary);
    for (index, exposure) in [(0, -1.5), (1, 1.5)] {
        world.spawn((
            camera(packet, Color::BLACK)
                .with_order(index as i32)
                .with_viewport_clear(true)
                .with_normalized_viewport(NormalizedViewport::horizontal_split(index, 2).unwrap()),
            ColorGradingSettings {
                exposure,
                ..Default::default()
            },
            FxaaSettings::default(),
        ));
    }
    let pipeline = ViewPipelineId::new("test.secondary");
    let mut features = FeaturePipeline::default();
    let draws = Arc::new(AtomicUsize::new(0));
    let count = draws.clone();
    features
        .geometry(
            GeometryFeatureSpec::new("test.draw", RenderPhase::Opaque),
            move |ctx, _| {
                if count.fetch_add(1, Ordering::Relaxed) != 0 {
                    assert_eq!(std::thread::current().name(), Some("nara-render-thread"));
                }
                ctx.clear(BLUE);
                Ok(())
            },
        )
        .unwrap();
    world
        .non_send_mut::<RenderPassRegistry>()
        .register_view_pass(pipeline, features)
        .unwrap();
    world.spawn((
        camera(secondary, Color::BLACK),
        pipeline,
        ColorGradingSettings {
            exposure: -0.5,
            ..Default::default()
        },
    ));
    world.spawn(Sprite::from_color(
        Vec2::splat(5.),
        Color::rgb(0.35, 0.12, 0.08),
    ));
    #[cfg(feature = "debug-draw")]
    world.resource_mut::<nara_render_core::DebugDraw2d>().line(
        Vec2::new(-2., -1.),
        Vec2::new(2., -1.),
        GREEN,
    );
    let mut runner = start(app, packet);
    assert!(runner.renderer().passes().supports_pipelined_execution());
    runner.set_threading_mode(SingleThreaded).unwrap();
    let reference = runner.step(STEP).unwrap();
    let read = |runner: &OffscreenRunner, output: &RenderFrameOutput| {
        [packet, secondary].map(|image| runner.readback_target(output, image.image()).unwrap())
    };
    let expected = read(&runner, &reference);
    drop(reference);
    let left = pixel(&expected[0], WIDTH / 4, HEIGHT / 2);
    let right = pixel(&expected[0], WIDTH * 3 / 4, HEIGHT / 2);
    assert!(right[0] > left[0].saturating_add(30), "{left:?} {right:?}");
    #[cfg(feature = "debug-draw")]
    for pixels in &expected {
        let (rgba, _) = pixels.as_chunks::<4>();
        assert!(rgba.iter().any(|p| p[1] > 220 && p[0] < 20));
    }
    runner.set_threading_mode(Pipelined).unwrap();
    let status = RenderThreadingStatus {
        requested: Pipelined,
        effective: Pipelined,
        pipelined_depth: 1,
        ..Default::default()
    };
    for tick in 0..16 {
        let prior = runner.step_pipelined(STEP).unwrap();
        assert_eq!(runner.threading_status(), status);
        assert_eq!(runner.in_flight_depth(), 1);
        assert_eq!(prior.is_some(), tick != 0);
        if let Some(output) = prior {
            assert_eq!(output.report.threading_status, status);
        }
    }
    let output = runner.flush_and_sync().unwrap().unwrap();
    assert_eq!(output.report.threading_status, status);
    assert_ne!(
        runner.worker_thread_id().unwrap(),
        std::thread::current().id()
    );
    capture(&runner, &output, "pipelined-2d.png");
    for (a, b) in read(&runner, &output).iter().zip(expected) {
        assert_eq!(a.len(), b.len());
        assert!(a.iter().zip(b).all(|(a, b)| a.abs_diff(b) <= 1));
    }
    // Release both image leases before testing shutdown with a frame in flight.
    drop(output);
    runner.step_pipelined(STEP).unwrap();
    runner.finish().unwrap();
    assert_eq!(draws.load(Ordering::Relaxed), 18);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn text_and_packed_bmfont_pages_render_exact_coverage_in_all_lanes() {
    use nara_asset::image::SamplerDescriptor;
    use nara_render_data::{
        FontAtlas2d, GlyphChannelMask as Mask, GlyphMetrics2d, GlyphRasterLane::*, Text2d,
    };
    let (mut app, packet) = fixture();
    let world = app.world_mut().unwrap();
    world.spawn(
        camera(packet, Color::BLACK)
            .try_with_projection(nara_render_data::CameraProjection::Orthographic {
                height: HEIGHT as f32,
                zoom: 1.,
                near: 0.1,
                far: 1000.,
            })
            .unwrap(),
    );
    // R/G on page zero, B/A on page one. All four share identical UVs.
    let rows = [
        [30, 17, 17, 30, 20, 18, 17],
        [14, 17, 16, 23, 17, 17, 14],
        [30, 17, 17, 30, 17, 17, 30],
        [14, 17, 17, 31, 17, 17, 17],
    ];
    let ink = |glyph: usize, x: u32, y: u32| rows[glyph][y as usize] & (16 >> x) != 0;
    let pages = [0, 1].map(|page| {
        let mut pixels = Vec::new();
        for y in 0..7 {
            for x in 0..5 {
                for g in 0..4 {
                    pixels.push(if g / 2 == page && ink(g, x, y) {
                        255
                    } else {
                        0
                    });
                }
            }
        }
        add_asset(
            world,
            ImageAsset::new(
                ImageExtent::new(5, 7),
                ImageFormat::Rgba8,
                ImageColorSpace::Srgb,
                pixels,
            )
            .unwrap(),
        )
        .unwrap()
    });
    let mut font = FontAtlas2d::new(pages[0], 8., 8., 7.);
    font.pages = pages.to_vec();
    for (i, (ch, mask)) in "RGBA"
        .chars()
        .zip([Mask::RED, Mask::GREEN, Mask::BLUE, Mask::ALPHA])
        .enumerate()
    {
        font.glyphs.insert(
            ch,
            GlyphMetrics2d {
                page: (i / 2) as u8,
                channel_mask: mask,
                region: TextureRegion::new(Vec2::ZERO, Vec2::ONE),
                size: Vec2::new(5., 7.),
                advance: 7.,
                bearing: Vec2::new(0., 7.),
            },
        );
    }
    for (i, lane) in [
        PixelCrisp,
        BitmapFont,
        HintedCoverage,
        nara_render_data::GlyphRasterLane::sdf(4., 0.).unwrap(),
    ]
    .into_iter()
    .enumerate()
    {
        let mut atlas = font.clone().with_raster_lane(lane);
        if lane != PixelCrisp {
            atlas.sampler_override = Some(SamplerDescriptor::NEAREST_CLAMP);
        }
        let handle = add_asset(world, atlas).unwrap();
        let dx = if i == 0 { 0.41 } else { 0. };
        world.spawn((
            Text2d {
                font: Some(handle),
                font_size: 40.,
                ..Text2d::new("RGBA")
            },
            Transform::from_xy(-65. + dx, 51. - 46. * i as f32),
        ));
    }
    let mut runner = start(app, packet);
    let frame = runner.step_frames(5, STEP).unwrap();
    capture(&runner, &frame, "packed-glyphs.png");
    let pixels = runner.readback_primary(&frame).unwrap();
    for row in 0..4 {
        for g in 0..4 {
            for y in 0..35 {
                for x in 0..30 {
                    let expected = if x < 25 && ink(g, x / 5, y / 5) {
                        255
                    } else {
                        0
                    };
                    assert_eq!(
                        pixel(&pixels, 63 + 35 * g as u32 + x, 10 + 46 * row + y),
                        [expected, expected, expected, 255],
                        "row {row}, glyph {g}, ({x},{y})"
                    );
                }
            }
        }
    }
}

fn glyph_camera(packet: RenderImagePacket) -> Camera {
    camera(packet, Color::BLACK)
        .try_with_projection(nara_render_data::CameraProjection::Orthographic {
            height: HEIGHT as f32,
            zoom: 1.,
            near: 0.1,
            far: 1000.,
        })
        .unwrap()
}
fn test_glyph(
    image: Handle<ImageAsset>,
    size: Vec2,
    mask: nara_render_data::GlyphChannelMask,
) -> nara_render_data::FontAtlas2d {
    use nara_render_data::{FontAtlas2d, GlyphMetrics2d};
    let mut atlas = FontAtlas2d::new(image, 8., 8., 0.);
    atlas.glyphs.insert(
        'X',
        GlyphMetrics2d {
            page: 0,
            channel_mask: mask,
            region: TextureRegion::new(Vec2::ZERO, Vec2::ONE),
            size,
            advance: size.x,
            bearing: Vec2::ZERO,
        },
    );
    atlas
}
#[test]
#[ignore = "requires a native WGPU adapter"]
fn text_and_screen_space_sdf_ramp_at_native_and_eightfold_scale() {
    use nara_render_data::{GlyphChannelMask, GlyphRasterLane, Text2d};
    let (mut app, packet) = fixture();
    let world = app.world_mut().unwrap();
    world.spawn(glyph_camera(packet));
    let ramp: Vec<_> = (0..17)
        .map(|x| [0, 0, 0, (x * 16).min(255) as u8])
        .collect();
    let image = texture(world, &ramp);
    for (i, lane) in [
        GlyphRasterLane::sdf(16., 2.).unwrap(),
        GlyphRasterLane::BitmapFont,
    ]
    .into_iter()
    .enumerate()
    {
        let atlas =
            test_glyph(image, Vec2::new(17., 1.), GlyphChannelMask::ALPHA).with_raster_lane(lane);
        let font = Some(add_asset(world, atlas).unwrap());
        for (dx, scale) in [(0., 1.), (0.5, 8.)] {
            world.spawn((
                Text2d {
                    font,
                    font_size: 8. * scale,
                    ..Text2d::new("X")
                },
                Transform::from_xy(-96. + dx, 64. - i as f32 * 72. - 4. * scale),
            ));
        }
    }
    let mut runner = start(app, packet);
    let frame = runner.step_frames(3, STEP).unwrap();
    capture(&runner, &frame, "glyph-sdf-ramp.png");
    let pixels = runner.readback_primary(&frame).unwrap();
    for (width, y) in [(17, 36), (136, 68)] {
        let row = |y| {
            (0..width)
                .map(|x| pixel(&pixels, 32 + x, y)[0])
                .collect::<Vec<_>>()
        };
        let sharp = row(y);
        let raw = row(y + 72);
        let transition = |r: &[u8]| r.iter().filter(|&&v| (12..245).contains(&v)).count();
        assert!(transition(&raw) > width as usize / 2, "{raw:?}");
        assert!((1..=2).contains(&transition(&sharp)), "{sharp:?}");
        let mid = width as usize / 2;
        assert!(sharp[mid - 1] < 16 && sharp[mid + 1] > 248, "{sharp:?}");
        // The ramp midpoint is byte 128, i.e. 0.5/255 above the edge.
        let zoom = width as f32 / 17.;
        let expected = srgb(0.5 + 16. * zoom * 0.5 / 255.);
        assert!(sharp[mid].abs_diff(expected) <= 3, "{sharp:?}");
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn text_and_fractional_planes_survive_critical_pressure_and_broken_neighbor() {
    use nara_render_2d::sprite_render::SpriteRenderStats;
    use nara_render_data::{
        GlyphChannelMask as Mask, GlyphRasterLane, GlyphResidencyCache, Text2d,
    };
    let (mut app, packet) = fixture();
    let world = app.world_mut().unwrap();
    world.spawn(glyph_camera(packet));
    let cache = world.resource::<GlyphResidencyCache>().clone();
    for (row, space) in [ImageColorSpace::Srgb, ImageColorSpace::Linear]
        .into_iter()
        .enumerate()
    {
        let image = add_asset(
            world,
            ImageAsset::new(
                ImageExtent::new(4, 1),
                ImageFormat::Rgba8,
                space,
                (0..4)
                    .flat_map(|i| {
                        let mut p = [0, 255, 27, 231];
                        p[i] = 128;
                        p
                    })
                    .collect(),
            )
            .unwrap(),
        )
        .unwrap();
        let mut atlas = test_glyph(image, Vec2::splat(24.), Mask::RED)
            .with_raster_lane(GlyphRasterLane::BitmapFont);
        let base = atlas.glyphs[&'X'];
        for (i, (ch, channel_mask)) in "RGBA"
            .chars()
            .zip([Mask::RED, Mask::GREEN, Mask::BLUE, Mask::ALPHA])
            .enumerate()
        {
            atlas.glyphs.insert(
                ch,
                nara_render_data::GlyphMetrics2d {
                    channel_mask,
                    region: TextureRegion::new(Vec2::new(i as f32 * 0.25, 0.), Vec2::new(0.25, 1.)),
                    ..base
                },
            );
        }
        let font = Some(add_asset(world, atlas).unwrap());
        world.spawn((
            Text2d {
                font,
                font_size: 8.,
                ..Text2d::new("RGBA")
            },
            Transform::from_xy(-48., 64. - 40. * row as f32),
        ));
    }
    let broken = texture(world, &[[255; 4]]);
    let mut atlas = test_glyph(broken, Vec2::splat(24.), Mask::RED);
    atlas.bitmap_dimensions = Some([2, 2]);
    let font = Some(add_asset(world, atlas).unwrap());
    let entity = world
        .spawn(Text2d {
            font,
            ..Text2d::new("X")
        })
        .id();
    world.spawn((
        Sprite::from_color(Vec2::splat(24.), RED),
        Transform::from_xy(0., -48.),
    ));
    let mut runner = start(app, packet);
    let first = runner.step_frames(5, STEP).unwrap();
    assert_eq!(first.report.work.issued_texture_write_calls, 0);
    drop(first);
    // Exercise sustained CPU pressure without triggering the renderer's global
    // target and buffer purge. Keep the zero steady GPU allocation assertion on.
    let ledger = nara_core::MemoryLedger::default();
    let _reservation = ledger.record_unbounded(
        nara_core::MemoryDomain::CpuImageDecode,
        ledger.profile().cpu_linear_cap_bytes(),
    );
    assert_eq!(
        ledger.pressure(nara_core::MemoryDomainClass::CpuLinear),
        nara_core::MemoryPressureLevel::Critical
    );
    let steady = cache.metrics();
    assert_eq!(steady.resident_bytes, 32);
    edit(&mut runner, |world| {
        let stats = world.resource::<SpriteRenderStats>().text_layout;
        let error = stats.last_error.unwrap();
        assert_eq!(
            (error.entity, error.image, error.format),
            (entity, broken, Some(ImageFormat::Rgba8))
        );
        assert_eq!(stats.skipped_texts, 1);
        world.insert_resource(nara_asset::MemoryLedgerResource(ledger));
    });
    let frame = runner.step_frames(5, STEP).unwrap();
    assert_eq!(frame.report.work.issued_texture_write_calls, 0);
    capture(&runner, &frame, "glyph-planes.png");
    let pixels = runner.readback_primary(&frame).unwrap();
    for y in [44, 84] {
        for x in 80..176 {
            let v = srgb(128. / 255.);
            rgba_eq(pixel(&pixels, x, y), [v, v, v, 255], 1);
        }
    }
    rgba_eq(pixel(&pixels, 128, 144), [255, 0, 0, 255], 1);
    let after = cache.metrics();
    assert_eq!(after.upload_bytes, steady.upload_bytes);
    assert_eq!(after.resident_bytes, 32);
    assert_eq!(after.lane(GlyphRasterLane::BitmapFont).misses, 2);
    assert!(
        after.lane(GlyphRasterLane::BitmapFont).hits
            > steady.lane(GlyphRasterLane::BitmapFont).hits
    );
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn text_and_real_submission_holds_dynamic_page_until_completion_and_recovery() {
    use nara_core::MemoryPressureLevel;
    use nara_render_core::{
        ViewPipelineId,
        gpu::{FeaturePipeline, GeometryFeatureSpec, RenderPassRegistry, RenderPhase},
    };
    use nara_render_data::{GlyphChannelMask, GlyphRasterLane, GlyphResidencyCache, Text2d};
    let (mut app, packet) = fixture();
    let world = app.world_mut().unwrap();
    world.spawn(glyph_camera(packet));
    let cache = GlyphResidencyCache::new(8);
    world.insert_resource(cache.clone());
    let image = texture(world, &[[255; 4]]);
    let mut atlas = test_glyph(image, Vec2::splat(24.), GlyphChannelMask::RED);
    atlas.dynamic = true;
    let font = Some(add_asset(world, atlas).unwrap());
    world.spawn(Text2d {
        font,
        ..Text2d::new("XX")
    });
    // A second view in this encoder observes the first view before queue submission,
    // even on adapters that immediately complete submitted work.
    let pipeline = ViewPipelineId::new("test.pressure");
    let mut features = FeaturePipeline::default();
    let observer = cache.clone();
    features
        .geometry(
            GeometryFeatureSpec::new("test.trim", RenderPhase::Opaque),
            move |_, _| {
                observer.apply_memory_pressure(MemoryPressureLevel::Critical);
                let m = observer.metrics();
                assert_eq!(m.pinned_bytes, 4);
                assert_eq!(m.resident_bytes, 4);
                assert!(m.active_submissions > 0);
                Ok(())
            },
        )
        .unwrap();
    world
        .non_send_mut::<RenderPassRegistry>()
        .register_view_pass(pipeline, features)
        .unwrap();
    world.spawn((glyph_camera(packet).with_order(2), pipeline));
    let mut runner = start(app, packet);
    let frame = runner.step_frames(2, STEP).unwrap();
    runner.readback_primary(&frame).unwrap();
    drop(frame);
    let m = cache.metrics();
    let lane = m.lane(GlyphRasterLane::UnhintedCoverage);
    assert!(lane.hits > 0 && lane.misses > 0);
    assert_eq!(m.peak_pinned_bytes, 4);
    assert!(m.retired_submissions > 0 && m.evictions > 0);
    assert_eq!((m.active_submissions, m.resident_bytes), (0, 0));
    let old_epoch = runner.renderer().context().epoch();
    let replacement = OffscreenRunner::request_gpu_for_passes(
        Some(if cfg!(target_os = "macos") {
            wgpu::Backends::METAL
        } else {
            wgpu::Backends::VULKAN
        }),
        None,
        runner.renderer().passes(),
    )
    .unwrap();
    assert_ne!(old_epoch, replacement.epoch());
    runner.renderer_mut().replace_lost_device(replacement);
    assert!(cache.generation() > m.generation);
    let frame = runner.step_frames(1, STEP).unwrap();
    runner.readback_primary(&frame).unwrap();
    drop(frame);
    assert!(cache.metrics().upload_bytes > m.upload_bytes);
    let generation = cache.generation();
    drop(runner);
    assert!(cache.generation() > generation);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn text_and_bc7_float_and_srgb_planes_filter_in_coverage_space() {
    use nara_render_data::{GlyphChannelMask as Mask, Text2d};
    let (mut app, packet) = fixture();
    let world = app.world_mut().unwrap();
    world.spawn(glyph_camera(packet));
    // BC7 mode 6, identical 7-bit red endpoints, P bits and indices all zero.
    let block = (64u128 | (64 << 7) | (64 << 14)).to_le_bytes();
    let images = [
        ImageAsset::new(
            ImageExtent::new(4, 4),
            ImageFormat::Bc7,
            ImageColorSpace::Srgb,
            block.to_vec(),
        )
        .unwrap(),
        ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba16Float,
            ImageColorSpace::Linear,
            vec![0, 0x38, 0, 0, 0, 0, 0, 0],
        )
        .unwrap(),
        ImageAsset::new(
            ImageExtent::new(2, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Srgb,
            vec![0, 0, 0, 0, 255, 0, 0, 0],
        )
        .unwrap(),
    ];
    for (i, image) in images.into_iter().enumerate() {
        let handle = add_asset(world, image).unwrap();
        let atlas = test_glyph(handle, Vec2::splat(25.), Mask::RED);
        let font = Some(add_asset(world, atlas).unwrap());
        world.spawn((
            Text2d {
                font,
                font_size: 8.,
                ..Text2d::new("X")
            },
            Transform::from_xy(-48. + 36. * i as f32, 12.),
        ));
    }
    let mut runner = start(app, packet);
    let frame = runner.step_frames(5, STEP).unwrap();
    capture(&runner, &frame, "glyph-formats.png");
    let pixels = runner.readback_primary(&frame).unwrap();
    for x in [92, 128, 164] {
        rgba_eq(pixel(&pixels, x, 96), [188, 188, 188, 255], 1);
    }
}

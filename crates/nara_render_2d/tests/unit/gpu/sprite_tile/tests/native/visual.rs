use nara_app::{App, FixedTime, RuntimeInstance};
use nara_scene::spatial::{SpatialPlugin, Transform};

use crate::Camera;
use crate::particles::{ParticleEmitter2d, ParticleEmitterConfig, ParticlePlugin};
use crate::sprite::{NineSlice, Sprite, SpriteScaleMode};
use crate::sprite_render::SpriteRenderPlugin;
use crate::tilemap::{TileCell, TileIndex, Tilemap};
use nara_render_core::{RenderPlugin, image::ImagePreparePlugin};

use super::*;

#[test]
#[ignore = "requires a native WGPU adapter"]
fn native_multimesh_surface_atlas_isolates_linear_samples_with_signed_uvs() {
    use crate::{MultiMesh2d, MultiMesh2dInstance, MultiMesh2dInstances, sprite::TextureRegion};
    use nara_render_data::{Emissive2d, LightMaskChannel2d, LightSurface2d};

    let mut harness = NativeSceneTest::new();
    let mut app = sprite_scene(&harness, Color::BLUE);
    app.add_plugin(nara_asset::AssetPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let mut image = |pixels: [[u8; 4]; 2]| {
        let asset = ImageAsset::new(
            ImageExtent::new(2, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            pixels.as_flattened().to_vec(),
        )
        .unwrap();
        nara_asset::add_asset(world, asset).unwrap()
    };
    let mask = image([BLACK, [255; 4]]);
    let normal = image([[128, 128, 255, 255]; 2]);
    let instances =
        MultiMesh2dInstances::new([(-2.0, 0.0), (2.0, 0.5)].map(|(x, u)| MultiMesh2dInstance {
            translation: Vec2::new(x, 0.0),
            color: Color::BLACK,
            uv_rect: TextureRegion::new(Vec2::new(u, 0.0), Vec2::new(0.5, 1.0)),
            ..Default::default()
        }))
        .unwrap();
    // Both vertex variants share a single instance buffer. Only the mask's red
    // channel drives emission, so either edge leaking is visible in the readback.
    for (y, normal_map) in [(1.0, None), (-1.0, Some(normal.into()))] {
        world.spawn((
            MultiMesh2d {
                instances: instances.clone(),
                size: Vec2::new(4.0, 2.0),
                normal_map,
                alpha_mode: AlphaMode::Opaque,
                ..Default::default()
            },
            LightSurface2d {
                mask_map: Some(mask.into()),
                ..Default::default()
            },
            Emissive2d {
                color: Color::RED,
                intensity: 1.0,
                mask_channel: LightMaskChannel2d::R,
                ..Default::default()
            },
            Transform::from_xy(0.0, y),
        ));
    }
    let mut runtime = RuntimeInstance::start(app).unwrap();
    runtime.drive(Duration::ZERO).unwrap();
    let world = runtime.world();
    for mirrored in [false, true] {
        if mirrored {
            let queue = harness.renderer.context().queue().clone();
            promotion::scene(&mut harness)
                .multi_meshes
                .mirror_atlas_uvs(&queue, instances.revision());
        }
        let frame = harness.capture(world, world.resource::<ExtractedViews>());
        let (output, _) = harness
            .renderer
            .render_to_image(world, &frame.input)
            .unwrap();
        let pixels = harness.read_pixels(output.native_texture().unwrap());
        for row in pixels {
            for (x, pixel) in row.into_iter().enumerate() {
                assert_pixel(pixel, if (x >= 4) ^ mirrored { RED } else { BLACK });
            }
        }
    }
    harness.renderer.check_errors().unwrap();
    runtime.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn native_sliced_sprites_mirror_borders_and_add_alpha_weighted_color() {
    let mut harness = NativeSceneTest::new();
    let clear = Color::rgba(0.25, 0.5, 0.75, 0.5);
    let mut app = sprite_scene(&harness, clear);
    let world = app.world_mut().unwrap();

    let pixels = (0..6)
        .flat_map(|row| (0..6).flat_map(move |column| texel(column, row)))
        .collect();
    let image = ImageAsset::new(
        ImageExtent::new(6, 6),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        pixels,
    )
    .unwrap();
    let texture = nara_asset::allocate_anonymous_handle().unwrap();
    let mut assets = Assets::default();
    let mut states = AssetStates::default();
    assets
        .commit_loaded(texture, image, &mut states, &mut AssetEvents::default())
        .unwrap();
    world.insert_resource(assets);
    world.insert_resource(states);

    let sprite = Sprite::from_image(texture, Vec2::splat(4.0))
        .with_scale_mode(SpriteScaleMode::Sliced(NineSlice::new(1.0, 2.0, 2.0, 1.0)))
        .with_sampler(SamplerDescriptor::NEAREST_CLAMP)
        .with_tint(Color::rgba(1.0, 1.0, 1.0, 0.5));
    world.spawn((sprite.clone(), Transform::from_xy(-2.0, 0.0)));
    world.spawn((
        sprite
            .with_flip(true, true)
            .with_alpha_mode(AlphaMode::Blend(nara_asset::BlendMode::Additive)),
        Transform::from_xy(2.0, 0.0),
    ));

    let mut runtime = RuntimeInstance::start(app).unwrap();
    runtime.drive(Duration::ZERO).unwrap();
    let world = runtime.world();
    let batches = world.resource::<SpriteBatches>();
    assert_eq!(batches.len(), 2);
    assert!(
        batches
            .as_slice()
            .iter()
            .all(|batch| batch.instances.len() == 9)
    );
    let input = harness.capture(world, world.resource::<ExtractedViews>());
    runtime.finish().unwrap();

    let (pixels, _) = harness.draw_pixels(&input);
    let columns = [0, 2, 4, 5];
    let rows = [0, 1, 3, 5];
    for (y, row) in pixels.into_iter().enumerate() {
        for (x, actual) in row.into_iter().enumerate() {
            let additive = x >= 4;
            let sample = if additive {
                texel(columns[7 - x], rows[3 - y])
            } else {
                texel(columns[x], rows[y])
            };
            let [red, green, blue, opacity] = sample;
            let alpha = f32::from(opacity) * 0.5 / 255.0;
            let destination_factor = if additive { 1.0 } else { 1.0 - alpha };
            let channel = |sample: u8, background: f32| {
                (f32::from(sample) * alpha + background * clear.a * destination_factor * 255.0)
                    .round() as u8
            };
            assert_pixel(
                actual,
                [
                    channel(red, clear.r),
                    channel(green, clear.g),
                    channel(blue, clear.b),
                    ((alpha + clear.a * (1.0 - alpha)) * 255.0).round() as u8,
                ],
            );
        }
    }
    let (_, warm) = harness.draw_pixels(&input);
    assert_no_native_creates(warm);
}

#[test]
#[cfg(panic = "unwind")]
#[ignore = "requires a native WGPU adapter"]
fn poisoned_particle_device_is_skipped_and_replaced_on_attach() {
    use crate::gpu::sprite_tile::ParticleDevice;
    let harness = NativeSceneTest::new();
    let gpu = harness.renderer.context();
    let mut app = sprite_scene(&harness, Color::BLACK);
    let world = app.world_mut().unwrap();
    let mut device = ParticleDevice::default();
    device.attach(world, gpu);
    assert!(device.prepared().is_some());
    let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut state = device.prepared().unwrap();
        state.skip = Some(nara_render_core::gpu::WgpuRenderError::GpuBoundaryBusy);
        panic!("interrupted GPU job");
    }));
    assert!(interrupted.is_err());
    assert!(device.prepared().is_none());
    device.attach(world, gpu);
    assert!(device.prepared().is_some_and(|state| state.skip.is_none()));
}

#[test]
#[cfg(panic = "unwind")]
#[ignore = "requires a native WGPU adapter"]
fn native_particle_captures_release_buffers_and_isolate_late_submissions() {
    use crate::gpu::sprite_tile::ParticleDevice;
    let mut harness = NativeSceneTest::new();
    let gpu = harness.renderer.context();
    eprintln!("Particle lifetime adapter: {:?}", gpu.adapter().get_info());
    let mut app = sprite_scene(&harness, Color::BLACK);
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((
            nara_render_data::GpuParticleEmitter2d {
                max_particles: 4,
                initial_burst: 1,
                ..Default::default()
            },
            Transform::default(),
        ))
        .id();
    let mut runtime = RuntimeInstance::start(app).unwrap();
    let mut device = ParticleDevice::default();
    device.verify_capture_retirement(&mut runtime, gpu, entity);
    harness.renderer.check_errors().unwrap();
    device.verify_burst_during_device_loss(&mut runtime, entity);
    runtime.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn native_particles_extract_after_fixed_step_and_add_to_the_target() {
    let mut harness = NativeSceneTest::new();
    let mut app = sprite_scene(&harness, Color::rgb(0.0, 0.0, 0.25));
    app.add_plugins(ParticlePlugin).unwrap();
    let emitter = ParticleEmitter2d::new(ParticleEmitterConfig {
        max_particles: 1,
        burst: 1,
        size_over_life: [2.0; 2].into(),
        color_over_life: [Color::rgba(1.0, 0.5, 0.0, 0.5); 2].into(),
        alpha_mode: AlphaMode::Blend(nara_asset::BlendMode::Additive),
        ..ParticleEmitterConfig::default()
    })
    .unwrap();
    app.world_mut()
        .unwrap()
        .spawn((emitter, Transform::from_xy(1.0, 0.0)));

    let mut runtime = RuntimeInstance::start(app).unwrap();
    runtime.drive(Duration::ZERO).unwrap();
    assert!(runtime.world().resource::<SpriteBatches>().is_empty());
    runtime.drive(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let world = runtime.world();
    assert_eq!(world.resource::<SpriteBatches>().total_instances(), 1);
    let input = harness.capture(world, world.resource::<ExtractedViews>());
    runtime.finish().unwrap();

    let (pixels, _) = harness.draw_pixels(&input);
    for (y, row) in pixels.into_iter().enumerate() {
        for (x, actual) in row.into_iter().enumerate() {
            let expected = if (4..=5).contains(&x) && (1..=2).contains(&y) {
                [128, 64, 64, 255]
            } else {
                [0, 0, 64, 255]
            };
            assert_pixel(actual, expected);
        }
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn native_moving_camera_reuses_resident_tile_buffers_through_culling() {
    let harness = NativeSceneTest::with_optional_immediates(TILE_VIEW_BYTES);
    let context = harness.renderer.context();
    let adapter = context.adapter();
    let supported = adapter.features().contains(wgpu::Features::IMMEDIATES)
        && adapter.limits().max_immediate_size >= TILE_VIEW_BYTES;
    let enabled = Projection::for_tiles(context.device()) == Projection::TileImmediate;
    assert_eq!(enabled, supported);
    if matches!(
        adapter.get_info().backend,
        wgpu::Backend::Dx12 | wgpu::Backend::Metal | wgpu::Backend::Vulkan
    ) {
        assert!(
            enabled,
            "DX12, Metal, and Vulkan must exercise the immediate path"
        );
    }
    camera_pan_probe(harness, u64::from(!enabled));
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn native_buffered_tile_view_pans_without_rewriting_chunk_instances() {
    let harness = NativeSceneTest::new();
    assert!(Projection::for_tiles(harness.renderer.context().device()) == Projection::TileUniform);
    camera_pan_probe(harness, 1);
}

fn camera_pan_probe(mut harness: NativeSceneTest, view_writes: u64) {
    let mut app = sprite_scene(&harness, Color::BLACK);
    let world = app.world_mut().unwrap();
    let (moving_camera, mut camera) = world
        .query::<(nara_ecs::Entity, &mut Camera)>()
        .single_mut(world)
        .unwrap();
    camera.viewport = ViewportRect::new(0, 0, 4, 4);
    let second_camera = world
        .spawn((
            Camera {
                target: harness.logical_target(),
                viewport: ViewportRect::new(4, 0, 4, 4),
                projection: nara_render_data::CameraProjection::Orthographic {
                    height: 4.0,
                    zoom: 1.0,
                    near: 0.1,
                    far: 1000.0,
                },
                order: 1,
                ..Camera::default()
            },
            Transform::from_xy(1.75, 0.0),
        ))
        .id();
    let mut tilemap = Tilemap::new(Vec2::ONE);
    let yellow = [255, 255, 0, 255];
    let colors = [
        Color::rgb(1.0, 0.0, 0.0),
        Color::rgb(0.0, 1.0, 0.0),
        Color::rgb(0.0, 0.0, 1.0),
        Color::rgb(1.0, 1.0, 0.0),
    ];
    // Columns 31 and 32 straddle the chunk boundary. Neither view initially queues column 30.
    for (x, color) in (30..34).zip(colors) {
        tilemap.set_cell(
            TileCoord::new(x, 0),
            TileCell::new(TileIndex::new(0)).with_color(color),
        );
    }
    world.spawn((tilemap, Transform::from_xy(-32.0, -1.0)));

    let mut capture = |harness: &mut NativeSceneTest, first_x, second_x| {
        let world = app.world_mut().unwrap();
        for (camera, x) in [(moving_camera, first_x), (second_camera, second_x)] {
            world.entity_mut(camera).insert(Transform::from_xy(x, 0.0));
        }
        app.update_with_delta(Duration::ZERO).unwrap();
        let world = app.world();
        harness.capture(world, world.resource::<ExtractedViews>())
    };

    let static_view = [BLUE, yellow, BLACK, BLACK];
    let culled = [GREEN, BLUE, yellow, BLACK];
    let visible = [RED, GREEN, BLUE, yellow];
    let input = capture(&mut harness, 1.25, 1.75);
    assert_eq!(
        input
            .sprite_batches()
            .map(|batch| batch.instances.len())
            .sum::<usize>(),
        6
    );
    let (pixels, cold) = harness.draw(&input);
    assert_eq!(pixels, [culled, static_view]);
    assert_eq!(cold.created_buffer_calls, 2 + 2 * view_writes);
    assert_eq!(cold.issued_buffer_write_calls, 2 + view_writes);

    let input = capture(&mut harness, 0.0, 1.75);
    assert_eq!(
        input
            .sprite_batches()
            .map(|batch| batch.instances.len())
            .sum::<usize>(),
        7
    );
    let (pixels, warm) = harness.draw(&input);
    assert_eq!(pixels, [visible, static_view]);
    assert_no_native_creates(warm);
    assert_eq!(warm.issued_buffer_write_calls, view_writes);

    for _ in 0..3 {
        let input = capture(&mut harness, 50.0, 50.0);
        assert_eq!(input.sprite_batches().count(), 0);
        let (pixels, offscreen) = harness.draw(&input);
        assert_eq!(pixels, [[BLACK; 4]; 2]);
        assert_eq!(offscreen, WgpuNativeWorkStats::default());
    }

    for (x, expected) in [(1.25, culled), (0.25, visible)] {
        let input = capture(&mut harness, x, 1.75);
        let (output, report) = harness
            .renderer
            .render_to_image(&input.world, &input.input)
            .unwrap();
        assert_eq!(report.work.created_buffer_calls, 0);
        assert_eq!(report.work.issued_buffer_write_calls, view_writes);
        let pixels = harness.read_pixels(output.native_texture().unwrap());
        assert_eq!(pixels[2][..4], expected);
        assert_eq!(pixels[2][4..], static_view);
    }
}

pub(super) fn sprite_scene(harness: &NativeSceneTest, clear: Color) -> App {
    let mut app = App::new();
    app.add_plugins((
        SpatialPlugin,
        RenderPlugin::default(),
        crate::FlatViewPlugin,
        ImagePreparePlugin,
        SpriteRenderPlugin,
    ))
    .unwrap();
    app.world_mut().unwrap().spawn((
        Camera {
            target: harness.logical_target(),
            viewport: ViewportRect::from_extent(harness.packet_target.extent()),
            projection: nara_render_data::CameraProjection::Orthographic {
                height: 4.0,
                zoom: 1.0,
                near: 0.1,
                far: 1000.0,
            },
            clear_color: Some(clear),
            ..Camera::default()
        },
        Transform::default(),
    ));
    app
}

fn texel(column: u8, row: u8) -> [u8; 4] {
    let alpha = if column == 5 && row == 0 { 0 } else { 128 };
    [column * 16, row * 16, 48, alpha]
}

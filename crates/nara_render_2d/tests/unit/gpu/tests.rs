use std::{sync::mpsc, time::Duration};

use nara_app::{App, RuntimeInstance};
use nara_asset::AssetPlugin;
use nara_core::Vec2;
use nara_render_core::{
    Color, Extent2d, ExtractedViews, PostProcessMode, RenderImage2d, RenderImagePacket,
    RenderImageTargets, RenderPlugin, RenderTarget, ViewportRect, build_image_render_frame_packet,
    gpu::{GpuContext, RenderInput, Renderer, WgpuNativeWorkStats},
    image::ImagePreparePlugin,
};
use nara_scene::spatial::{SpatialPlugin, Transform};

use crate::{
    Camera, FlatViewPlugin, RenderLayers, Trail2d,
    lighting::{
        LightOccluder2d, LightOccluderShape2d, LightShadow2d, Lighting2d, LightingDefaults2d,
        LightingDiagnostics2d, MAX_LIGHTS_2D, PointLight2d, SpotLight2d, Unlit2d,
    },
    material::AlphaMode,
    sprite::Sprite,
    sprite_render::SpriteRenderPlugin,
};

use super::SpriteTilePass;

#[test]
#[ignore = "requires a native WGPU adapter"]
fn scene_lights_cast_shadows_and_reuse_gpu_resources() {
    let extent = Extent2d::new(64, 48).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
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
    world.resource_mut::<RenderImageTargets>().insert(image);
    world.insert_resource(LightingDefaults2d(Lighting2d {
        ambient: Color::rgb(0.08, 0.08, 0.08),
    }));
    world.spawn((
        Camera {
            target: RenderTarget::Image(image.image()),
            projection: nara_render_data::CameraProjection::Orthographic {
                height: 6.0,
                zoom: 1.0,
                near: 0.1,
                far: 1000.0,
            },
            ..Default::default()
        },
        Transform::default(),
    ));
    world.spawn((
        Sprite::from_color(Vec2::new(8.0, 6.0), Color::WHITE),
        Transform::default(),
    ));
    world.spawn((
        PointLight2d {
            color: Color::rgb(1.0, 0.1, 0.05),
            intensity: 2.5,
            radius: 6.0,
        },
        Transform::from_translation(Vec2::new(-2.0, 0.0).extend(0.0)),
    ));
    let blocker = world
        .spawn((
            LightOccluder2d {
                half_extents: Vec2::new(0.15, 1.0),
            },
            Transform::default(),
        ))
        .id();
    let mut runtime = RuntimeInstance::start(app).unwrap();
    let mut renderer = Renderer::new(
        GpuContext::request(
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
            None,
        )
        .unwrap(),
    );
    SpriteTilePass::register(renderer.passes_mut()).unwrap();

    let (shadowed, _) = frame_pixels(&mut runtime, &mut renderer, image, 1);
    let (warm, work) = frame_pixels(&mut runtime, &mut renderer, image, 2);
    assert_eq!(warm, shadowed);
    assert_eq!(work.created_texture_calls, 0);
    assert_eq!(work.created_buffer_calls, 0);

    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                world.entity_mut(blocker).despawn();
            })
        })
        .unwrap();
    let (unshadowed, _) = frame_pixels(&mut runtime, &mut renderer, image, 3);
    let left = 24 * 64 + 22;
    let right = 24 * 64 + 48;
    assert_eq!(shadowed[left], unshadowed[left]);
    assert!(u16::from(shadowed[left][0]) > u16::from(shadowed[left][1]) + 32);
    assert_eq!(shadowed[right][0], shadowed[right][1]);
    assert!(
        u16::from(unshadowed[right][0]) > u16::from(shadowed[right][0]) + 20,
        "occlusion did not change pixel {right}"
    );
    assert_eq!(unshadowed[right][3], 255);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn spotlight_unlit_overlap_and_trail_render_in_painter_order() {
    let extent = Extent2d::new(256, 160).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let mut app = App::new();
    app.add_plugins((
        SpatialPlugin,
        RenderPlugin::default(),
        FlatViewPlugin,
        ImagePreparePlugin,
        SpriteRenderPlugin,
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
    world.resource_mut::<RenderImageTargets>().insert(image);
    world.insert_resource(LightingDefaults2d(Lighting2d {
        ambient: Color::rgb(0.1, 0.1, 0.1),
    }));
    world.spawn(
        Camera::default()
            .with_target(RenderTarget::Image(image.image()))
            .try_with_projection(nara_render_data::CameraProjection::Orthographic {
                height: 10.0,
                zoom: 1.0,
                near: 0.1,
                far: 1000.0,
            })
            .unwrap(),
    );
    world.spawn(Sprite::from_color(
        Vec2::new(16.0, 10.0),
        Color::rgb(0.25, 0.26, 0.29),
    ));
    world.spawn((
        SpotLight2d {
            color: Color::rgb(0.15, 0.8, 0.55),
            intensity: 3.0,
            radius: 9.0,
            inner_angle: 0.2,
            outer_angle: 0.7,
            ..Default::default()
        },
        Transform::from_xy(-3.0, 1.25),
    ));

    let cyan = Color::rgb(0.0, 0.75, 0.9);
    world.spawn((
        Sprite::from_color(Vec2::new(3.5, 2.0), cyan)
            .with_layer(1)
            .with_alpha_mode(AlphaMode::Opaque),
        Unlit2d,
        Transform::from_xy(-3.0, -2.5),
    ));
    world.spawn((
        Sprite::from_color(Vec2::new(1.0, 1.5), Color::WHITE.with_alpha(0.5)).with_layer(2),
        Transform::from_xy(-2.5, -2.5),
    ));
    world.spawn((
        Sprite::from_color(Vec2::new(1.5, 0.75), Color::rgba(0.8, 0.1, 0.0, 0.5))
            .with_layer(3)
            .with_alpha_mode(AlphaMode::Blend(nara_asset::BlendMode::Additive)),
        Transform::from_xy(-4.0, -2.5),
    ));
    let trail = Trail2d {
        lifetime: 0.9,
        min_vertex_distance: 0.05,
        width_start: 0.85,
        width_end: 0.05,
        color_start: Color::rgb(1.0, 0.55, 0.15),
        color_end: Color::rgba(0.58, 0.14, 0.97, 0.1),
        layer: 4,
        ..Trail2d::default()
    };
    let trail = world
        .spawn((trail, Unlit2d, Transform::from_xy(2.25, -3.65)))
        .id();
    let mut runtime = RuntimeInstance::start(app).unwrap();
    runtime.drive(Duration::from_millis(200)).unwrap();
    for position in [
        Vec2::new(3.5, -2.25),
        Vec2::new(5.0, -2.1),
        Vec2::new(6.75, -3.1),
    ] {
        runtime
            .with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    world.get_mut::<Transform>(trail).unwrap().set_xy(position);
                })
            })
            .unwrap();
        runtime.drive(Duration::from_millis(190)).unwrap();
    }
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    eprintln!("2D visual capture adapter: {:?}", gpu.adapter().get_info());
    let mut renderer = Renderer::new(gpu);
    SpriteTilePass::register(renderer.passes_mut()).unwrap();
    let (pixels, _) = frame_pixels(&mut runtime, &mut renderer, image, 1);
    let sample = |x: f32, y: f32| {
        let col = ((x + 8.0) * 16.0) as usize;
        let row = ((5.0 - y) * 16.0) as usize;
        pixels[row * extent.width as usize + col]
    };

    let inside = sample(0.5, 1.25);
    let penumbra = sample(0.5, 3.25);
    let outside = sample(-5.0, 1.25);
    assert!(
        inside[1] > penumbra[1] + 10,
        "{inside:?} versus {penumbra:?}"
    );
    assert!(
        penumbra[1] > outside[1] + 10,
        "{penumbra:?} versus {outside:?}"
    );

    let cyan_patch = sample(-3.5, -2.0);
    let under_lit_sprite = sample(-2.5, -2.5);
    let under_additive_sprite = sample(-4.25, -2.5);
    assert!(
        cyan_patch[1] >= 220 && cyan_patch[2] >= 235,
        "{cyan_patch:?}"
    );
    assert!(
        under_lit_sprite[2] + 30 < cyan_patch[2],
        "{under_lit_sprite:?}"
    );
    assert!(
        under_lit_sprite[0] > cyan_patch[0] + 30,
        "{under_lit_sprite:?}"
    );
    assert!(
        under_additive_sprite[0] > cyan_patch[0] + 30,
        "{under_additive_sprite:?}"
    );
    assert!(
        under_additive_sprite[2].abs_diff(cyan_patch[2]) <= 2,
        "{under_additive_sprite:?}"
    );
    let ribbon_head = sample(6.25, -2.8);
    let ribbon_tail = sample(2.5, -3.375);
    assert!(
        ribbon_head[0] > 160 && ribbon_head[1] > outside[1],
        "{ribbon_head:?}"
    );
    assert!(ribbon_tail[2] > outside[2] + 15, "{ribbon_tail:?}");

    if let Some(path) = std::env::var_os("NARA_2D_VISUAL_CAPTURE_PPM") {
        let mut ppm = format!("P6\n{} {}\n255\n", extent.width, extent.height).into_bytes();
        ppm.extend(pixels.iter().flat_map(|&[r, g, b, _]| [r, g, b]));
        std::fs::write(path, ppm).unwrap();
    }
    runtime.finish().unwrap();
}

fn frame_pixels(
    runtime: &mut RuntimeInstance,
    renderer: &mut Renderer,
    image: RenderImagePacket,
    index: u64,
) -> (Vec<[u8; 4]>, WgpuNativeWorkStats) {
    runtime.drive(Duration::from_millis(17)).unwrap();
    let world = runtime.world();
    let packet = build_image_render_frame_packet(
        runtime.generation().into(),
        index,
        world.resource::<ExtractedViews>(),
        image,
    )
    .unwrap()
    .unwrap();
    let (output, report) = renderer
        .render_to_image(world, &RenderInput::capture(world, packet))
        .unwrap();
    let context = renderer.context();
    let pixels = read(
        context.device(),
        context.queue(),
        output.native_texture().unwrap(),
        image.extent(),
    );
    (pixels, report.work)
}

pub(crate) fn read(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    extent: Extent2d,
) -> Vec<[u8; 4]> {
    let stride = (extent.width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("nara_2d_lighting_readback"),
        size: u64::from(stride) * u64::from(extent.height),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&Default::default());
    encoder.copy_texture_to_buffer(
        texture.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(stride),
                rows_per_image: None,
            },
        },
        texture.size(),
    );
    let submitted = queue.submit([encoder.finish()]);
    let slice = buffer.slice(..);
    let (send, recv) = mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |result| {
        send.send(result).unwrap()
    });
    device
        .poll(wgpu::PollType::Wait {
            submission_index: Some(submitted),
            timeout: Some(Duration::from_secs(5)),
        })
        .unwrap();
    recv.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
    slice
        .get_mapped_range()
        .unwrap()
        .chunks_exact(stride as usize)
        .flat_map(|row| row[..extent.width as usize * 4].as_chunks::<4>().0.iter())
        .copied()
        .collect()
}

fn lighting_fixture(width: u32, height: u32, ambient: Color) -> (App, RenderImagePacket) {
    let extent = Extent2d::new(width, height).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent)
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
    world.resource_mut::<RenderImageTargets>().insert(image);
    world.insert_resource(LightingDefaults2d(Lighting2d { ambient }));
    (app, image)
}

fn lighting_renderer() -> Renderer {
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    eprintln!("2D lighting on {:?}", gpu.adapter().get_info());
    let mut renderer = Renderer::new(gpu);
    SpriteTilePass::register(renderer.passes_mut()).unwrap();
    renderer
}

fn srgb_byte(linear: f32) -> u8 {
    let encoded = if linear <= 0.0031308 {
        linear * 12.92
    } else {
        1.055 * linear.powf(1.0 / 2.4) - 0.055
    };
    (encoded.clamp(0.0, 1.0) * 255.0).round() as u8
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn tiled_1024_lights_match_analytic_pixels_and_isolate_views() {
    // Two different views of the same world with non-aligned edges and distinct render layers.
    let (mut app, image) = lighting_fixture(101, 33, Color::BLACK);
    let groups = [
        [
            (-11.0, 3.0, 19.0, Color::rgb(1.0, 0.3, 0.0)),
            (13.0, -5.0, 12.0, Color::rgb(0.0, 0.2, 1.0)),
        ],
        [
            (-14.0, -5.0, 10.0, Color::rgb(0.25, 1.0, 0.25)),
            (9.0, 6.0, 15.0, Color::rgb(0.5, 0.0, 1.0)),
        ],
    ];
    let viewport_data = [(0, 48), (48, 53)];
    let world = app.world_mut().unwrap();
    let intensity = 1.0 / (MAX_LIGHTS_2D / 2) as f32;
    for (index, ((origin, width), lights)) in viewport_data.into_iter().zip(groups).enumerate() {
        let layer = RenderLayers::layer(index as u8);
        world.spawn(Camera {
            viewport: ViewportRect::new(origin, 0, width, 33),
            ..Camera::default()
                .with_target(RenderTarget::Image(image.image()))
                .try_with_projection(nara_render_data::CameraProjection::Orthographic {
                    height: 33.0,
                    zoom: 1.0,
                    near: 0.1,
                    far: 1000.0,
                })
                .unwrap()
                .with_order(index as i32)
                .with_render_layers(layer)
                .with_clear_color((index == 0).then_some(Color::BLACK))
        });
        world.spawn((Sprite::from_color(Vec2::splat(60.0), Color::WHITE), layer));
        for (x, y, radius, color) in lights {
            for _ in 0..MAX_LIGHTS_2D / 2 {
                world.spawn((
                    PointLight2d {
                        color,
                        intensity,
                        radius,
                    },
                    Transform::from_xy(x, y),
                    layer,
                ));
            }
        }
    }
    let mut runtime = RuntimeInstance::start(app).unwrap();
    let mut renderer = lighting_renderer();
    let (pixels, _) = frame_pixels(&mut runtime, &mut renderer, image, 1);
    let world = runtime.world();
    let diagnostics = world.resource::<LightingDiagnostics2d>().views();
    let batches = world.resource::<crate::sprite_render::batching::SpriteBatches>();
    assert_eq!(
        diagnostics.len(),
        2,
        "views: {:?}, batches: {}",
        world.resource::<ExtractedViews>().as_slice(),
        batches.len()
    );
    assert!(diagnostics.iter().all(
        |view| view.counts.point_lights.applied == MAX_LIGHTS_2D && !view.counts.has_overflow()
    ));
    for ((origin, width), lights) in viewport_data.into_iter().zip(groups) {
        for row in 0..33 {
            for col in 0..width {
                let position = Vec2::new(col as f32 + 0.5 - width as f32 * 0.5, 16.0 - row as f32);
                let mut rgb = [0.0; 3];
                for (x, y, radius, color) in lights {
                    let falloff = (1.0 - position.distance(Vec2::new(x, y)) / radius)
                        .max(0.0)
                        .powi(2);
                    for (channel, radiance) in rgb.iter_mut().zip([color.r, color.g, color.b]) {
                        *channel += radiance * falloff;
                    }
                }
                let pixel = pixels[(row * 101 + origin + col) as usize];
                let expected = rgb.map(srgb_byte);
                for channel in 0..3 {
                    assert!(
                        pixel[channel].abs_diff(expected[channel]) <= 2,
                        "view at {origin}, pixel ({col}, {row}): {pixel:?} versus {expected:?}"
                    );
                }
                assert_eq!(pixel[3], 255);
            }
        }
    }
}

fn shadow_scene() -> (App, RenderImagePacket, [nara_ecs::Entity; 2]) {
    let (mut app, image) = lighting_fixture(128, 96, Color::BLACK);
    let world = app.world_mut().unwrap();
    world.spawn(
        Camera::default()
            .with_target(RenderTarget::Image(image.image()))
            .try_with_projection(nara_render_data::CameraProjection::Orthographic {
                height: 9.6,
                zoom: 1.0,
                near: 0.1,
                far: 1000.0,
            })
            .unwrap(),
    );
    world.spawn(Sprite::from_color(Vec2::new(13.0, 10.0), Color::WHITE));
    let red = world
        .spawn((
            PointLight2d {
                color: Color::rgb(1.0, 0.0, 0.0),
                intensity: 2.0,
                radius: 11.0,
            },
            LightShadow2d {
                source_radius: 0.55,
                ..Default::default()
            },
            Transform::from_xy(-3.0, -2.2),
        ))
        .id();
    let green = world
        .spawn((
            PointLight2d {
                color: Color::rgb(0.0, 1.0, 0.0),
                intensity: 1.0,
                radius: 12.5,
            },
            LightShadow2d {
                source_radius: 0.30,
                ..Default::default()
            },
            Transform::from_xy(-2.5, 6.1),
        ))
        .id();
    world.spawn((
        LightOccluderShape2d::polygon(vec![
            Vec2::new(-0.24, -0.58),
            Vec2::new(0.24, -0.58),
            Vec2::new(0.24, -0.22),
            Vec2::new(0.06, -0.22),
            Vec2::new(0.06, 0.62),
            Vec2::new(-0.24, 0.62),
        ])
        .unwrap(),
        Transform::from_xy(-1.0, -2.2),
    ));
    // The rect is wholly above the viewport, between the offscreen light and visible receivers.
    world.spawn((
        LightOccluder2d {
            half_extents: Vec2::new(0.25, 0.18),
        },
        Transform::from_xy(-2.5, 5.4),
    ));
    (app, image, [red, green])
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn jfa_polygon_and_overscanned_rect_produce_umbra_and_penumbra() {
    let (app, image, lights) = shadow_scene();
    let mut runtime = RuntimeInstance::start(app).unwrap();
    let mut renderer = lighting_renderer();
    let (shadow, _) = frame_pixels(&mut runtime, &mut renderer, image, 1);
    assert_eq!(
        runtime.world().resource::<LightingDiagnostics2d>().views()[0]
            .counts
            .occluders
            .applied,
        2
    );
    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                for light in lights {
                    world.get_mut::<LightShadow2d>(light).unwrap().casts_shadows = false;
                }
            })
        })
        .unwrap();
    let (bare, _) = frame_pixels(&mut runtime, &mut renderer, image, 2);
    let pixel_index = |x: f32, y: f32| {
        let col = ((x + 6.4) / 0.1).floor() as usize;
        let row = ((4.8 - y) / 0.1).floor() as usize;
        row * 128 + col
    };
    let verify = |index: usize, channel: usize, expected_shadow: bool| {
        assert!(
            bare[index][channel] > 40,
            "unshadowed light at {index} is too dim"
        );
        if expected_shadow {
            assert!(
                shadow[index][channel] <= 2,
                "umbra at {index}: {:?} versus {:?}",
                shadow[index],
                bare[index]
            );
        } else {
            assert!(
                shadow[index][channel].abs_diff(bare[index][channel]) <= 2,
                "fully lit pixel at {index}: {:?} versus {:?}",
                shadow[index],
                bare[index]
            );
        }
    };
    verify(pixel_index(1.5, -2.2), 0, true);
    verify(pixel_index(1.5, 0.9), 0, false);
    verify(pixel_index(-2.5, 4.25), 1, true);
    verify(pixel_index(-5.9, 4.65), 1, false);
    for (channel, sweep) in [
        (
            0,
            (-22..9)
                .map(|y| pixel_index(1.5, y as f32 * 0.1))
                .collect::<Vec<_>>(),
        ),
        (
            1,
            (-53..-24)
                .map(|x| pixel_index(x as f32 * 0.1, 4.25))
                .collect::<Vec<_>>(),
        ),
    ] {
        let partial = sweep
            .into_iter()
            .filter(|&index| {
                shadow[index][channel] > 15
                    && bare[index][channel].saturating_sub(shadow[index][channel]) > 15
            })
            .count();
        assert!(
            partial >= 2,
            "expected a smooth penumbra for channel {channel}, got {partial} pixels"
        );
    }
    if let Some(path) = std::env::var_os("NARA_2D_SHADOW_CAPTURE_PPM") {
        let mut ppm = b"P6\n128 96\n255\n".to_vec();
        ppm.extend(shadow.iter().flat_map(|&[r, g, b, _]| [r, g, b]));
        std::fs::write(path, ppm).unwrap();
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn tiled_lighting_and_jfa_allocate_no_gpu_buffers_or_textures_for_eight_warm_frames() {
    let (app, image, [red, _]) = shadow_scene();
    let mut runtime = RuntimeInstance::start(app).unwrap();
    let mut renderer = lighting_renderer();
    let (cold, work) = frame_pixels(&mut runtime, &mut renderer, image, 1);
    assert!(work.created_buffer_calls > 0);
    assert!(work.created_texture_calls > 0);
    let _ = frame_pixels(&mut runtime, &mut renderer, image, 2);
    let mut changed = false;
    for index in 3..=10 {
        runtime
            .with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    world.get_mut::<Transform>(red).unwrap().translation.x =
                        -3.0 + (index - 2) as f32 * 0.05;
                })
            })
            .unwrap();
        let (pixels, work) = frame_pixels(&mut runtime, &mut renderer, image, index);
        changed |= pixels != cold;
        assert_eq!(work.created_texture_calls, 0, "frame {index}: {work:?}");
        assert_eq!(work.created_buffer_calls, 0, "frame {index}: {work:?}");
    }
    assert!(changed, "moving a light should change the rendered pixels");
}

// Count physical passes independently of the graph's logical lighting step.
thread_local! {
    pub(super) static LIGHTING_PASSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn lit_additive_preserves_blue_with_clear_load_and_mixed_layers() {
    let mut renderer = lighting_renderer();
    let blue = Color::rgb(0.0, 0.0, 1.0);
    for (load, mixed) in [(false, false), (true, false), (true, true), (false, true)] {
        let (mut app, image) = lighting_fixture(40, 32, Color::rgb(0.5, 0.5, 0.5));
        let world = app.world_mut().unwrap();
        let camera = Camera::default()
            .with_target(RenderTarget::Image(image.image()))
            .try_with_projection(nara_render_data::CameraProjection::Orthographic {
                height: 32.0,
                zoom: 1.0,
                near: 0.1,
                far: 1000.0,
            })
            .unwrap();
        if load {
            // Establish the destination color in an earlier, disjoint view of this target.
            world.spawn(
                camera
                    .with_clear_color(blue)
                    .with_order(-1)
                    .with_render_layers(RenderLayers::layer(1)),
            );
        }
        world.spawn(camera.with_clear_color((!load).then_some(blue)));
        if mixed {
            // A half-covered unlit blue sprite leaves the blue destination visible under its edge.
            world.spawn((
                Sprite::from_color(Vec2::new(18.0, 24.0), blue.with_alpha(0.5)),
                Transform::from_xy(-8.5, 0.0),
                Unlit2d,
            ));
        }
        world.spawn(
            Sprite::from_color(Vec2::splat(22.0), Color::rgba(1.0, 0.0, 0.0, 0.5))
                .with_layer(1)
                .with_alpha_mode(AlphaMode::Blend(nara_asset::BlendMode::Additive)),
        );
        let mut runtime = RuntimeInstance::start(app).unwrap();
        LIGHTING_PASSES.set(0);
        let (pixels, _) = frame_pixels(&mut runtime, &mut renderer, image, 1);
        assert_eq!(LIGHTING_PASSES.get(), 1, "load={load}, mixed={mixed}");
        for x in [14, 24] {
            let pixel = pixels[16 * 40 + x];
            assert!(
                pixel[0].abs_diff(srgb_byte(0.25)) <= 2,
                "red at load={load}, mixed={mixed}: {pixel:?}"
            );
            assert_eq!(
                pixel[1..],
                [0, 255, 255],
                "load={load}, mixed={mixed}, x={x}"
            );
        }
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn differently_sized_shadow_views_reuse_one_target_scratch_trio() {
    let (mut app, image) = lighting_fixture(160, 64, Color::BLACK);
    let world = app.world_mut().unwrap();
    for (index, (width, height)) in (12..20).zip(32..40).enumerate() {
        world.spawn(Camera {
            viewport: ViewportRect::new(20 * index as u32, 0, width, height),
            ..Camera::default()
                .with_target(RenderTarget::Image(image.image()))
                .try_with_projection(nara_render_data::CameraProjection::Orthographic {
                    height: height as f32,
                    zoom: 1.0,
                    near: 0.1,
                    far: 1000.0,
                })
                .unwrap()
                .with_order(index as i32)
                .with_clear_color((index == 0).then_some(Color::BLACK))
        });
    }
    world.spawn(Sprite::from_color(Vec2::splat(50.0), Color::WHITE));
    world.spawn((
        PointLight2d {
            radius: 20.0,
            ..Default::default()
        },
        Transform::from_xy(-4.0, 0.0),
    ));
    world.spawn(LightOccluder2d {
        half_extents: Vec2::new(0.3, 4.0),
    });
    let mut runtime = RuntimeInstance::start(app).unwrap();
    let mut renderer = lighting_renderer();
    let (pixels, _) = frame_pixels(&mut runtime, &mut renderer, image, 1);
    let pool = renderer.texture_cache_stats();
    assert!(
        pool.created <= 10,
        "eight views should share their shadow scratch: {pool:?}"
    );
    for index in 0..8 {
        let x = 20 * index + (12 + index) / 2;
        let row = (32 + index) / 2;
        assert!(
            pixels[row * 160 + x - 3][0] > 64,
            "view {index} lost its light"
        );
        assert!(
            pixels[row * 160 + x + 3][0] <= 2,
            "view {index} lost its shadow"
        );
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn hard_shadow_checks_for_a_blocker_beyond_a_long_grazing_wall() {
    let (mut app, image) = lighting_fixture(960, 48, Color::BLACK);
    let world = app.world_mut().unwrap();
    world.spawn(
        Camera::default()
            .with_target(RenderTarget::Image(image.image()))
            .try_with_projection(nara_render_data::CameraProjection::Orthographic {
                height: 48.0,
                zoom: 1.0,
                near: 0.1,
                far: 1000.0,
            })
            .unwrap(),
    );
    world.spawn(Sprite::from_color(Vec2::new(960.0, 48.0), Color::WHITE));
    world.spawn((
        PointLight2d {
            radius: 1500.0,
            ..Default::default()
        },
        Transform::from_xy(390.0, 0.5),
    ));
    world.spawn((
        LightOccluder2d {
            half_extents: Vec2::new(430.0, 0.5),
        },
        Transform::from_xy(0.0, 4.0),
    ));
    let blocker = world
        .spawn((
            LightOccluder2d {
                half_extents: Vec2::new(1.25, 2.0),
            },
            Transform::from_xy(220.0, 0.5),
        ))
        .id();
    let mut runtime = RuntimeInstance::start(app).unwrap();
    let mut renderer = lighting_renderer();
    let (blocked, _) = frame_pixels(&mut runtime, &mut renderer, image, 1);
    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                world.entity_mut(blocker).despawn();
            })
        })
        .unwrap();
    let (visible, _) = frame_pixels(&mut runtime, &mut renderer, image, 2);
    let receiver = 23 * 960 + 90;
    assert!(blocked[receiver][0] <= 2, "{:?}", blocked[receiver]);
    assert!(visible[receiver][0] > 80, "{:?}", visible[receiver]);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn full_budget_overlapping_occluder_polygons_preserve_the_silhouette() {
    use crate::lighting::MAX_LIGHT_OCCLUDERS;
    let (mut app, image) = lighting_fixture(864, 864, Color::BLACK);
    let world = app.world_mut().unwrap();
    world.spawn(
        Camera::default()
            .with_target(RenderTarget::Image(image.image()))
            .try_with_projection(nara_render_data::CameraProjection::Orthographic {
                height: 864.0,
                zoom: 1.0,
                near: 0.1,
                far: 1000.0,
            })
            .unwrap(),
    );
    world.spawn(Sprite::from_color(Vec2::splat(864.0), Color::WHITE));
    world.spawn((
        PointLight2d {
            radius: 1200.0,
            ..Default::default()
        },
        Transform::from_xy(-250.0, 0.0),
    ));
    for i in 0..MAX_LIGHT_OCCLUDERS {
        let vertices = (0..64)
            .map(|j| {
                let angle = j as f32 * std::f32::consts::TAU / 64.0;
                let radius = if j % 2 == 0 { 78.0 } else { 57.0 };
                Vec2::new(angle.cos() * radius, angle.sin() * radius)
                    + Vec2::splat(i as f32 / MAX_LIGHT_OCCLUDERS as f32)
            })
            .collect();
        world.spawn(LightOccluderShape2d::polygon(vertices).unwrap());
    }
    let mut runtime = RuntimeInstance::start(app).unwrap();
    let mut renderer = lighting_renderer();
    let (pixels, _) = frame_pixels(&mut runtime, &mut renderer, image, 1);
    let sample = |x: usize, y: usize| pixels[y * 864 + x][0];
    assert!(sample(230usize, 432usize) > 128);
    assert!(sample(432, 432) <= 2);
    assert!(sample(650, 432) <= 2);
    assert!(sample(590, 700) > 80);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn budget_boundary_pixels_keep_visible_lights_and_shadow_blockers() {
    use crate::lighting::MAX_LIGHT_OCCLUDERS;

    let (mut app, image) = lighting_fixture(48, 32, Color::BLACK);
    let world = app.world_mut().unwrap();
    world.spawn(
        Camera::default()
            .with_target(RenderTarget::Image(image.image()))
            .try_with_projection(nara_render_data::CameraProjection::Orthographic {
                height: 32.0,
                zoom: 1.0,
                near: 0.1,
                far: 1000.0,
            })
            .unwrap(),
    );
    world.spawn(Sprite::from_color(Vec2::new(48.0, 32.0), Color::WHITE));
    for _ in 0..MAX_LIGHTS_2D - 1 {
        world.spawn((
            PointLight2d {
                color: Color::rgb(1.0, 0.0, 0.0),
                intensity: 0.002,
                radius: 60.0,
            },
            Transform::from_xy(-8.0, -0.5),
        ));
    }
    for _ in 0..MAX_LIGHT_OCCLUDERS - 1 {
        world.spawn((
            LightOccluder2d {
                half_extents: Vec2::splat(0.5),
            },
            Transform::from_xy(2.0, 8.0),
        ));
    }
    let mut runtime = RuntimeInstance::start(app).unwrap();
    let mut renderer = lighting_renderer();
    let render =
        |runtime: &mut RuntimeInstance, renderer: &mut Renderer, index, lights, blockers| {
            let (pixels, _) = frame_pixels(runtime, renderer, image, index);
            let counts = runtime.world().resource::<LightingDiagnostics2d>().views()[0].counts;
            assert_eq!(
                (counts.point_lights.submitted, counts.occluders.submitted),
                (lights, blockers)
            );
            assert_eq!(counts.point_lights.applied, lights.min(MAX_LIGHTS_2D));
            assert_eq!(counts.occluders.applied, blockers.min(MAX_LIGHT_OCCLUDERS));
            pixels
        };
    let receiver = 16 * 48 + 32;
    let below = render(
        &mut runtime,
        &mut renderer,
        1,
        MAX_LIGHTS_2D - 1,
        MAX_LIGHT_OCCLUDERS - 1,
    );
    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                world.spawn((
                    PointLight2d {
                        color: Color::rgb(0.0, 1.0, 0.0),
                        intensity: 0.5,
                        radius: 60.0,
                    },
                    Transform::from_xy(-8.0, -0.5),
                ));
            })
        })
        .unwrap();
    let exact_lights = render(
        &mut runtime,
        &mut renderer,
        2,
        MAX_LIGHTS_2D,
        MAX_LIGHT_OCCLUDERS - 1,
    );
    assert_eq!(below[receiver][1], 0);
    assert!(exact_lights[receiver][1] > 60);
    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                world.spawn((
                    PointLight2d {
                        color: Color::rgb(0.0, 0.0, 1.0),
                        intensity: 2.0,
                        radius: 60.0,
                    },
                    Transform::from_xy(28.0, -0.5),
                ));
            })
        })
        .unwrap();
    let extra_light = render(
        &mut runtime,
        &mut renderer,
        3,
        MAX_LIGHTS_2D + 1,
        MAX_LIGHT_OCCLUDERS - 1,
    );
    assert_eq!(exact_lights, extra_light);
    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                world.spawn((
                    LightOccluder2d {
                        half_extents: Vec2::new(1.25, 2.0),
                    },
                    Transform::from_xy(2.0, -0.5),
                ));
            })
        })
        .unwrap();
    let exact_blockers = render(
        &mut runtime,
        &mut renderer,
        4,
        MAX_LIGHTS_2D + 1,
        MAX_LIGHT_OCCLUDERS,
    );
    assert_eq!(&exact_blockers[receiver][..3], &[0, 0, 0]);
    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                world.spawn((
                    LightOccluder2d {
                        half_extents: Vec2::splat(0.5),
                    },
                    Transform::from_xy(26.0, -0.5),
                ));
            })
        })
        .unwrap();
    let extra_blocker = render(
        &mut runtime,
        &mut renderer,
        5,
        MAX_LIGHTS_2D + 1,
        MAX_LIGHT_OCCLUDERS + 1,
    );
    assert_eq!(exact_blockers, extra_blocker);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn rtt_picking_is_revoked_by_the_device_loss_callback_before_cache_clear() {
    use nara_render_core::PresentedSpritePicks2d;
    use nara_render_data::Pickable2d;

    let (mut app, image) = lighting_fixture(16, 16, Color::WHITE);
    let target = RenderTarget::Image(image.image());
    let world = app.world_mut().unwrap();
    world.spawn(
        Camera::default()
            .with_target(target)
            .try_with_projection(nara_render_data::CameraProjection::Orthographic {
                height: 16.0,
                zoom: 1.0,
                near: 0.1,
                far: 1000.0,
            })
            .unwrap(),
    );
    let entity = world
        .spawn((
            Sprite::from_color(Vec2::splat(16.0), Color::WHITE),
            Pickable2d,
        ))
        .id();
    let mut runtime = RuntimeInstance::start(app).unwrap();
    runtime.drive(Duration::ZERO).unwrap();
    let world = runtime.world();
    let views = world.resource::<ExtractedViews>();
    let packet = build_image_render_frame_packet(runtime.generation().into(), 1, views, image)
        .unwrap()
        .unwrap();
    let view = views.as_slice()[0].id;
    let mut renderer = lighting_renderer();
    let (output, _) = renderer
        .render_to_image(world, &RenderInput::capture(world, packet))
        .unwrap();
    let stamp = output.presentation_stamp().unwrap();
    let picks = world.resource::<PresentedSpritePicks2d>();
    let pick = || picks.pick_target_pixel(target, stamp, view, Vec2::splat(8.0), world.entities());
    assert_eq!(pick().unwrap().entity, entity);
    renderer.context().device().destroy();
    let until = std::time::Instant::now() + Duration::from_secs(5);
    while !renderer.context().is_lost() && std::time::Instant::now() < until {
        let _ = renderer.context().device().poll(wgpu::PollType::Poll);
        std::thread::yield_now();
    }
    assert!(renderer.context().is_lost());
    assert!(pick().is_none());
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn split_screen_viewport_clear_renders_unlit_and_lit_hdr_without_overwriting_other_views() {
    use nara_render_core::NormalizedViewport;

    for use_lighting in [false, true] {
        let extent = Extent2d::new(32, 16).unwrap();
        let image =
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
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
        world.resource_mut::<RenderImageTargets>().insert(image);
        if use_lighting {
            world.insert_resource(LightingDefaults2d(Lighting2d {
                ambient: Color::WHITE,
            }));
        }
        let target = RenderTarget::Image(image.image());
        // First view clears only the left half to red via ClearViewport (must initialize
        // transient HDR / offscreen attachments cleanly without MissingProducer).
        world.spawn((
            Camera::default()
                .with_target(target)
                .with_normalized_viewport(NormalizedViewport::new(0.0, 0.0, 0.5, 1.0).unwrap())
                .with_clear_color(Color::rgb(1.0, 0.0, 0.0))
                .with_viewport_clear(true)
                .with_order(0),
            Transform::default(),
        ));
        // Second view clears only the right half to blue via ClearViewport (must preserve red left).
        world.spawn((
            Camera::default()
                .with_target(target)
                .with_normalized_viewport(NormalizedViewport::new(0.5, 0.0, 0.5, 1.0).unwrap())
                .with_clear_color(Color::rgb(0.0, 0.0, 1.0))
                .with_viewport_clear(true)
                .with_order(1),
            Transform::default(),
        ));
        if use_lighting {
            // Spawn a small white sprite at origin (center of each viewport) so the lighting pass runs.
            world.spawn((
                Sprite::from_color(Vec2::new(20.0, 20.0), Color::rgb(0.0, 1.0, 0.0)),
                Transform::default(),
            ));
        }

        let mut runtime = RuntimeInstance::start(app).unwrap();
        let mut renderer = Renderer::new(
            GpuContext::request(
                wgpu::Instance::new(
                    wgpu::InstanceDescriptor::new_without_display_handle_from_env(),
                ),
                None,
            )
            .unwrap(),
        );
        SpriteTilePass::register(renderer.passes_mut()).unwrap();

        let (pixels, _) = frame_pixels(&mut runtime, &mut renderer, image, 1);
        let (warm, work) = frame_pixels(&mut runtime, &mut renderer, image, 2);
        assert_eq!(warm, pixels);
        assert_eq!(work.created_texture_calls, 0);

        // Corners away from the center sprite must retain exact left-red / right-blue viewport clears.
        let left_corner = pixels[2 * 32 + 2];
        let right_corner = pixels[2 * 32 + 29];
        assert!(
            left_corner[0] > 200 && left_corner[2] < 20,
            "use_lighting={use_lighting}: expected red left viewport clear, got {left_corner:?}"
        );
        assert!(
            right_corner[2] > 200 && right_corner[0] < 20,
            "use_lighting={use_lighting}: expected blue right viewport clear, got {right_corner:?}"
        );
        runtime.finish().unwrap();
    }
}

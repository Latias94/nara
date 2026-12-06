use std::{sync::mpsc, time::Duration};

use nara_app::{App, RuntimeInstance};
use nara_asset::AssetPlugin;
use nara_core::Vec2;
use nara_render_core::{
    Color, Extent2d, ExtractedViews, RenderImage2d, RenderImagePacket, RenderImageTargets,
    RenderPlugin, RenderTarget, build_image_render_frame_packet,
    gpu::{GpuContext, RenderInput, Renderer, WgpuNativeWorkStats},
    image::ImagePreparePlugin,
};
use nara_scene::spatial::{SpatialPlugin, Transform2d};

use crate::{
    Camera2d, Camera2dPlugin, Trail2d,
    lighting::{
        LightOccluder2d, Lighting2d, LightingDefaults2d, PointLight2d, SpotLight2d, Unlit2d,
    },
    material::AlphaMode2d,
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
        Camera2dPlugin,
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
        Camera2d {
            target: RenderTarget::Image(image.image()),
            viewport_height: 6.0,
            ..Default::default()
        },
        Transform2d::default(),
    ));
    world.spawn((
        Sprite::from_color(Vec2::new(8.0, 6.0), Color::WHITE),
        Transform2d::default(),
    ));
    world.spawn((
        PointLight2d {
            color: Color::rgb(1.0, 0.1, 0.05),
            intensity: 2.5,
            radius: 6.0,
        },
        Transform2d::from_translation(Vec2::new(-2.0, 0.0)),
    ));
    let blocker = world
        .spawn((
            LightOccluder2d {
                half_extents: Vec2::new(0.15, 1.0),
            },
            Transform2d::default(),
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
        Camera2dPlugin,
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
        Camera2d::default()
            .with_target(RenderTarget::Image(image.image()))
            .with_viewport_height(10.0),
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
        Transform2d::from_xy(-3.0, 1.25),
    ));

    let cyan = Color::rgb(0.0, 0.75, 0.9);
    world.spawn((
        Sprite::from_color(Vec2::new(3.5, 2.0), cyan)
            .with_layer(1)
            .with_alpha_mode(AlphaMode2d::Opaque),
        Unlit2d,
        Transform2d::from_xy(-3.0, -2.5),
    ));
    world.spawn((
        Sprite::from_color(Vec2::new(1.0, 1.5), Color::WHITE.with_alpha(0.5)).with_layer(2),
        Transform2d::from_xy(-2.5, -2.5),
    ));
    world.spawn((
        Sprite::from_color(Vec2::new(1.5, 0.75), Color::rgba(0.8, 0.1, 0.0, 0.5))
            .with_layer(3)
            .with_alpha_mode(AlphaMode2d::Additive),
        Transform2d::from_xy(-4.0, -2.5),
    ));
    let trail = Trail2d {
        lifetime: 0.9,
        width_start: 0.85,
        width_end: 0.05,
        color_start: Color::rgb(1.0, 0.55, 0.15),
        color_end: Color::rgba(0.58, 0.14, 0.97, 0.1),
        layer: 4,
        ..Trail2d::default()
    };
    let trail = world
        .spawn((trail, Unlit2d, Transform2d::from_xy(2.25, -3.65)))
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
                    world.get_mut::<Transform2d>(trail).unwrap().translation = position;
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
        .flat_map(|row| row[..extent.width as usize * 4].chunks_exact(4))
        .map(|pixel| pixel.try_into().unwrap())
        .collect()
}

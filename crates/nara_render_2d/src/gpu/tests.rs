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
    Camera2d, Camera2dPlugin,
    lighting::{LightOccluder2d, Lighting2d, PointLight2d},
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
    world.insert_resource(Lighting2d {
        ambient: Color::rgb(0.08, 0.08, 0.08),
    });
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

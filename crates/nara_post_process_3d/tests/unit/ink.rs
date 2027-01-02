use super::{InkCreaseSettings3d, StylizedUniform, ink_parameters};
use nara_render_core::{Extent2d, ImageRegion, ViewportRect, gpu::*};
use wgpu::{BindingResource::TextureView, TextureFormat as F, TextureUsages as U, util::DeviceExt};

#[path = "../support/depth.rs"]
mod depth;

#[test]
#[ignore = "requires a native WebGPU adapter"]
fn ink_width_is_in_display_pixels() {
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    eprintln!("GPU adapter: {}", gpu.adapter().get_info().name);
    let device = gpu.device();
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("ink width"),
        source: wgpu::ShaderSource::Wgsl(crate::builtin::STYLIZED().into()),
    });
    let pipeline = RasterPipeline {
        vertex: (&shader, "vs_main"),
        ..RasterPipeline::fullscreen(
            "ink width",
            &shader,
            "fs_ink_crease",
            &[Some(F::Rgba8Unorm.into())],
        )
    }
    .create(device);
    let texture = |format| {
        device
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("ink width"),
                size: wgpu::Extent3d {
                    width: 20,
                    height: 20,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: U::RENDER_ATTACHMENT | U::TEXTURE_BINDING | U::COPY_SRC,
                view_formats: &[],
                texture_binding_view_dimension: None,
            })
            .create_view(&Default::default())
    };
    let scene = texture(F::Rgba8Unorm);
    let z = texture(F::Depth32Float);
    let out = texture(F::Rgba8Unorm);
    let settings = InkCreaseSettings3d::default()
        .with_thickness(1.5)
        .with_ink_color(nara_core::Color::BLACK)
        .with_opacity(1.)
        .with_crease_weight(0.);
    let (parameters, extra, ink, calligraphy) = ink_parameters(settings);
    for scale in [1., 0.75, 0.5] {
        let size = nara_render_core::quantize_render_axis(16, scale);
        let rect = ViewportRect::new(2, 2, size, size).unwrap();
        let uniform = StylizedUniform {
            viewport: [1., 1., 16., 16.],
            projection_z: [0., -1., 1., 0.],
            jitter_and_fade: [0., 0., 24., 95.],
            parameters,
            extra,
            ink,
            calligraphy,
            geometry: ImageRegion::new(rect, Extent2d::new(20, 20).unwrap())
                .unwrap()
                .try_into()
                .unwrap(),
        };
        let buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("ink width"),
            contents: bytemuck::bytes_of(&uniform),
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let group = bind_group(
            device,
            "ink width",
            &pipeline.get_bind_group_layout(0),
            &[
                binding(0, buffer.as_entire_binding()),
                binding(2, TextureView(&scene)),
                binding(3, TextureView(&z)),
                binding(4, TextureView(&scene)),
            ],
        );
        let mut encoder = gpu.create_command_encoder("ink width");
        depth::step(device, &mut encoder, &z, rect, 0.);
        drop(begin_raster_pass(
            &mut encoder,
            "white scene",
            &[color_attachment(
                &scene,
                wgpu::LoadOp::Clear(wgpu::Color::WHITE),
                None,
            )],
            None,
        ));
        {
            let mut pass = begin_raster_pass(
                &mut encoder,
                "ink width",
                &[color_attachment(
                    &out,
                    wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    None,
                )],
                None,
            );
            pass.set_scissor_rect(1, 1, 16, 16);
            pass.set_pipeline(&pipeline);
            pass.set_bind_group(0, &group, &[]);
            pass.draw(0..3, 0..1);
        }
        gpu.queue().submit([encoder.finish()]);
        let pixels = FrameReadback::default()
            .read_texture(&gpu, out.texture(), std::time::Duration::from_secs(10))
            .unwrap();
        for row in pixels.as_chunks::<80>().0.iter().skip(1).take(16) {
            for (x, pixel) in row.as_chunks::<4>().0.iter().skip(1).take(16).enumerate() {
                let expected = match x {
                    6 => 128,
                    7 => 0,
                    _ => 255,
                };
                assert!(
                    pixel[0].abs_diff(expected) <= 1,
                    "scale={scale}, x={x}, pixel={pixel:?}"
                );
            }
        }
    }
}

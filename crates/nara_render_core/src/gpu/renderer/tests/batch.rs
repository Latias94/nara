use nara_asset::Handle;

use crate::{
    RenderFrameBuilder, RenderFrameSourceGeneration, RenderTargetDependency, gpu::Bloom2d,
};

use super::*;

#[test]
#[ignore = "requires a native WGPU adapter"]
fn one_submission_samples_an_earlier_image_and_reuses_transient_slots() {
    let mut renderer = gpu();
    let context = renderer.context().clone();
    let device = context.device();
    let queue = context.queue();
    let extent = Extent2d::new(8, 8).unwrap();
    let image = RenderImage2d::allocate_handle().unwrap();
    let window = Window::new(
        "batch test",
        WindowResolution::new(extent.width, extent.height),
    );
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let view = ExtractedView {
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: Entity::PLACEHOLDER,
        target: RenderTarget::PrimaryWindow,
        order: 0,
        viewport,
        mapping: ViewMapping2d::orthographic(Mat3::IDENTITY, 2.0, viewport)
            .unwrap()
            .into(),
        load: ViewLoadOp::Clear(Color::rgb(0.0, 0.0, 1.0)),
    };
    let mut views = ExtractedViews::default();
    views.push(view);
    views.push(ExtractedView {
        id: view.id.subview(1),
        target: RenderTarget::Image(image),
        order: 1,
        load: ViewLoadOp::Clear(Color::rgb(1.0, 0.0, 0.0)),
        ..view
    });
    let mut builder = RenderFrameBuilder::new(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
    );
    builder.add_window(&window, false);
    builder.add_image(RenderImagePacket::new(image, extent).unwrap());
    builder.add_dependency(RenderTargetDependency {
        producer: image,
        consumer: RenderTarget::PrimaryWindow,
    });
    let batch = builder.build().unwrap();
    let mut world = World::new();
    world.insert_resource(PostProcess2d {
        bloom: Some(Bloom2d {
            threshold: 2.0,
            intensity: 0.5,
            radius: 1.0,
        }),
        ..Default::default()
    });
    let format = WgpuImageOutput::FORMAT;
    let target = device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: size(extent),
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let attachment = target.create_view(&Default::default());
    let attachment = [(
        window.id,
        RenderTargetView {
            view: &attachment,
            format,
            extent,
        },
    )];
    renderer
        .passes_mut()
        .register_overlay(
            PassId("test.frame-image"),
            Blit {
                image,
                pipeline: blit_pipeline(device, format),
            },
        )
        .unwrap();

    let cold = renderer.render_frame(&world, &batch, &attachment).unwrap();
    assert_eq!(
        cold.report.work.created_texture_calls, 4,
        "one output and three shared bloom targets"
    );
    let source = cold.images[0].1.native_texture().unwrap();
    let expected = read(device, queue, source, extent);
    assert_eq!(expected[0], [255, 0, 0, 255]);
    assert_eq!(read(device, queue, &target, extent), expected);
    drop(cold);
    let warm = renderer.render_frame(&world, &batch, &attachment).unwrap();
    assert_eq!(warm.report.work.created_buffer_calls, 0);
    assert_eq!(warm.report.work.created_texture_calls, 0);
    assert_eq!(read(device, queue, &target, extent), expected);
}

struct Blit {
    image: Handle<RenderImage2d>,
    pipeline: wgpu::RenderPipeline,
}

impl RenderPass for Blit {
    fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
        if matches!(context.frame.target(), RenderFrameTarget::Image(_)) {
            assert!(context.frame_image(self.image).is_none());
            return Ok(());
        }
        let source = context
            .frame_image(self.image)
            .ok_or(WgpuRenderError::InvalidTarget("missing declared image"))?;
        let binding = context
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &self.pipeline.get_bind_group_layout(0),
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(source),
                }],
            });
        let mut pass =
            context.begin_color_pass("sample previous frame destination", wgpu::LoadOp::Load);
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &binding, &[]);
        pass.draw(0..3, 0..1);
        Ok(())
    }
}

fn blit_pipeline(device: &wgpu::Device, format: wgpu::TextureFormat) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: None,
        source: wgpu::ShaderSource::Wgsl(
            r"
            @group(0) @binding(0) var source: texture_2d<f32>;
            @vertex fn vertex(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
                let positions = array(vec2f(-1., -1.), vec2f(3., -1.), vec2f(-1., 3.));
                return vec4f(positions[i], 0., 1.);
            }
            @fragment fn fragment(@builtin(position) pixel: vec4f) -> @location(0) vec4f {
                return textureLoad(source, vec2i(pixel.xy), 0);
            }
        "
            .into(),
        ),
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: None,
        layout: None,
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vertex"),
            buffers: &[],
            compilation_options: Default::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fragment"),
            compilation_options: Default::default(),
            targets: &[Some(format.into())],
        }),
        primitive: Default::default(),
        depth_stencil: None,
        multisample: Default::default(),
        multiview_mask: None,
        cache: None,
    })
}

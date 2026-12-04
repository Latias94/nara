use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use nara_asset::Handle;

use crate::{
    RenderFrameBuilder, RenderFrameSourceGeneration, RenderTargetDependency,
    gpu::{Bloom2d, begin_color_pass},
};

use super::*;

#[test]
#[ignore = "requires a native WGPU adapter"]
fn invalid_second_target_scratch_is_rejected_before_recording_the_first() {
    #[derive(nara_ecs::Resource)]
    struct ScratchDescriptor(PooledTextureDescriptor);

    struct InvalidScratch(RenderFrameTarget);

    impl RenderPass for InvalidScratch {
        fn scratch_textures(
            &self,
            world: &World,
            frame: &RenderFramePacket,
            _: Extent2d,
            _: wgpu::TextureFormat,
        ) -> Vec<PooledTextureDescriptor> {
            if frame.target() != self.0 {
                return Vec::new();
            }
            vec![world.resource::<ScratchDescriptor>().0]
        }

        fn execute(&mut self, _: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            panic!("invalid scratch must be rejected before recording any overlays");
        }
    }

    let extent = Extent2d::new(8, 8).unwrap();
    let views = ExtractedViews::default();
    let mut builder = RenderFrameBuilder::new(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
    );
    for _ in 0..2 {
        builder.add_image(
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap(),
        );
    }
    let batch = builder.build().unwrap();
    let mut renderer = gpu();
    renderer
        .passes_mut()
        .register_overlay(
            PassId("test.invalid_scratch"),
            InvalidScratch(batch.packets()[1].target()),
        )
        .unwrap();

    let mut world = World::new();
    let target = PooledTextureDescriptor::target(extent, wgpu::TextureFormat::Rgba8Unorm);
    for descriptor in [
        PooledTextureDescriptor {
            format: WgpuImageOutput::FORMAT,
            usage: wgpu::TextureUsages::STORAGE_BINDING,
            ..target
        },
        PooledTextureDescriptor {
            size: wgpu::Extent3d {
                height: 1,
                ..target.size
            },
            dimension: wgpu::TextureDimension::D1,
            view_dimension: Some(wgpu::TextureViewDimension::D1),
            ..target
        },
        PooledTextureDescriptor {
            format: wgpu::TextureFormat::Depth32Float,
            dimension: wgpu::TextureDimension::D3,
            view_dimension: Some(wgpu::TextureViewDimension::D3),
            ..target
        },
    ] {
        world.insert_resource(ScratchDescriptor(descriptor));
        assert!(matches!(
            renderer.render_frame(&world, &batch, &[]),
            Err(WgpuRenderError::InvalidTarget(_))
        ));
        assert_eq!(renderer.texture_cache_stats(), TextureCacheStats::default());
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn busy_two_image_batch_preserves_idle_textures_and_skips_uploads() {
    struct UploadOverlay {
        buffer: wgpu::Buffer,
        descriptors: [PooledTextureDescriptor; 2],
        prepares: Rc<Cell<usize>>,
        prepared: Option<RenderFrameTarget>,
    }

    impl RenderPass for UploadOverlay {
        fn prepare(&mut self, _: &World, frame: &RenderFramePacket) {
            self.prepares.set(self.prepares.get() + 1);
            self.prepared = Some(frame.target());
        }

        fn scratch_textures(
            &self,
            _: &World,
            _: &RenderFramePacket,
            _: Extent2d,
            _: wgpu::TextureFormat,
        ) -> Vec<PooledTextureDescriptor> {
            assert_eq!(self.prepares.get(), 0);
            self.descriptors.to_vec()
        }

        fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            assert_eq!(self.prepared.take(), Some(context.frame.target()));
            context.write_buffer(&self.buffer, 0, &[1, 2, 3, 4]);
            Ok(())
        }
    }

    let extent = Extent2d::new(8, 8).unwrap();
    let views = ExtractedViews::default();
    let mut builder = RenderFrameBuilder::new(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
    );
    for _ in 0..2 {
        builder.add_image(
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap(),
        );
    }
    let batch = builder.build().unwrap();

    let mut renderer = gpu();
    let gpu = renderer.context().clone();
    let device = gpu.device();
    let output = PooledTextureDescriptor::target(extent, WgpuImageOutput::FORMAT);
    let scratch = PooledTextureDescriptor::target(extent, wgpu::TextureFormat::Rgba8Unorm);
    let upload = PooledTextureDescriptor {
        usage: scratch.usage | wgpu::TextureUsages::COPY_DST,
        ..scratch
    };
    let held_descriptor =
        PooledTextureDescriptor::target(Extent2d::new(1, 1).unwrap(), WgpuImageOutput::FORMAT);
    let mut cache_work = WgpuNativeWorkStats::default();
    let mut held: Vec<_> = (0..TextureCache::MAX_ACTIVE - 4)
        .map(|_| {
            renderer
                .resources
                .textures
                .acquire(&gpu, held_descriptor, &mut cache_work)
                .unwrap()
        })
        .collect();
    // Four leases are available. The two outputs, one reusable scratch and two upload
    // scratches need five. The first target could take all three of these idle textures.
    let idle = [output, scratch, upload].map(|descriptor| {
        renderer
            .resources
            .textures
            .acquire(&gpu, descriptor, &mut cache_work)
            .unwrap()
    });
    drop(idle);
    let cache = renderer.texture_cache_stats();
    assert_eq!(cache.idle, 3);

    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("batch upload sentinel"),
        size: 4,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let prepares = Rc::new(Cell::new(0));
    renderer
        .passes_mut()
        .register_overlay(
            PassId("test.upload"),
            UploadOverlay {
                buffer: buffer.clone(),
                descriptors: [scratch, upload],
                prepares: Rc::clone(&prepares),
                prepared: None,
            },
        )
        .unwrap();

    let world = World::new();
    assert!(matches!(
        renderer.render_frame(&world, &batch, &[]),
        Err(WgpuRenderError::TargetsBusy)
    ));
    assert_eq!(renderer.texture_cache_stats(), cache);
    assert_eq!(prepares.get(), 0);
    gpu.queue().submit([]);
    let (mapped, received) = mpsc::channel();
    buffer
        .slice(..)
        .map_async(wgpu::MapMode::Read, move |result| {
            mapped.send(result).unwrap()
        });
    wait(device, None);
    received
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();
    assert_eq!(&*buffer.slice(..).get_mapped_range().unwrap(), &[0; 4]);
    buffer.unmap();

    drop(held.pop().unwrap());
    let retry = renderer.render_frame(&world, &batch, &[]).unwrap();
    assert_eq!(retry.images.len(), 2);
    assert_eq!(prepares.get(), 2);
    assert_eq!(retry.report.work.issued_buffer_write_calls, 2);
    assert_eq!(retry.report.work.created_texture_calls, 2);
    wait(device, Some(retry.report.submission));
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn overlay_scratch_declarations_distinguish_equal_size_targets_before_prepare() {
    #[derive(nara_ecs::Resource)]
    struct ScratchExtent(Extent2d);

    struct TargetScratch {
        prepared: Option<(RenderFrameTarget, Extent2d)>,
        executions: Rc<Cell<usize>>,
    }

    impl RenderPass for TargetScratch {
        fn prepare(&mut self, world: &World, frame: &RenderFramePacket) {
            self.prepared = Some((frame.target(), world.resource::<ScratchExtent>().0));
        }

        fn scratch_textures(
            &self,
            world: &World,
            frame: &RenderFramePacket,
            extent: Extent2d,
            format: wgpu::TextureFormat,
        ) -> Vec<PooledTextureDescriptor> {
            assert!(self.prepared.is_none());
            assert_eq!(extent, frame.target().extent());
            assert_eq!(format, WgpuImageOutput::FORMAT);
            match frame.target() {
                RenderFrameTarget::Image(_) => vec![PooledTextureDescriptor::target(
                    world.resource::<ScratchExtent>().0,
                    format,
                )],
                RenderFrameTarget::Window(_) => Vec::new(),
            }
        }

        fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            let (target, extent) = self.prepared.take().unwrap();
            assert_eq!(target, context.frame.target());
            match target {
                RenderFrameTarget::Image(_) => {
                    let scratch = context.scratch_texture(0)?.target;
                    assert_eq!(scratch.extent, extent);
                    assert_eq!(scratch.format, context.target.format);
                    drop(begin_color_pass(
                        context.encoder,
                        scratch.view,
                        "test overlay scratch",
                        wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    ));
                }
                RenderFrameTarget::Window(_) => {
                    assert!(matches!(
                        context.scratch_texture(0),
                        Err(WgpuRenderError::InvalidTarget(_))
                    ));
                }
            }
            self.executions.set(self.executions.get() + 1);
            Ok(())
        }
    }

    let mut renderer = gpu();
    let extent = Extent2d::new(8, 8).unwrap();
    let format = WgpuImageOutput::FORMAT;
    let window = Window::new(
        "dynamic scratch test",
        WindowResolution::new(extent.width, extent.height),
    );
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let mut views = ExtractedViews::default();
    for target in [
        RenderTarget::Window(window.id),
        RenderTarget::Image(image.image()),
    ] {
        views.push(ExtractedView {
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: Entity::PLACEHOLDER,
            target,
            order: 0,
            viewport,
            mapping: ViewMapping2d::orthographic(Mat3::IDENTITY, 2.0, viewport)
                .unwrap()
                .into(),
            load: ViewLoadOp::Clear(Color::BLACK),
        });
    }
    let mut builder = RenderFrameBuilder::new(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
    );
    builder.add_window(&window, false);
    builder.add_image(image);
    let batch = builder.build().unwrap();

    let texture = renderer
        .context()
        .device()
        .create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: size(extent),
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
    let view = texture.create_view(&Default::default());
    let target = RenderTargetView {
        view: &view,
        extent,
        format,
    };
    let executions = Rc::new(Cell::new(0));
    let overlay = || TargetScratch {
        prepared: None,
        executions: Rc::clone(&executions),
    };
    renderer
        .passes_mut()
        .register_view_overlay(ViewDimension::TwoD, PassId("test.view-scratch"), overlay())
        .unwrap();
    renderer
        .passes_mut()
        .register_overlay(PassId("test.screen-scratch"), overlay())
        .unwrap();

    let mut world = World::new();
    world.insert_resource(ScratchExtent(Extent2d::new(3, 2).unwrap()));
    let output = renderer
        .render_frame(&world, &batch, &[(window.id, target)])
        .unwrap();
    assert_eq!(executions.get(), 4);
    assert_eq!(output.report.work.created_texture_calls, 2);
    wait(renderer.context().device(), Some(output.report.submission));
    renderer.check_errors().unwrap();
}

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
    let recorded_output = Rc::new(RefCell::new(None));
    renderer
        .passes_mut()
        .register_overlay(
            PassId("test.frame-image"),
            Blit {
                image,
                pipeline: blit_pipeline(device, format),
                recorded_output: recorded_output.clone(),
            },
        )
        .unwrap();

    let cold = renderer.render_frame(&world, &batch, &attachment).unwrap();
    let recorded = recorded_output.borrow_mut().take().unwrap();
    assert_eq!(
        recorded.producer().unwrap().ticket(),
        cold.report.ticket.ticket()
    );
    assert_eq!(
        cold.report.work.created_texture_calls, 4,
        "one output and three shared bloom targets"
    );
    let source = cold.images[0].1.native_texture().unwrap();
    let expected = read(device, queue, source, extent);
    assert_eq!(expected[0], [255, 0, 0, 255]);
    assert_eq!(read(device, queue, &target, extent), expected);
    let mut encoder = device.create_command_encoder(&Default::default());
    let destination = target.create_view(&Default::default());
    let pipeline = blit_pipeline(device, format);
    let binding = blit_binding(device, &pipeline, recorded.native_view().unwrap());
    {
        let mut pass = begin_color_pass(
            &mut encoder,
            &destination,
            "external consumer",
            wgpu::LoadOp::Load,
        );
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &binding, &[]);
        pass.draw(0..3, 0..1);
    }
    let consumer = context
        .submit([encoder.finish()], std::slice::from_ref(&recorded))
        .unwrap();
    assert!(consumer.ticket().serial > recorded.producer().unwrap().ticket().serial);
    drop(recorded);
    drop(cold);
    wait(device, None);
    context.poll().unwrap();
    assert_eq!(consumer.status(), crate::gpu::GpuWorkStatus::Complete);
    assert_eq!(read(device, queue, &target, extent), expected);
    let warm = renderer.render_frame(&world, &batch, &attachment).unwrap();
    assert_eq!(warm.report.work.created_buffer_calls, 0);
    assert_eq!(warm.report.work.created_texture_calls, 0);
    assert_eq!(read(device, queue, &target, extent), expected);
}

struct Blit {
    image: Handle<RenderImage2d>,
    pipeline: wgpu::RenderPipeline,
    recorded_output: Rc<RefCell<Option<WgpuImageOutput>>>,
}

impl RenderPass for Blit {
    fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
        if matches!(context.frame.target(), RenderFrameTarget::Image(_)) {
            assert!(context.frame_image(self.image).is_none());
            return Ok(());
        }
        let source = context
            .frame_image_output(self.image)
            .ok_or(WgpuRenderError::InvalidTarget("missing declared image"))?;
        assert!(source.producer().is_none());
        self.recorded_output.replace(Some(source.clone()));
        let binding = blit_binding(
            context.device,
            &self.pipeline,
            source.native_view().unwrap(),
        );
        let mut pass =
            context.begin_color_pass("sample previous frame destination", wgpu::LoadOp::Load);
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &binding, &[]);
        pass.draw(0..3, 0..1);
        Ok(())
    }
}

fn blit_binding(
    device: &wgpu::Device,
    pipeline: &wgpu::RenderPipeline,
    source: &wgpu::TextureView,
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout: &pipeline.get_bind_group_layout(0),
        entries: &[wgpu::BindGroupEntry {
            binding: 0,
            resource: wgpu::BindingResource::TextureView(source),
        }],
    })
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

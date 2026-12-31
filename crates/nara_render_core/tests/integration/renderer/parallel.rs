use super::*;
use nara_render_core::{
    RenderFrameSourceGeneration, ViewPipelineId, build_image_render_frame_packet,
    gpu::{GraphResourceKey, RenderViewPass, ViewPassResources, ViewStepId, begin_color_pass},
};
use nara_render_settings::{RenderThreadingConfig, RenderThreadingMode};

struct CameraDraws(usize);

fn dispatch(tasks: Vec<Box<dyn FnOnce() + Send + '_>>) {
    nara_app::tasks::compute_pool().scope(|scope| {
        for task in tasks.into_iter().rev() {
            scope.spawn(async move { task() });
        }
    });
}

impl RenderViewPass for CameraDraws {
    fn plan(&self, graph: &mut ViewGraph<'_>, view: &ExtractedView) -> Result<(), WgpuRenderError> {
        let previous = graph.scene_color();
        let color = graph.next_version(previous);
        let reads = (view.order != 0).then_some(previous);
        graph.add_pass(
            PassId("test.camera"),
            ViewStepId::new("camera"),
            reads.as_slice(),
            &[color],
        );
        graph.set_scene_color(color);
        Ok(())
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        _: ViewStepId,
        bindings: ViewPassResources<'_>,
    ) -> Result<(), WgpuRenderError> {
        let color = bindings.write(GraphResourceKey::SCENE_COLOR)?.target;
        let pipeline = editor_overlay(context.device, color.format).0;
        let target = color.view.clone();
        let device = context.device.clone();
        let order = view.order;
        let count = self.0;
        bindings.record_view_commands(
            context,
            "test.draws",
            context.frame.views().len(),
            count,
            dispatch,
            move |encoder| {
                let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("nara_test_worker_layout"),
                    entries: &[],
                });
                let _group = nara_render_core::gpu::bind_group(
                    &device,
                    "nara_test_worker_group",
                    &layout,
                    &[],
                );
                let load = if order == 0 {
                    wgpu::LoadOp::Clear(wgpu::Color::BLACK)
                } else {
                    wgpu::LoadOp::Load
                };
                let mut pass = begin_color_pass(encoder, &target, "nara_test_camera", load);
                pass.set_pipeline(&pipeline);
                for i in 0..count {
                    pass.set_scissor_rect(order as u32 * 5 + (i % 4) as u32, (i / 4) as u32, 1, 1);
                    pass.draw(0..3, 0..1);
                }
                Ok(count)
            },
        )
    }
}

fn cameras(renderer: &mut Renderer, world: &mut World, draws: usize) -> RenderInput {
    renderer
        .passes_mut()
        .register_view_pass(ViewPipelineId::RENDER_2D, CameraDraws(draws))
        .unwrap();
    let extent = Extent2d::new(10, 4).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let image = image.with_post_process_mode(nara_render_core::PostProcessMode::Disabled);
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let mut views = ExtractedViews::default();
    for order in 0..2 {
        views.push(ExtractedView {
            view_layers: Default::default(),
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: world.spawn_empty().id(),
            target: RenderTarget::Image(image.image()),
            order,
            viewport,
            mapping: ViewMapping2d::orthographic(Mat3::IDENTITY, 2.0, viewport)
                .unwrap()
                .into(),
            load: if order == 0 {
                ViewLoadOp::Clear(Color::BLACK)
            } else {
                ViewLoadOp::Load
            },
        });
    }
    let packet = build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
        image,
    )
    .unwrap()
    .unwrap();
    RenderInput::capture(world, packet)
}

#[test]
#[ignore = "requires native GPU"]
fn parallel_views_preserve_rgba_and_timestamp_scopes() {
    let mut renderer = gpu();
    let mut world = World::new();
    let input = cameras(&mut renderer, &mut world, 16);
    #[cfg(feature = "gpu-timestamps")]
    {
        let mut config = nara_render_core::gpu::GpuProfilerConfig::default();
        config.scope_profiling = true;
        world.insert_resource(config);
    }
    let mut results = Vec::new();
    for mode in [
        RenderThreadingMode::SingleThreaded,
        RenderThreadingMode::SameFrameParallel,
    ] {
        world.insert_resource(RenderThreadingConfig::new(mode));
        let (output, report) = renderer.render_to_image(&world, &input).unwrap();
        assert_eq!(report.threading_status.effective, mode);
        assert_eq!(
            report.threading_status.parallel_encoders,
            if mode == RenderThreadingMode::SingleThreaded {
                1
            } else {
                2
            }
        );
        renderer.publish_telemetry(&mut world);
        #[cfg(feature = "gpu-resource-stats")]
        assert_eq!(
            world
                .resource::<nara_render_core::gpu::GpuTelemetry>()
                .threading_status,
            report.threading_status
        );
        let gpu = renderer.context();
        let texture = output.native_texture().unwrap();
        assert_eq!(texture.format(), wgpu::TextureFormat::Rgba8UnormSrgb);
        let pixels = read(
            gpu.device(),
            gpu.queue(),
            texture,
            Extent2d::new(10, 4).unwrap(),
        );
        crate::gpu::wait_for_submission(gpu, &report.ticket, Duration::from_secs(5));
        renderer
            .wait_for_pending_timings(Duration::from_secs(5))
            .unwrap();
        #[cfg(not(feature = "gpu-timestamps"))]
        let scopes: Vec<(&str, Option<u16>)> = Vec::new();
        #[cfg(feature = "gpu-timestamps")]
        let mut scopes = Vec::new();
        #[cfg(feature = "gpu-timestamps")]
        if renderer
            .context()
            .device()
            .features()
            .contains(wgpu::Features::TIMESTAMP_QUERY)
        {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let timings = loop {
                if let Some((_, Some(timings))) =
                    renderer.gpu_timings_for_submission(report.ticket.ticket())
                {
                    break timings;
                }
                assert!(std::time::Instant::now() < deadline, "missing GPU timings");
                renderer.poll_gpu().unwrap();
            };
            for scope in timings.scopes().flat() {
                if scope.label == "test.draws" {
                    assert!(scope.gpu_start_offset.is_some());
                    assert!(scope.gpu_duration.is_some());
                }
                scopes.push((scope.label, scope.parent));
            }
            assert_eq!(
                scopes
                    .iter()
                    .filter(|(name, _)| *name == "test.draws")
                    .count(),
                2
            );
        }
        renderer.check_errors().unwrap();
        results.push((pixels, scopes));
    }
    assert_eq!(results[0], results[1]);
    for (i, pixel) in results[0].0.iter().enumerate() {
        assert_eq!(
            *pixel,
            if i % 5 == 4 {
                [0, 0, 0, 255]
            } else {
                [0, 255, 0, 255]
            }
        );
    }
}

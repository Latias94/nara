use super::*;

#[test]
fn late_and_duplicate_frames_keep_their_tickets_without_replacing_latest() {
    let old_source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let new_source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let epoch = GpuEpoch::next().unwrap();
    let target = RenderTarget::Image(crate::RenderImage2d::allocate_handle().unwrap());
    let mut completed = CompletedTimings::default();
    for (serial, source, frame_index, latest_serial) in [
        (1, old_source, 12, 1),
        (2, old_source, 11, 1),
        (3, old_source, 12, 1),
        (4, old_source, 13, 4),
        (5, new_source, 1, 5),
        (6, old_source, u64::MAX, 5),
    ] {
        let ticket = SubmissionTicket { epoch, serial };
        let frame = GpuFrameTiming {
            source,
            frame_index,
            duration: Duration::from_nanos(serial),
        };
        let pass = GpuPassTiming {
            target,
            id: PassId("test.pass"),
            start_offset: Some(Duration::ZERO),
            duration: Some(frame.duration),
        };
        let submitted_at = TraceInstant::now();
        completed.publish(
            ticket,
            CompletedTiming {
                frame,
                passes: Some(GpuPassTimings {
                    frame,
                    passes: Arc::from([pass]),
                    submitted_at,
                    scopes: GpuScopeTimings {
                        scopes: Arc::from([]),
                        empty_scopes: ScopeMask::default(),
                        incomplete_scopes: ScopeMask::default(),
                        frame_index,
                        submitted_at,
                    },
                }),
            },
        );
        assert_eq!(
            completed.latest.as_ref().unwrap().frame.duration,
            Duration::from_nanos(latest_serial)
        );
    }
    for serial in 1..=6 {
        let sample = completed
            .for_submission(SubmissionTicket { epoch, serial })
            .unwrap();
        assert_eq!(sample.frame.duration, Duration::from_nanos(serial));
        assert_eq!(
            sample.passes.as_ref().unwrap().passes[0].duration,
            Some(sample.frame.duration)
        );
    }
    let other_epoch = GpuEpoch::next().unwrap();
    assert!(
        completed
            .for_submission(SubmissionTicket {
                epoch: other_epoch,
                serial: 1,
            })
            .is_none()
    );
}

#[cfg(not(target_family = "wasm"))]
mod native {
    use super::*;
    use crate::{
        Color, Extent2d, ExtractedView, ExtractedViews, RenderFrameBuilder, RenderFrameTarget,
        RenderImage2d, RenderImagePacket, RenderViewId, ViewLoadOp, ViewMapping2d, ViewportRect,
        gpu::{
            RenderInput, RenderPass, RenderPassContext, RenderReport, RenderViewPass, Renderer,
            ViewGraph,
        },
    };
    use nara_ecs::World;
    use std::{cell::Cell, rc::Rc};

    use crate::prepare_tests::gpu::wait_for_submission;

    const PROFILED_PASS: PassId = PassId("test.profiled_view");

    fn try_gpu(features: wgpu::Features) -> Option<GpuContext> {
        use crate::prepare_tests::{
            gpu::{instance_descriptor, request_shared_gpu},
            gpu_fixtures::no_bc_gpu,
        };

        let gpu = if features.is_empty() {
            no_bc_gpu()
        } else {
            request_shared_gpu(instance_descriptor(None), Some(features))?.context()
        };
        let info = gpu.adapter().get_info();
        eprintln!(
            "timing adapter {} ({:?}), features {features:?}",
            info.name, info.backend
        );
        let expected =
            features | (gpu.adapter().features() & wgpu::Features::CORE_FEATURES_AND_LIMITS);
        assert_eq!(gpu.device().features(), expected);
        Some(gpu)
    }

    fn gpu(features: wgpu::Features) -> GpuContext {
        try_gpu(features).expect("adapter supports requested GPU features")
    }

    fn image() -> RenderImagePacket {
        RenderImagePacket::new(
            RenderImage2d::allocate_handle().unwrap(),
            Extent2d::new(8, 8).unwrap(),
        )
        .unwrap()
    }

    fn wait(renderer: &mut Renderer, report: &RenderReport) {
        wait_for_submission(renderer.context(), &report.ticket, Duration::from_secs(5));
        renderer
            .wait_for_pending_timings(Duration::from_secs(5))
            .unwrap();
    }

    #[cfg(not(feature = "gpu-resource-stats"))]
    #[test]
    #[ignore = "requires a native Vulkan timestamp-query adapter"]
    fn timestamp_only_publishes_gpu_samples_without_native_work() {
        if !crate::gpu::device::render_stats_enabled() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--ignored",
                    "timestamp_only_publishes_gpu_samples_without_native_work",
                ])
                .env("NARA_RENDER_STATS", "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let mut renderer = Renderer::new(gpu(wgpu::Features::TIMESTAMP_QUERY));
        let mut world = World::new();
        let mut config = GpuProfilerConfig::default();
        config.pass_profiling = true;
        world.insert_resource(config);
        let source = RenderFrameSourceGeneration::try_acquire().unwrap();
        let views = ExtractedViews::default();
        let target = image();
        for index in 1..=4 {
            let mut builder = RenderFrameBuilder::new(source, index, &views);
            builder.add_image(target);
            let output = renderer
                .render_frame(&world, &builder.build().unwrap(), &[])
                .unwrap();
            wait(&mut renderer, &output.report);
            renderer.publish_telemetry(&mut world);
            let t = world.resource::<crate::gpu::GpuTelemetry>();
            assert!(t.native_work.is_none());
            assert_eq!(t.timing_ticket, Some(output.report.ticket.ticket()));
            assert_eq!(t.frame_timing.unwrap().frame_index, index);
            assert_eq!(
                t.pass_timings.as_ref().unwrap().frame,
                t.frame_timing.unwrap()
            );
        }
    }

    #[test]
    #[ignore = "requires a native WGPU timestamp-query adapter"]
    fn pass_boundary_empty_submission_completes_without_resolve() {
        let context = gpu(wgpu::Features::TIMESTAMP_QUERY);
        let mut profiler = GpuTimestampProfiler::try_new(&context, true).unwrap();
        let views = ExtractedViews::default();
        let source = RenderFrameSourceGeneration::try_acquire().unwrap();
        let mut builder = RenderFrameBuilder::new(source, 1, &views);
        builder.add_image(image());
        let packets = builder.build().unwrap();
        let owner = context.owner().unwrap();
        let mut encoder = context.create_command_encoder("test.empty");
        let mut recording = profiler.begin_recording(&mut encoder, true, true).unwrap();
        let child = recording
            .begin_nested_scope(&mut encoder, GpuScopeKind::Subpass("empty"))
            .unwrap();
        recording.end_scope(&mut encoder, child);
        recording.end_frame(&mut encoder);
        assert_eq!(recording.used_queries(), 0);
        let (submission, _) = context
            .submit_owned(&owner, [encoder.finish()], Vec::new())
            .unwrap();
        profiler.submit_recording(
            recording,
            (&packets.packets()[0], TraceInstant::now()),
            &context,
            &owner,
            &submission,
        );
        drop(owner);
        wait_for_submission(&context, &submission, Duration::from_secs(5));
        let owner = context.owner().unwrap();
        let _ = profiler.collect_with_context(&context, &owner);
        let (frame, passes) = profiler.for_submission(submission.ticket()).unwrap();
        assert_eq!(frame.duration, Duration::ZERO);
        let scopes = passes.unwrap().scopes().flat();
        assert_eq!(scopes[0].gpu_duration, Some(Duration::ZERO));
        assert_eq!(scopes[1].gpu_duration, None);
    }

    struct TestDispatch(wgpu::ComputePipeline, wgpu::BindGroup);

    impl TestDispatch {
        fn new(device: &wgpu::Device) -> Self {
            let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("timing test"),
                source: wgpu::ShaderSource::Wgsl(
                    r"
                    @group(0) @binding(0) var<storage, read_write> values: array<u32>;
                    @compute @workgroup_size(64) fn run(@builtin(local_invocation_index) i: u32) {
                        values[i] = values[i] + i;
                    }"
                    .into(),
                ),
            });
            let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: None,
                layout: None,
                module: &shader,
                entry_point: Some("run"),
                compilation_options: Default::default(),
                cache: None,
            });
            let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: None,
                size: 64 * 4,
                usage: wgpu::BufferUsages::STORAGE,
                mapped_at_creation: false,
            });
            let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &pipeline.get_bind_group_layout(0),
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: buffer.as_entire_binding(),
                }],
            });
            Self(pipeline, group)
        }

        fn run(&self, context: &mut RenderPassContext<'_>) {
            crate::gpu::dispatch_compute(
                context,
                Some("test.dispatch"),
                &self.0,
                &self.1,
                [1, 1, 1],
            );
        }
    }

    struct TimedView {
        dispatch: TestDispatch,
        reject: RenderTarget,
        executed: Rc<Cell<usize>>,
    }

    impl RenderViewPass for TimedView {
        fn plan(
            &self,
            graph: &mut ViewGraph<'_>,
            _view: &ExtractedView,
        ) -> Result<(), WgpuRenderError> {
            let current = graph.scene_color();
            let next = graph.next_version(current);
            graph.add_pass(
                PROFILED_PASS,
                crate::gpu::ViewStepId::new("main"),
                &[current],
                &[next],
            );
            graph.set_scene_color(next);
            Ok(())
        }

        fn record(
            &mut self,
            context: &mut RenderPassContext<'_>,
            view: &ExtractedView,
            _step: crate::gpu::ViewStepId,
            _pass: crate::gpu::ViewPassResources<'_>,
        ) -> Result<(), WgpuRenderError> {
            if view.target == self.reject {
                return context
                    .record_scope("dropped target", |_| Err(WgpuRenderError::TargetsBusy));
            }
            context.record_scope("feature", |scope| {
                let result: Result<(), WgpuRenderError> =
                    scope.record_scope("early error", |inner| {
                        self.dispatch.run(inner);
                        Err(WgpuRenderError::TargetsBusy)
                    });
                assert!(matches!(result, Err(WgpuRenderError::TargetsBusy)));
                for _ in 0..MAX_PROFILED_SCOPES {
                    scope.record_scope("sibling", |_| self.executed.set(self.executed.get() + 1));
                }
            });
            Ok(())
        }
    }

    fn nested_timing(features: wgpu::Features) {
        let gpu = if features.contains(wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS) {
            let Some(gpu) = try_gpu(features) else {
                eprintln!("skipping encoder-timestamp test: adapter lacks {features:?}");
                return;
            };
            gpu
        } else {
            gpu(features)
        };
        let dispatch = TestDispatch::new(gpu.device());
        let mut renderer = Renderer::new(gpu);
        let mut world = World::new();
        let mut config = GpuProfilerConfig::default();
        config.scope_profiling = true;
        world.insert_resource(config);
        let source = RenderFrameSourceGeneration::try_acquire().unwrap();
        let rejected = image();
        let accepted = image();
        let target = RenderTarget::Image(accepted.image());
        let view_id = RenderViewId::try_acquire().unwrap();
        let viewport = ViewportRect::from_extent(accepted.extent()).unwrap();
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            view_layers: Default::default(),
            id: view_id,
            target,
            viewport,
            mapping: ViewMapping2d::orthographic(nara_core::Mat3::IDENTITY, 2.0, viewport)
                .unwrap()
                .into(),
            load: ViewLoadOp::Clear(Color::BLACK),
            camera_entity: nara_ecs::Entity::PLACEHOLDER,
            order: 0,
        });
        let mut rejected_view = views.as_slice()[0];
        rejected_view.id = RenderViewId::try_acquire().unwrap();
        rejected_view.target = RenderTarget::Image(rejected.image());
        views.push(rejected_view);
        let mut frame = RenderFrameBuilder::new(source, 1, &views);
        frame.add_image(rejected);
        frame.add_image(accepted);
        let frame = frame.build().unwrap();
        assert_eq!(
            frame.packets()[0].target(),
            RenderFrameTarget::Image(rejected)
        );
        let executed = Rc::new(Cell::new(0));
        renderer
            .passes_mut()
            .register_view_pass(
                crate::ViewPipelineId::RENDER_2D,
                TimedView {
                    dispatch,
                    reject: rejected_view.target,
                    executed: Rc::clone(&executed),
                },
            )
            .unwrap();

        let recorder = ChromeTraceRecorder::default();
        let output = renderer.render_frame(&world, &frame, &[]).unwrap();
        assert_eq!(output.images.len(), 1);
        assert_eq!(executed.get(), MAX_PROFILED_SCOPES);
        wait(&mut renderer, &output.report);
        let timings = renderer.latest_gpu_pass_timings().unwrap();
        assert_eq!(timings.frame.source, source);
        assert_eq!(timings.frame.frame_index, 1);
        let scopes = renderer.latest_gpu_scope_timings().unwrap();
        assert_eq!(scopes.flat().len(), MAX_PROFILED_SCOPES);
        let frame = scopes.root().unwrap();
        let [image] = scopes.children(frame.index).collect::<Vec<_>>()[..] else {
            panic!("expected one recorded target")
        };
        assert_eq!(image.kind, GpuScopeKind::Target(target));
        let view = scopes
            .children(image.index)
            .find(|scope| scope.kind == GpuScopeKind::View(view_id))
            .unwrap();
        let pass = scopes
            .children(view.index)
            .find(|scope| scope.kind == GpuScopeKind::Pass(PROFILED_PASS))
            .unwrap();
        let feature = scopes.children(pass.index).next().unwrap();
        let early = scopes.children(feature.index).next().unwrap();
        assert_eq!(feature.label, "feature");
        assert_eq!(early.label, "early error");
        assert_eq!(early.depth, 5);
        assert!(
            scopes
                .children(feature.index)
                .skip(1)
                .all(|scope| scope.label == "sibling")
        );
        assert_eq!(frame.gpu_duration, Some(timings.frame.duration));
        assert_eq!(
            timings.passes.iter().map(|p| p.id).collect::<Vec<_>>(),
            output.report.pass_ids(RenderFrameTarget::Image(accepted))
        );
        let spans = scopes.to_trace_spans(&recorder);
        if features.contains(wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS) {
            assert_eq!(spans.len(), MAX_PROFILED_SCOPES);
        } else {
            assert!(
                scopes
                    .children(feature.index)
                    .skip(1)
                    .all(|s| s.gpu_start_offset.is_none() && s.gpu_duration.is_none())
            );
            assert_eq!(
                spans.len(),
                scopes
                    .flat()
                    .iter()
                    .filter(|s| s.gpu_duration.is_some())
                    .count()
            );
        }
        for child in [image, view, pass, feature, early] {
            let parent = &scopes.flat()[usize::from(child.parent.unwrap())];
            let start = child.gpu_start_offset.unwrap();
            let end = start + child.gpu_duration.unwrap();
            assert!(start >= parent.gpu_start_offset.unwrap());
            assert!(end <= parent.gpu_start_offset.unwrap() + parent.gpu_duration.unwrap());
            assert!(end <= timings.frame.duration);
        }
        let event = spans.iter().find(|e| e.scope_index == early.index).unwrap();
        assert_eq!(event.parent, Some(feature.index));
        assert_eq!(event.depth, early.depth);
        assert_eq!(event.cpu_start_us, recorder.timestamp_us(early.cpu_start));
        let parent = spans
            .iter()
            .find(|e| e.scope_index == feature.index)
            .unwrap();
        assert!(event.start_us >= parent.start_us);
        assert!(event.start_us + event.duration_us <= parent.start_us + parent.duration_us);
        assert!(early.cpu_start >= feature.cpu_start);
        assert!(early.cpu_start + early.cpu_duration <= feature.cpu_start + feature.cpu_duration);
    }

    #[test]
    #[ignore = "requires native WGPU encoder timestamps"]
    fn nested_scopes_keep_gpu_and_cpu_pairs_after_early_errors_and_saturation() {
        nested_timing(
            wgpu::Features::TIMESTAMP_QUERY | wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS,
        );
    }

    #[test]
    #[ignore = "requires a native WGPU timestamp-query adapter"]
    fn nested_scopes_resolve_with_pass_boundary_timestamps_only() {
        nested_timing(wgpu::Features::TIMESTAMP_QUERY);
    }

    #[test]
    #[ignore = "requires a native WGPU timestamp-query adapter"]
    fn pass_boundary_timestamps_report_nonzero_gpu_duration_on_hardware() {
        let gpu = gpu(wgpu::Features::TIMESTAMP_QUERY);
        let is_cpu = gpu.adapter().get_info().device_type == wgpu::DeviceType::Cpu;
        let dispatch = TestDispatch::new(gpu.device());
        let mut renderer = Renderer::new(gpu);
        let mut world = World::new();
        let mut config = GpuProfilerConfig::default();
        config.pass_profiling = true;
        world.insert_resource(config);
        let source = RenderFrameSourceGeneration::try_acquire().unwrap();
        let target_image = RenderImagePacket::new(
            RenderImage2d::allocate_handle().unwrap(),
            Extent2d::new(128, 128).unwrap(),
        )
        .unwrap();
        let target = RenderTarget::Image(target_image.image());
        let view_id = RenderViewId::try_acquire().unwrap();
        let viewport = ViewportRect::from_extent(target_image.extent()).unwrap();
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            view_layers: Default::default(),
            id: view_id,
            target,
            viewport,
            mapping: ViewMapping2d::orthographic(nara_core::Mat3::IDENTITY, 2.0, viewport)
                .unwrap()
                .into(),
            load: ViewLoadOp::Clear(Color::BLACK),
            camera_entity: nara_ecs::Entity::PLACEHOLDER,
            order: 0,
        });
        let mut frame = RenderFrameBuilder::new(source, 1, &views);
        frame.add_image(target_image);
        let frame = frame.build().unwrap();
        renderer
            .passes_mut()
            .register_view_pass(
                crate::ViewPipelineId::RENDER_2D,
                TimedView {
                    dispatch,
                    reject: RenderTarget::PrimaryWindow,
                    executed: Rc::new(Cell::new(0)),
                },
            )
            .unwrap();
        let output = renderer.render_frame(&world, &frame, &[]).unwrap();
        wait(&mut renderer, &output.report);
        let timings = renderer.latest_gpu_pass_timings().unwrap();
        let pass = timings
            .passes
            .iter()
            .find(|pass| pass.id == PROFILED_PASS)
            .unwrap();
        if !is_cpu {
            assert!(
                !timings.frame.duration.is_zero(),
                "expected non-zero hardware GPU frame duration, got {:?}",
                timings.frame.duration
            );
            assert!(
                pass.duration.is_some_and(|duration| !duration.is_zero()),
                "expected non-zero hardware GPU pass duration, got {:?}",
                pass.duration
            );
        }
    }

    #[test]
    #[ignore = "requires a native WGPU timestamp-query adapter"]
    fn pass_boundary_timestamps_stay_monotonic_across_repeated_frames() {
        let gpu = gpu(wgpu::Features::TIMESTAMP_QUERY);
        let is_cpu = gpu.adapter().get_info().device_type == wgpu::DeviceType::Cpu;
        let dispatch = TestDispatch::new(gpu.device());
        let mut renderer = Renderer::new(gpu);
        let mut world = World::new();
        let mut config = GpuProfilerConfig::default();
        config.scope_profiling = true;
        world.insert_resource(config);
        let source = RenderFrameSourceGeneration::try_acquire().unwrap();
        let target_image = RenderImagePacket::new(
            RenderImage2d::allocate_handle().unwrap(),
            Extent2d::new(128, 128).unwrap(),
        )
        .unwrap();
        let target = RenderTarget::Image(target_image.image());
        let view_id = RenderViewId::try_acquire().unwrap();
        let viewport = ViewportRect::from_extent(target_image.extent()).unwrap();
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            view_layers: Default::default(),
            id: view_id,
            target,
            viewport,
            mapping: ViewMapping2d::orthographic(nara_core::Mat3::IDENTITY, 2.0, viewport)
                .unwrap()
                .into(),
            load: ViewLoadOp::Clear(Color::BLACK),
            camera_entity: nara_ecs::Entity::PLACEHOLDER,
            order: 0,
        });
        struct HeavyScopes(TestDispatch);
        impl RenderViewPass for HeavyScopes {
            fn plan(
                &self,
                graph: &mut ViewGraph<'_>,
                _view: &ExtractedView,
            ) -> Result<(), WgpuRenderError> {
                let current = graph.scene_color();
                let next = graph.next_version(current);
                graph.add_pass(
                    PROFILED_PASS,
                    crate::gpu::ViewStepId::new("main"),
                    &[current],
                    &[next],
                );
                graph.set_scene_color(next);
                Ok(())
            }
            fn record(
                &mut self,
                context: &mut RenderPassContext<'_>,
                _view: &ExtractedView,
                _step: crate::gpu::ViewStepId,
                _pass: crate::gpu::ViewPassResources<'_>,
            ) -> Result<(), WgpuRenderError> {
                for _ in 0..64 {
                    context.record_scope("subpass", |inner| {
                        self.0.run(inner);
                    });
                }
                Ok(())
            }
        }
        renderer
            .passes_mut()
            .register_view_pass(crate::ViewPipelineId::RENDER_2D, HeavyScopes(dispatch))
            .unwrap();
        for frame_index in 1..=32 {
            let mut frame = RenderFrameBuilder::new(source, frame_index, &views);
            frame.add_image(target_image);
            let frame = frame.build().unwrap();
            let output = renderer.render_frame(&world, &frame, &[]).unwrap();
            wait(&mut renderer, &output.report);
            let (frame_timing, passes) = renderer
                .gpu_timings_for_submission(output.report.ticket.ticket())
                .unwrap_or_else(|| panic!("frame {frame_index}: missing GPU timing"));
            let passes = passes.expect("missing pass timings");
            let scopes = passes.scopes().flat();
            assert_eq!(scopes[0].gpu_duration, Some(frame_timing.duration));
            assert_eq!(
                scopes
                    .iter()
                    .filter(|s| s.label == "subpass" && s.gpu_duration.is_some())
                    .count(),
                64
            );
            for scope in scopes {
                if let Some((start, duration)) = scope.gpu_start_offset.zip(scope.gpu_duration) {
                    assert!(start + duration <= frame_timing.duration);
                    if let Some(parent) = scope.parent {
                        let parent = &scopes[usize::from(parent)];
                        let offset = parent.gpu_start_offset.unwrap();
                        assert!(
                            offset <= start
                                && start + duration <= offset + parent.gpu_duration.unwrap()
                        );
                    }
                }
            }
            if !is_cpu {
                assert!(
                    !frame_timing.duration.is_zero(),
                    "frame {frame_index}: zero GPU duration"
                );
                assert!(
                    passes
                        .passes
                        .iter()
                        .any(|p| p.id == PROFILED_PASS && p.duration.is_some_and(|d| !d.is_zero())),
                    "frame {frame_index}: zero profiled pass duration"
                );
            }
        }
    }

    struct CounterPass {
        pipeline: wgpu::ComputePipeline,
        groups: Vec<(wgpu::Buffer, wgpu::BindGroup)>,
    }

    impl RenderPass for CounterPass {
        fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            let Some(buffer) = context.gpu_counter_buffer().cloned() else {
                return Ok(());
            };
            let group = if let Some((_, group)) = self
                .groups
                .iter()
                .find(|(candidate, _)| candidate == &buffer)
            {
                group
            } else {
                let group = context
                    .device
                    .create_bind_group(&wgpu::BindGroupDescriptor {
                        label: None,
                        layout: &self.pipeline.get_bind_group_layout(0),
                        entries: &[wgpu::BindGroupEntry {
                            binding: 0,
                            resource: buffer.as_entire_binding(),
                        }],
                    });
                self.groups.push((buffer, group));
                &self.groups.last().unwrap().1
            };
            let count = context.frame.frame_index() as u32;
            let mut compute = context.begin_compute_pass(&Default::default());
            compute.set_pipeline(&self.pipeline);
            compute.set_bind_group(0, group, &[]);
            compute.dispatch_workgroups(count, 1, 1);
            Ok(())
        }
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn counter_pool_reuses_three_slots_across_eight_allocation_free_frames() {
        let context = gpu(wgpu::Features::empty());
        let device = context.device();
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: None,
            source: wgpu::ShaderSource::Wgsl(
                r"
                @group(0) @binding(0) var<storage, read_write> counters: array<atomic<u32>>;
                @compute @workgroup_size(1) fn run(@builtin(global_invocation_id) id: vec3u) {
                    atomicAdd(&counters[0], 1u);
                    atomicAdd(&counters[127], id.x);
                }
            "
                .into(),
            ),
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: None,
            layout: None,
            module: &shader,
            entry_point: Some("run"),
            compilation_options: Default::default(),
            cache: None,
        });
        let mut renderer = Renderer::new(context);
        let mut config = GpuProfilerConfig::default();
        let one = NonZeroU32::MIN;
        let count = NonZeroU32::new(GPU_COUNTER_COUNT as u32 - 1).unwrap();
        let invocations = config.reserve_gpu_counters("invocations", one).unwrap();
        let sums = config.reserve_gpu_counters("sums", count).unwrap();
        assert_eq!(invocations.indices(), 0..1);
        assert_eq!(sums.indices(), 1..GPU_COUNTER_COUNT as u32);
        assert_eq!(
            config.reserve_gpu_counters("invocations", one).unwrap(),
            invocations
        );
        assert!(matches!(
            config.reserve_gpu_counters("invocations", count),
            Err(GpuCounterReservationError::SizeMismatch { existing: 1, .. })
        ));
        assert!(matches!(
            config.reserve_gpu_counters("another", one),
            Err(GpuCounterReservationError::Capacity { remaining: 0, .. })
        ));
        renderer
            .passes_mut()
            .register_overlay(
                PassId("test.counters"),
                CounterPass {
                    pipeline,
                    groups: Vec::new(),
                },
            )
            .unwrap();
        let mut world = World::new();
        world.insert_resource(config);
        let source = RenderFrameSourceGeneration::try_acquire().unwrap();
        let image = image();
        let views = ExtractedViews::default();
        let mut tickets = Vec::new();
        for frame in 1..=9 {
            let mut builder = RenderFrameBuilder::new(source, frame, &views);
            builder.add_image(image);
            let frame_packets = builder.build().unwrap();
            let input = RenderInput::capture(&world, frame_packets.packets()[0].clone());
            let (_, report) = renderer.render_to_image(&world, &input).unwrap();
            let ticket = report.ticket.ticket();
            assert!(renderer.gpu_counters_for_submission(ticket).is_none());
            if frame == 1 {
                assert_eq!(report.work.created_buffer_calls, (SLOT_COUNT * 2) as u64);
            } else {
                assert_eq!(report.work.created_buffer_calls, 0);
                assert_eq!(report.work.created_texture_calls, 0);
            }
            wait(&mut renderer, &report);
            let values = renderer.gpu_counters_for_submission(ticket).unwrap();
            assert_eq!(values.len(), Renderer::GPU_COUNTER_COUNT);
            assert_eq!(values[0], frame as u32);
            assert_eq!(values[values.len() - 1], (frame * (frame - 1) / 2) as u32);
            assert!(values[1..values.len() - 1].iter().all(|&value| value == 0));
            renderer.publish_telemetry(&mut world);
            let telemetry = world.resource::<crate::gpu::GpuTelemetry>();
            let sample = telemetry.counters.as_ref().unwrap();
            assert_eq!(sample.ticket, ticket);
            assert_eq!(sample.read(invocations), &[frame as u32]);
            tickets.push(ticket);
        }
        let (expired, retained) = tickets.split_at(tickets.len() - SLOT_COUNT);
        assert!(
            expired
                .iter()
                .all(|&ticket| renderer.gpu_counters_for_submission(ticket).is_none())
        );
        assert!(
            retained
                .iter()
                .all(|&ticket| renderer.gpu_counters_for_submission(ticket).is_some())
        );
        let stale = SubmissionTicket {
            epoch: GpuEpoch::next().unwrap(),
            serial: retained[0].serial,
        };
        assert!(renderer.gpu_counters_for_submission(stale).is_none());
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn counter_pool_skips_busy_slots_until_the_owner_collects_readbacks() {
        let context = gpu(wgpu::Features::empty());
        let epoch = context.epoch();
        let mut pool = GpuCounterPool::new(&context).unwrap();
        let owner = context.owner().unwrap();
        let mut submissions = Vec::new();
        for _ in 0..SLOT_COUNT {
            let mut recording = pool.begin(epoch).unwrap();
            let mut encoder = context.device().create_command_encoder(&Default::default());
            recording.buffer(&mut encoder);
            pool.resolve(&recording, &mut encoder);
            let (submission, _) = context
                .submit_owned(&owner, [encoder.finish()], Vec::new())
                .unwrap();
            pool.submit(recording, &context, &owner, &submission);
            submissions.push(submission);
        }
        assert!(pool.begin(epoch).is_none());
        drop(owner);
        wait_for_submission(
            &context,
            submissions.last().unwrap(),
            Duration::from_secs(5),
        );
        pool.collect(epoch);
        for submission in submissions {
            assert_eq!(
                pool.for_submission(submission.ticket()).unwrap(),
                &[0; GPU_COUNTER_COUNT]
            );
        }
        assert!(pool.begin(GpuEpoch::next().unwrap()).is_none());
        assert!(pool.begin(epoch).is_some());
    }
}

#[test]
fn completed_timing_history_is_bounded_and_keeps_the_latest_frame() {
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let epoch = GpuEpoch::next().unwrap();
    let mut completed = CompletedTimings::default();
    let count = COMPLETED_TIMING_LIMIT as u64 + 1;
    for serial in 1..=count {
        completed.publish(
            SubmissionTicket { epoch, serial },
            CompletedTiming {
                frame: GpuFrameTiming {
                    source,
                    frame_index: count - serial,
                    duration: Duration::from_nanos(serial),
                },
                passes: None,
            },
        );
    }

    assert_eq!(completed.recent.len(), COMPLETED_TIMING_LIMIT);
    assert!(
        completed
            .for_submission(SubmissionTicket { epoch, serial: 1 })
            .is_none()
    );
    for serial in 2..=count {
        let sample = completed
            .for_submission(SubmissionTicket { epoch, serial })
            .unwrap();
        assert_eq!(sample.frame.duration, Duration::from_nanos(serial));
    }
    assert_eq!(completed.latest.unwrap().frame.frame_index, count - 1);
}

#[test]
fn continuous_gpu_lag_and_timestamp_only_publish_completed_tickets() {
    let epoch = GpuEpoch::next().unwrap();
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let ticket = |serial| SubmissionTicket { epoch, serial };
    for lag in 1..=3 {
        let mut c = CompletedTimings::default();
        let mut telemetry = crate::gpu::GpuTelemetry::default();
        for serial in 1..=32 {
            let frame = GpuFrameTiming {
                source,
                frame_index: 1,
                duration: Duration::from_nanos(serial),
            };
            c.publish(
                ticket(serial),
                CompletedTiming {
                    frame,
                    passes: Some(GpuPassTimings {
                        frame,
                        passes: Arc::from([]),
                        submitted_at: TraceInstant::now(),
                        scopes: GpuScopeTimings {
                            scopes: Arc::from([]),
                            empty_scopes: ScopeMask::default(),
                            incomplete_scopes: ScopeMask::default(),
                            frame_index: frame.frame_index,
                            submitted_at: TraceInstant::now(),
                        },
                    }),
                },
            );
            for native in [true, false] {
                telemetry.native_work = native.then(|| (ticket(serial + lag), Default::default()));
                telemetry.publish_completed(
                    c.latest_submission(),
                    Some(GpuCounterSample {
                        ticket: ticket(serial),
                        values: [0; GPU_COUNTER_COUNT],
                    }),
                );
                assert_eq!(telemetry.timing_ticket, Some(ticket(serial)));
                assert_eq!(telemetry.frame_timing, Some(frame));
                assert_eq!(telemetry.pass_timings.as_ref().unwrap().frame, frame);
                assert_eq!(telemetry.counters.as_ref().unwrap().ticket, ticket(serial));
                assert_eq!(
                    telemetry.native_work.map(|w| w.0),
                    native.then(|| ticket(serial + lag))
                );
            }
        }
    }
}

#[cfg(feature = "gpu-resource-stats")]
#[test]
fn dropped_and_invalid_children_only_invalidate_their_own_parent() {
    let now = TraceInstant::now();
    let scope = |index, parent, dropped_children, gpu_duration| GpuTimingScope {
        index,
        parent,
        dropped_children,
        depth: 0,
        kind: GpuScopeKind::Frame,
        label: "test",
        target: None,
        cpu_start: now,
        cpu_duration: Duration::ZERO,
        gpu_start_offset: Some(Duration::ZERO),
        gpu_duration,
    };
    let sample = GpuScopeTimings {
        frame_index: 7,
        submitted_at: now,
        empty_scopes: ScopeMask::default(),
        incomplete_scopes: ScopeMask::default(),
        scopes: Arc::from([
            scope(0, None, 0, Some(Duration::from_nanos(100))),
            scope(1, Some(0), 1, Some(Duration::from_nanos(10))),
            scope(2, Some(0), 0, Some(Duration::from_nanos(25))),
            scope(3, Some(2), 0, None),
        ]),
    };
    let tree = sample.pass_tree(
        Default::default(),
        nara_telemetry::SubmissionTicket {
            epoch: 1,
            serial: 7,
        },
        nara_telemetry::Measurement::Measured(100),
    );
    assert!(!tree.complete);
    assert_eq!(tree.dropped_scopes, 1);
    assert_eq!(tree.exclusive_ns(1), None);
    assert_eq!(tree.exclusive_ns(2), None);
    assert_eq!(tree.exclusive_ns(0), Some(75));
}

fn scope_tree(parents: &[Option<u16>]) -> Vec<GpuTimingScope> {
    let mut scopes: Vec<GpuTimingScope> = Vec::new();
    for &parent in parents {
        scopes.push(GpuTimingScope {
            index: scopes.len() as u16,
            parent,
            dropped_children: 0,
            depth: parent.map_or(0, |i| scopes[usize::from(i)].depth + 1),
            kind: if parent.is_none() {
                GpuScopeKind::Frame
            } else {
                GpuScopeKind::Subpass("test")
            },
            label: "test",
            target: None,
            cpu_start: TraceInstant::now(),
            cpu_duration: Duration::ZERO,
            gpu_start_offset: None,
            gpu_duration: None,
        });
    }
    scopes
}

fn ticks(pairs: &[(u64, u64)]) -> Vec<u8> {
    pairs
        .iter()
        .flat_map(|&(a, b)| [a, b])
        .flat_map(u64::to_ne_bytes)
        .collect()
}

fn samples(owners: &[u16]) -> Vec<PassSample> {
    owners
        .iter()
        .enumerate()
        .map(|(i, &scope)| PassSample {
            scope: Some(scope),
            pass_index: i as u32,
        })
        .collect()
}

#[test]
fn dropped_pass_marks_all_ancestors_incomplete_but_not_siblings() {
    let mut scopes = scope_tree(&[None, Some(0), Some(1), Some(0)]);
    scopes[2].dropped_children = 1;
    let rolled = roll_up_passes(
        &ticks(&[(10, 20), (30, 40)]),
        &samples(&[2, 3]),
        &mut scopes,
        &mut TickFloor::Unseen,
        1.0,
    )
    .unwrap();
    for scope in &scopes {
        assert_eq!(
            rolled.incomplete_scopes.contains(scope.index),
            scope.index != 3
        );
    }
}

#[test]
fn full_scope_budget_keeps_pass_presence_and_failures_in_separate_words() {
    assert_eq!(MAX_PROFILED_SCOPES, 256);
    let mut parents = [Some(0); MAX_PROFILED_SCOPES];
    parents[0] = None;
    parents[255] = Some(128);
    let mut scopes = scope_tree(&parents);
    let rolled = roll_up_passes(
        &ticks(&[(10, 20), (20, 30), (u64::MAX, 40)]),
        &samples(&[127, 128, 255]),
        &mut scopes,
        &mut TickFloor::Unseen,
        1.0,
    )
    .unwrap();
    for i in 0..256 {
        assert_eq!(
            rolled.empty_scopes.contains(i),
            !matches!(i, 0 | 127 | 128 | 255)
        );
        assert_eq!(
            rolled.incomplete_scopes.contains(i),
            matches!(i, 0 | 128 | 255)
        );
    }
    assert_eq!(scopes[127].gpu_duration, Some(Duration::from_nanos(10)));
    assert_eq!(scopes[128].gpu_duration, Some(Duration::from_nanos(10)));
    assert_eq!(scopes[255].gpu_duration, None);
}

#[cfg(feature = "render-diagnostics")]
#[test]
fn filtering_targets_remaps_upper_word_flags_and_parent_indices() {
    let mut parents = [Some(0); MAX_PROFILED_SCOPES];
    parents[0] = None;
    parents[255] = Some(128);
    let mut scopes = scope_tree(&parents);
    for scope in &mut scopes[1..128] {
        scope.target = Some(RenderTarget::PrimaryWindow);
    }
    let mut empty_scopes = ScopeMask::default();
    empty_scopes.insert(129);
    let mut incomplete_scopes = ScopeMask::default();
    incomplete_scopes.insert(128);
    incomplete_scopes.insert(255);
    let submitted_at = TraceInstant::now();
    let mut timings = GpuPassTimings {
        frame: GpuFrameTiming {
            source: RenderFrameSourceGeneration::try_acquire().unwrap(),
            frame_index: 1,
            duration: Duration::ZERO,
        },
        passes: Arc::from([]),
        submitted_at,
        scopes: GpuScopeTimings {
            scopes: scopes.into(),
            empty_scopes,
            incomplete_scopes,
            frame_index: 1,
            submitted_at,
        },
    };
    timings.retain_targets(|target| target != RenderTarget::PrimaryWindow);
    assert_eq!(timings.scopes.flat().len(), 129);
    assert_eq!(timings.scopes.flat()[128].parent, Some(1));
    assert_eq!(timings.scopes.empty_scopes, ScopeMask([1 << 2, 0]));
    assert_eq!(timings.scopes.incomplete_scopes, ScopeMask([1 << 1, 1]));
}

#[test]
fn pass_boundary_rollup_includes_gaps_direct_passes_and_grandchildren() {
    let mut scopes = scope_tree(&[None, Some(0), Some(1), Some(2), Some(1), Some(0)]);
    let mut floor = TickFloor::Unseen;
    let rolled = roll_up_passes(
        &ticks(&[(20, 24), (10, 12), (40, 55), (80, 90)]),
        &samples(&[2, 1, 3, 5]),
        &mut scopes,
        &mut floor,
        1.0,
    )
    .unwrap();
    assert_eq!(floor, TickFloor::Monotonic(90));
    assert_eq!(rolled.duration, Duration::from_nanos(80));
    assert_eq!(rolled.empty_scopes, ScopeMask([1 << 4, 0]));
    assert_eq!(rolled.incomplete_scopes, ScopeMask::default());
    for (i, start, len) in [
        (0, 0, 80),
        (1, 0, 45),
        (2, 10, 35),
        (3, 30, 15),
        (5, 70, 10),
    ] {
        assert_eq!(
            scopes[i].gpu_start_offset,
            Some(Duration::from_nanos(start))
        );
        assert_eq!(scopes[i].gpu_duration, Some(Duration::from_nanos(len)));
    }
    assert_eq!(
        (scopes[4].gpu_start_offset, scopes[4].gpu_duration),
        (None, None)
    );
    #[cfg(feature = "gpu-resource-stats")]
    {
        let timings = GpuScopeTimings {
            scopes: scopes.into(),
            empty_scopes: rolled.empty_scopes,
            incomplete_scopes: rolled.incomplete_scopes,
            frame_index: 1,
            submitted_at: TraceInstant::now(),
        };
        let tree = timings.pass_tree(
            Default::default(),
            nara_telemetry::SubmissionTicket {
                epoch: 1,
                serial: 1,
            },
            nara_telemetry::Measurement::Measured(80),
        );
        // Empty 0-pass scope 4 must not pollute parent 1 or tree.complete.
        assert!(tree.complete);
        assert_eq!(tree.exclusive_ns(1), Some(10));
        assert_eq!(tree.exclusive_ns(0), Some(25));
    }
}

#[test]
fn pass_boundary_rounds_shared_endpoints_at_24_mhz() {
    let mut scopes = scope_tree(&[None, Some(0), Some(1)]);
    let period = 1e9 / 24e6;
    let rolled = roll_up_passes(
        &ticks(&[(100, 101), (101, 102)]),
        &samples(&[1, 2]),
        &mut scopes,
        &mut TickFloor::Unseen,
        period,
    )
    .unwrap();
    let duration = rolled.duration;
    assert_eq!(duration, Duration::from_nanos(83));
    assert_eq!(scopes[2].gpu_start_offset, Some(Duration::from_nanos(42)));
    assert_eq!(scopes[2].gpu_duration, Some(Duration::from_nanos(41)));
    for scope in &scopes {
        assert_eq!(
            scope.gpu_start_offset.unwrap() + scope.gpu_duration.unwrap(),
            duration
        );
    }
}

#[test]
fn pass_boundary_filters_invalid_pairs_and_preserves_the_floor_on_total_failure() {
    let mut floor = TickFloor::Unseen;
    let mut scopes = scope_tree(&[None, Some(0), Some(0)]);
    let invalid = [
        (u64::MAX, 33),
        (12, u64::MAX),
        (12, 11),
        (u64::MAX, u64::MAX),
    ];
    let mut data = ticks(&invalid);
    data.extend(ticks(&[(10, 13)]));
    let rolled = roll_up_passes(
        &data,
        &samples(&[1, 1, 1, 1, 2]),
        &mut scopes,
        &mut floor,
        1.0,
    )
    .unwrap();
    assert_eq!(rolled.duration, Duration::from_nanos(3));
    assert!(rolled.incomplete_scopes.contains(1));
    assert!(rolled.incomplete_scopes.contains(0));
    assert_eq!(scopes[1].gpu_duration, None);
    assert_eq!(scopes[2].gpu_duration, Some(Duration::from_nanos(3)));
    assert_eq!(
        roll_up_passes(
            &ticks(&invalid),
            &samples(&[1; 4]),
            &mut scopes,
            &mut floor,
            1.0
        ),
        None
    );
    assert_eq!(floor, TickFloor::Monotonic(13));
}

#[test]
fn pass_boundary_rejects_stale_slot_samples_but_keeps_zero_ticks_and_wraps() {
    let mut floor = TickFloor::Unseen;
    let owners = samples(&[1, 2, 3]);
    for (pairs, expected, expected_duration) in [
        ([(0, 0); 3], [Some(0), Some(0), Some(0)], Some(0)),
        ([(2, 7), (7, 7), (0, 0)], [Some(5), Some(0), None], Some(5)),
        // Stale (7, 7) on all-elided reuse must be rejected once floor is Monotonic(7).
        ([(2, 7), (7, 7), (0, 0)], [None, None, None], None),
        // Fresh pass starting on exact floor tick (7, 8) is kept alongside (9, 10).
        ([(2, 7), (7, 8), (9, 10)], [None, Some(1), Some(1)], Some(3)),
        ([(2, 7), (7, 8), (9, 10)], [None, None, None], None),
    ] {
        let mut scopes = scope_tree(&[None, Some(0), Some(0), Some(0)]);
        let rolled = roll_up_passes(&ticks(&pairs), &owners, &mut scopes, &mut floor, 1.0);
        assert_eq!(
            rolled.map(|r| r.duration),
            expected_duration.map(Duration::from_nanos)
        );
        for (s, len) in scopes[1..].iter().zip(expected) {
            assert_eq!(s.gpu_duration, len.map(Duration::from_nanos));
        }
    }
    // Multi-sample wrap across u64::MAX -> 0 (including a stale sample at floor and a pass spanning wrap).
    let mut wrap_floor = TickFloor::Monotonic(u64::MAX - 3);
    let mut wrap_scopes = scope_tree(&[None, Some(0), Some(0), Some(0)]);
    let rolled = roll_up_passes(
        &ticks(&[
            (u64::MAX - 3, u64::MAX - 3), // stale equal to floor -> rejected
            (u64::MAX - 2, 1),            // spans wrap (4 ticks: MAX-2, MAX-1, MAX, 0 -> 1) -> kept
            (2, 6),                       // post-wrap (4 ticks) -> kept
        ]),
        &owners,
        &mut wrap_scopes,
        &mut wrap_floor,
        1.0,
    )
    .unwrap();
    assert_eq!(rolled.duration, Duration::from_nanos(9));
    assert_eq!(wrap_scopes[1].gpu_duration, None);
    assert_eq!(wrap_scopes[2].gpu_duration, Some(Duration::from_nanos(4)));
    assert_eq!(wrap_scopes[3].gpu_duration, Some(Duration::from_nanos(4)));
    assert_eq!(wrap_floor, TickFloor::Monotonic(6));
}

#[cfg(not(target_family = "wasm"))]
mod recording {
    use super::*;

    fn frame(
        mode: TimestampWriteMode,
        profile_subpasses: bool,
    ) -> (wgpu::Device, wgpu::Queue, TimestampRecording) {
        let (features, count) = match mode {
            TimestampWriteMode::Encoder => (
                wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS,
                ENCODER_QUERY_COUNT,
            ),
            TimestampWriteMode::PassBoundary => {
                (wgpu::Features::empty(), PASS_BOUNDARY_QUERY_COUNT)
            }
        };
        let (device, queue) = wgpu::Device::noop(&wgpu::DeviceDescriptor {
            required_features: wgpu::Features::TIMESTAMP_QUERY | features,
            ..Default::default()
        });
        let queries = device.create_query_set(&wgpu::QuerySetDescriptor {
            label: None,
            ty: wgpu::QueryType::Timestamp,
            count,
        });
        let mut recording = TimestampRecording {
            index: 0,
            write_mode: mode,
            allocator: PassQueryAllocator {
                queries,
                next_pass: Arc::default(),
                max_passes: MAX_PASS_BOUNDARY_PASSES as u32,
            },
            pass_samples: Vec::new(),
            scopes: Vec::new(),
            active: None,
            dropped: 0,
            profile_subpasses,
        };
        recording.active = recording.allocate_scope(GpuScopeKind::Frame);
        (device, queue, recording)
    }

    #[test]
    fn parallel_ranges_are_disjoint_and_merge_by_index() {
        let (device, _queue, mut frame) = frame(TimestampWriteMode::Encoder, true);
        let checkpoint = frame.checkpoint();
        let a = frame.reserve_parallel_range("test.first").unwrap();
        let b = frame.reserve_parallel_range("test.second").unwrap();
        assert_eq!(
            (
                a.recording.scope.unwrap().index,
                b.recording.scope.unwrap().index
            ),
            (1, 2)
        );
        for mut range in [b, a] {
            let mut encoder = crate::gpu::create_command_encoder(&device, "test");
            range.begin(&mut encoder);
            assert!(range.allocate_pass_timestamps().is_none());
            frame.merge_parallel_scope(range.finish(&mut encoder));
            drop(encoder.finish());
        }
        assert_eq!(frame.used_queries(), 6);
        assert_eq!(frame.active, Some(0));
        assert_eq!(frame.scopes[1].label, "test.first");
        assert_eq!(frame.scopes[2].parent, Some(0));
        frame.discard_target(checkpoint);
        assert_eq!(
            frame
                .reserve_parallel_range("test.retry")
                .unwrap()
                .recording
                .scope
                .unwrap()
                .index,
            1
        );
    }

    #[test]
    fn pass_boundary_overflow_and_discard_restore_owner_and_query_cursor() {
        let (device, _queue, mut frame) = frame(TimestampWriteMode::PassBoundary, false);
        let (_, start, end) = frame.allocate_pass_timestamps().unwrap();
        assert_eq!((start, end), (0, 1));
        let checkpoint = frame.checkpoint();
        for i in 1..MAX_PASS_BOUNDARY_PASSES as u32 {
            let (_, start, end) = frame.allocate_pass_timestamps().unwrap();
            assert_eq!((start, end), (2 * i, 2 * i + 1));
        }
        assert!(frame.allocate_pass_timestamps().is_none());
        let mut range = frame.reserve_parallel_range("test").unwrap();
        assert!(range.allocate_pass_timestamps().is_none());
        let mut encoder = crate::gpu::create_command_encoder(&device, "test");
        frame.merge_parallel_scope(range.finish(&mut encoder));
        assert_eq!(frame.used_queries(), PASS_BOUNDARY_QUERY_COUNT);
        assert_eq!((frame.dropped, frame.scopes[0].dropped_children), (2, 2));
        frame.active = frame.allocate_scope(GpuScopeKind::Subpass("discarded"));
        frame.discard_target(checkpoint);
        assert_eq!(
            (frame.active, frame.scopes.len(), frame.pass_samples.len()),
            (Some(0), 1, 1)
        );
        assert_eq!((frame.dropped, frame.scopes[0].dropped_children), (0, 0));
        assert_eq!(frame.allocate_pass_timestamps().unwrap().1, 2);
    }

    #[test]
    fn pass_boundary_parallel_workers_keep_their_owner_when_merged_out_of_order() {
        for profile_subpasses in [false, true] {
            let (device, _queue, mut frame) =
                frame(TimestampWriteMode::PassBoundary, profile_subpasses);
            frame.active = frame.allocate_scope(GpuScopeKind::Pass(PassId("test")));
            let checkpoint = frame.checkpoint();
            let jobs =
                ["first", "second"].map(|label| frame.reserve_parallel_range(label).unwrap());
            frame.active = Some(0);
            let completed = std::thread::scope(|threads| {
                let device = &device;
                let workers = jobs.map(|mut range| {
                    threads.spawn(move || {
                        let mut encoder = crate::gpu::create_command_encoder(device, "test");
                        range.begin(&mut encoder);
                        let (_, start, end) = range.allocate_pass_timestamps().unwrap();
                        assert_eq!(end, start + 1);
                        range.finish(&mut encoder)
                    })
                });
                workers.map(|worker| worker.join().unwrap())
            });
            for job in completed.into_iter().rev() {
                assert_eq!(job.scope.is_some(), profile_subpasses);
                frame.merge_parallel_scope(job);
            }
            assert_eq!(frame.used_queries(), 4);
            assert_ne!(
                frame.pass_samples[0].pass_index,
                frame.pass_samples[1].pass_index
            );
            let rolled = roll_up_passes(
                &ticks(&[(5, 8), (12, 18)]),
                &frame.pass_samples,
                &mut frame.scopes,
                &mut TickFloor::Unseen,
                1.0,
            )
            .unwrap();
            assert_eq!(rolled.duration, Duration::from_nanos(13));
            assert_eq!(frame.scopes[0].gpu_duration, Some(rolled.duration));
            assert_eq!(frame.scopes[1].gpu_duration, Some(rolled.duration));
            if profile_subpasses {
                assert_eq!(frame.scopes[2].label, "first");
                assert_eq!(frame.scopes[3].label, "second");
                assert_eq!(frame.pass_samples[0].scope, Some(3));
            } else {
                assert_eq!(frame.scopes.len(), 2);
            }
            frame.discard_target(checkpoint);
            assert_eq!(frame.active, Some(1));
            assert_eq!(frame.scopes.len(), 2);
            assert!(frame.pass_samples.is_empty());
            assert_eq!(frame.used_queries(), 0);
        }
    }
}

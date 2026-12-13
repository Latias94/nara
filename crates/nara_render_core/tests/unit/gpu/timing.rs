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
        RenderImage2d, RenderImagePacket, ViewLoadOp, ViewMapping2d, ViewportRect,
        gpu::{
            GpuDeviceErrors, RenderInput, RenderPass, RenderPassContext, RenderReport,
            RenderViewPass, Renderer, ViewGraph,
        },
    };
    use nara_ecs::World;
    use std::{cell::Cell, rc::Rc};

    const PROFILED_PASS: PassId = PassId("test.profiled_view");

    struct TestDeviceErrors;

    impl GpuDeviceErrors for TestDeviceErrors {
        fn observe_error(&self, _cursor: &mut u64) -> Option<String> {
            None
        }

        fn on_device_lost(&self, _observer: &Arc<dyn Fn() + Send + Sync>) {}
    }

    fn gpu(features: wgpu::Features) -> GpuContext {
        let instance =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
        let adapter = pollster::block_on(instance.request_adapter(&Default::default())).unwrap();
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            required_features: features,
            ..Default::default()
        }))
        .unwrap();
        assert_eq!(device.features(), features);
        GpuContext::from_shared(instance, adapter, device, queue, Arc::new(TestDeviceErrors))
    }

    fn image() -> RenderImagePacket {
        RenderImagePacket::new(
            RenderImage2d::allocate_handle().unwrap(),
            Extent2d::new(8, 8).unwrap(),
        )
        .unwrap()
    }

    fn wait(renderer: &mut Renderer, report: &RenderReport) {
        renderer
            .context()
            .device()
            .poll(wgpu::PollType::Wait {
                submission_index: Some(report.submission.clone()),
                timeout: Some(Duration::from_secs(5)),
            })
            .unwrap();
        renderer.poll_gpu().unwrap();
        assert_eq!(report.ticket.status(), GpuWorkStatus::Complete);
    }

    struct TimedView {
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
                        inner.clear(Color::BLACK);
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
        let mut renderer = Renderer::new(gpu(features));
        let mut world = World::new();
        world.insert_resource(GpuProfilerConfig {
            scope_profiling: true,
            ..Default::default()
        });
        let source = RenderFrameSourceGeneration::try_acquire().unwrap();
        let rejected = image();
        let accepted = image();
        let target = RenderTarget::Image(accepted.image());
        let view_id = RenderViewId::try_acquire().unwrap();
        let viewport = ViewportRect::from_extent(accepted.extent()).unwrap();
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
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
        assert_eq!(spans.len(), MAX_PROFILED_SCOPES);
        let event = &spans[usize::from(early.index)];
        assert_eq!(event.parent, Some(feature.index));
        assert_eq!(event.depth, early.depth);
        assert_eq!(event.cpu_start_us, recorder.timestamp_us(early.cpu_start));
        let parent = &spans[usize::from(feature.index)];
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
    fn nested_scopes_resolve_with_compute_pass_timestamps_only() {
        nested_timing(wgpu::Features::TIMESTAMP_QUERY);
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
            let mut compute = context.encoder.begin_compute_pass(&Default::default());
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
            let (submission, index) = context
                .submit_owned(&owner, [encoder.finish()], Vec::new())
                .unwrap();
            pool.submit(recording, &context, &owner, &submission);
            submissions.push((submission.ticket(), index));
        }
        assert!(pool.begin(epoch).is_none());
        drop(owner);
        context
            .device()
            .poll(wgpu::PollType::Wait {
                submission_index: Some(submissions.last().unwrap().1.clone()),
                timeout: Some(Duration::from_secs(5)),
            })
            .unwrap();
        context.poll().unwrap();
        pool.collect(epoch);
        for (ticket, _) in submissions {
            assert_eq!(
                pool.for_submission(ticket).unwrap(),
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

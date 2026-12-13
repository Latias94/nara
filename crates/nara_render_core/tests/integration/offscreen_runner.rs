use std::{cell::Cell, rc::Rc, time::Duration};

#[cfg(feature = "render-diagnostics")]
use nara_app::profiling::ChromeTraceRecorder;
use nara_app::{
    App, AppExit, AppExitRequests, FixedTime, RuntimeControl, RuntimeControlRequestResult,
    prelude::Startup, profiling::RuntimeBudgetSnapshot,
};
use nara_render_core::{
    Extent2d, RenderFrameTarget, RenderImage2d, RenderImagePacket, RenderImageTargets,
    RenderPlugin, RenderTarget, RenderTargetDependency, RenderViewId,
    gpu::{
        GpuContext, GpuDeviceRequirements, GpuWorkStatus, OffscreenDurationSummary,
        OffscreenRunner, OffscreenRunnerConfig, OffscreenRunnerError, PooledTextureDescriptor,
        RenderPass, RenderPassContext, RenderPassRegistry, TextureCache, WgpuImageOutput,
        WgpuRenderError, begin_color_pass, wgpu,
    },
    graph::PassId,
};

fn vulkan_gpu() -> GpuContext {
    OffscreenRunner::request_gpu(
        Some(wgpu::Backends::VULKAN),
        Some(GpuDeviceRequirements::default()),
    )
    .unwrap()
}

#[test]
fn timing_summary_uses_median_and_nearest_rank() {
    let samples: Vec<_> = (1..=20).rev().map(Duration::from_millis).collect();
    let stats = OffscreenDurationSummary::from_samples(&samples).unwrap();
    assert_eq!(stats.samples, 20);
    assert_eq!(stats.min, Duration::from_millis(1));
    assert_eq!(stats.median, Duration::from_micros(10_500));
    assert_eq!(stats.p95, Duration::from_millis(19));
    assert_eq!(stats.p99, Duration::from_millis(20));
    assert_eq!(stats.max, Duration::from_millis(20));
    assert!(stats.to_string().contains("p50=10.500 ms"));
    assert!(OffscreenDurationSummary::from_samples(&[]).is_none());
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn vulkan_runner_orders_targets_and_checks_steady_frames() {
    let gpu = vulkan_gpu();
    #[cfg(feature = "gpu-timestamps")]
    {
        let timestamp_features =
            wgpu::Features::TIMESTAMP_QUERY | wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS;
        assert_eq!(
            gpu.device().features() & timestamp_features,
            gpu.adapter().features() & timestamp_features
        );
    }
    check_offscreen_runner(gpu);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn vulkan_runner_adopts_startup_and_frame_boundary_registrations() {
    struct Paint(wgpu::Color);

    impl RenderPass for Paint {
        fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            begin_color_pass(
                context.encoder,
                context.target.view,
                "late paint",
                wgpu::LoadOp::Clear(self.0),
            );
            Ok(())
        }
    }

    let mut app = App::new();
    app.add_plugins(RenderPlugin::default()).unwrap();
    app.add_systems(Startup, |world: &mut nara_ecs::World| {
        world.init_non_send::<RenderPassRegistry>();
        world
            .non_send_mut::<RenderPassRegistry>()
            .register_overlay(PassId("test.startup"), Paint(wgpu::Color::GREEN))
            .unwrap();
    })
    .unwrap();
    let extent = Extent2d::new(8, 8).unwrap();
    let mut runner =
        OffscreenRunner::builder(vulkan_gpu(), app, extent, OffscreenRunnerConfig::default())
            .unwrap()
            .start_with(|_, world| -> Result<(), OffscreenRunnerError> {
                assert!(world.get_non_send::<RenderPassRegistry>().is_none());
                Ok(())
            })
            .unwrap();
    let first = runner.step(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert_eq!(
        runner.readback_primary(&first).unwrap(),
        [0, 255, 0, 255].repeat(64)
    );
    runner
        .runtime_mut()
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                world.init_non_send::<RenderPassRegistry>();
                world
                    .non_send_mut::<RenderPassRegistry>()
                    .register_overlay(PassId("test.late_frame"), Paint(wgpu::Color::BLUE))
                    .unwrap();
            })
        })
        .unwrap();
    let second = runner.step(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert_eq!(
        runner.readback_primary(&second).unwrap(),
        [0, 0, 255, 255].repeat(64)
    );
}

#[cfg(feature = "render-diagnostics")]
#[test]
#[ignore = "requires a native Vulkan adapter with timestamp queries"]
fn vulkan_runner_profiles_graph_nodes_with_pass_timestamp_writes() {
    use std::sync::Arc;

    use nara_render_core::gpu::GpuDeviceErrors;

    struct DeviceErrors;

    impl GpuDeviceErrors for DeviceErrors {
        fn observe_error(&self, _: &mut u64) -> Option<String> {
            None
        }

        fn on_device_lost(&self, _: &Arc<dyn Fn() + Send + Sync>) {}
    }

    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
    descriptor.backends = wgpu::Backends::VULKAN;
    let instance = wgpu::Instance::new(descriptor);
    let adapter = pollster::block_on(instance.request_adapter(&Default::default())).unwrap();
    let required_features = wgpu::Features::TIMESTAMP_QUERY;
    if !adapter.features().contains(required_features) {
        return;
    }
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        required_features,
        ..Default::default()
    }))
    .unwrap();
    assert_eq!(device.features(), required_features);
    check_offscreen_runner(GpuContext::from_shared(
        instance,
        adapter,
        device,
        queue,
        Arc::new(DeviceErrors),
    ));
}

fn check_offscreen_runner(gpu: GpuContext) {
    const PROBE: PassId = PassId("test.offscreen_probe");
    struct Paint {
        ready: Rc<Cell<bool>>,
        primary: RenderTarget,
    }

    impl RenderPass for Paint {
        fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            assert!(self.ready.get());
            let color = if context.frame.target().logical_id() == self.primary {
                wgpu::Color {
                    r: 1.0,
                    ..wgpu::Color::BLACK
                }
            } else {
                wgpu::Color {
                    g: 1.0,
                    ..wgpu::Color::BLACK
                }
            };
            drop(begin_color_pass(
                context.encoder,
                context.target.view,
                "offscreen probe",
                wgpu::LoadOp::Clear(color),
            ));
            Ok(())
        }
    }

    #[cfg(feature = "render-diagnostics")]
    let supports_timestamps = gpu
        .device()
        .features()
        .contains(wgpu::Features::TIMESTAMP_QUERY);
    let mut app = App::new();
    app.add_plugins(RenderPlugin::default()).unwrap();
    let extent = Extent2d::new(17, 9).unwrap();
    let config = OffscreenRunnerConfig {
        warmup_frames: 2,
        assert_zero_steady_allocations: true,
        #[cfg(feature = "render-diagnostics")]
        diagnostics: true,
        ..Default::default()
    };
    let mut builder = OffscreenRunner::builder(gpu, app, extent, config).unwrap();
    let primary = builder.primary_image();
    let other = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let world = builder.app_mut().world_mut().unwrap();
    let mut targets = world.resource_mut::<RenderImageTargets>();
    assert_eq!(targets.get(primary.image()), Some(primary));
    targets.insert(other);
    targets.add_dependency(RenderTargetDependency {
        producer: other.image(),
        consumer: RenderTarget::Image(primary.image()),
    });
    let ready = Rc::new(Cell::new(false));
    let mut registry = RenderPassRegistry::default();
    registry
        .register_overlay(
            PROBE,
            Paint {
                ready: Rc::clone(&ready),
                primary: RenderTarget::Image(primary.image()),
            },
        )
        .unwrap();
    world.insert_non_send(registry);

    let mut runner = builder
        .start_with(|renderer, world| -> Result<(), OffscreenRunnerError> {
            assert!(world.get_non_send::<RenderPassRegistry>().is_none());
            assert_eq!(
                renderer.context().adapter().get_info().backend,
                wgpu::Backend::Vulkan
            );
            ready.set(true);
            Ok(())
        })
        .unwrap();
    let step = FixedTime::DEFAULT_TIMESTEP;
    assert!(matches!(
        runner.step_frames(0, step),
        Err(OffscreenRunnerError::ZeroFrames)
    ));
    assert_eq!(runner.frame_index(), 0);
    let warmup_report = runner.step_frames(2, step).unwrap().report;
    assert!(runner.timing_summary().cpu.is_none());
    let tick = runner.runtime().world().resource::<FixedTime>().tick();
    #[cfg(feature = "render-diagnostics")]
    let trace = ChromeTraceRecorder::default();
    #[cfg(feature = "render-diagnostics")]
    let cpu_start_us = trace.now_us();
    let mut output = runner.render_current().unwrap();
    #[cfg(feature = "render-diagnostics")]
    let cpu_finish_us = trace.now_us();
    assert_eq!(
        runner.runtime().world().resource::<FixedTime>().tick(),
        tick
    );
    assert_eq!(output.report.ticket.status(), GpuWorkStatus::Complete);
    assert_eq!(output.report.work.created_buffer_calls, 0);
    assert_eq!(output.report.work.created_texture_calls, 0);
    assert_eq!(
        output
            .images
            .iter()
            .map(|(image, _)| *image)
            .collect::<Vec<_>>(),
        [other, primary]
    );
    assert_eq!(
        output
            .report
            .presented_packet(RenderFrameTarget::Image(primary))
            .unwrap()
            .frame_index(),
        3
    );
    assert_eq!(
        runner.readback_primary(&output).unwrap(),
        [255, 0, 0, 255].repeat(17 * 9)
    );
    assert_eq!(
        runner.readback_target(&output, other.image()).unwrap(),
        [0, 255, 0, 255].repeat(17 * 9)
    );
    let missing = RenderImage2d::allocate_handle().unwrap();
    assert!(
        matches!(runner.readback_target(&output, missing), Err(OffscreenRunnerError::MissingImage(id)) if id == missing)
    );
    let summary = runner.timing_summary();
    assert_eq!(summary.cpu.unwrap().samples, 1);
    let mut budget = RuntimeBudgetSnapshot::from_world(
        runner.runtime().world(),
        runner.frame_index(),
        summary.cpu.unwrap().median.as_secs_f64() * 1_000.0,
    );
    runner
        .renderer()
        .populate_gpu_budget(&mut budget, &output.report);
    assert_eq!(budget.gpu_created_buffers, 0);
    assert_eq!(budget.gpu_created_textures, 0);
    assert_eq!(
        budget.gpu_idle_texture_bytes,
        runner.renderer().estimated_idle_texture_bytes()
    );
    assert!(budget.gpu_active_textures >= 2);
    let mut warmup_budget = RuntimeBudgetSnapshot {
        frame_index: 2,
        ..budget
    };
    runner
        .renderer()
        .populate_gpu_budget(&mut warmup_budget, &warmup_report);
    assert_eq!(
        warmup_budget.gpu_frame_ms.is_some(),
        budget.gpu_frame_ms.is_some()
    );
    #[cfg(feature = "render-diagnostics")]
    {
        use nara_render_core::gpu::RenderDiagnostics;
        let diagnostics = runner.runtime().world().resource::<RenderDiagnostics>();
        assert_eq!(
            diagnostics.latest_frame().unwrap().target,
            RenderTarget::Image(primary.image())
        );
        let expected = [other, primary]
            .into_iter()
            .flat_map(|packet| {
                let target = RenderFrameTarget::Image(packet);
                let frame = diagnostics.frame_for_target(target.logical_id()).unwrap();
                assert_eq!(frame.frame_index, 3);
                assert!(frame.passes.contains(&PROBE));
                assert_eq!(&*frame.passes, output.report.pass_ids(target));
                frame.passes.iter().map(move |&id| (frame.target, id))
            })
            .collect::<Vec<_>>();
        if supports_timestamps {
            assert_eq!(
                summary
                    .gpu
                    .expect("Vulkan adapter supports timestamps")
                    .samples,
                1
            );
            let timings = diagnostics.latest_pass_timings().unwrap();
            assert_eq!(timings.frame.frame_index, 3);
            assert_eq!(
                budget.gpu_frame_ms,
                Some(timings.frame.duration.as_secs_f64() * 1_000.0)
            );
            let warmup_timings = runner
                .renderer()
                .gpu_timings_for_submission(warmup_report.ticket.ticket())
                .and_then(|(_, passes)| passes)
                .unwrap();
            assert_eq!(warmup_timings.frame.frame_index, 2);
            assert_eq!(
                warmup_budget.gpu_frame_ms,
                Some(warmup_timings.frame.duration.as_secs_f64() * 1_000.0)
            );
            let warmup_spans = warmup_timings.to_trace_spans(&trace);
            assert_eq!(warmup_spans.len(), expected.len());
            assert!(warmup_spans.iter().all(|span| span.frame_index == 2));
            let mut other_frame = RuntimeBudgetSnapshot {
                frame_index: 2,
                ..budget
            };
            runner
                .renderer()
                .populate_gpu_budget(&mut other_frame, &output.report);
            assert_eq!(other_frame.gpu_frame_ms, None);
            trace.record_cpu_span(
                "offscreen CPU",
                "cpu",
                cpu_start_us,
                cpu_finish_us - cpu_start_us,
                &[],
            );
            let spans = runner.renderer().latest_gpu_trace_spans(&trace);
            assert_eq!(spans.len(), expected.len());
            let anchor_us = trace.timestamp_us(timings.submitted_at);
            assert!((cpu_start_us..=cpu_finish_us).contains(&anchor_us));
            assert!(
                timings
                    .passes
                    .iter()
                    .any(|pass| pass.start_offset.is_some_and(|offset| !offset.is_zero()))
            );
            for (span, pass) in spans.into_iter().zip(timings.passes.iter()) {
                assert_eq!(span.label, pass.id.0);
                assert_eq!(span.target, format!("{:?}", pass.target));
                assert_eq!(span.frame_index, 3);
                assert_eq!(
                    span.start_us,
                    anchor_us + pass.start_offset.unwrap().as_micros() as u64
                );
                trace.record_gpu_span(span);
            }
            let json = trace.to_chrome_trace_json();
            assert!(json.contains(r#""name":"offscreen CPU","cat":"cpu","ph":"X""#));
            assert!(
                json.contains(
                    r#""name":"test.offscreen_probe","cat":"gpu","ph":"X","pid":1,"tid":0"#
                )
            );
            assert_eq!(json.matches(r#""frame_index":3"#).count(), expected.len());
            let recorded: Vec<_> = timings
                .passes
                .iter()
                .map(|pass| (pass.target, pass.id))
                .collect();
            assert_eq!(recorded, expected);
            let recorded: Vec<_> = summary
                .passes
                .iter()
                .map(|pass| (pass.target, pass.id))
                .collect();
            assert_eq!(recorded, expected);
        } else {
            assert!(budget.gpu_frame_ms.is_none());
        }
    }
    let synthetic_cache = TextureCache::default();
    let lease = synthetic_cache
        .acquire(
            runner.renderer().context(),
            PooledTextureDescriptor::target(extent, WgpuImageOutput::FORMAT),
            &mut Default::default(),
        )
        .unwrap();
    output.images[1].1 = WgpuImageOutput::new(lease).unwrap();
    assert!(matches!(
        runner.readback_primary(&output),
        Err(OffscreenRunnerError::Gpu(WgpuRenderError::StaleSubmission))
    ));
    drop(output);

    // A new texture extent must trigger the steady allocation assertion.
    let resized = RenderImagePacket::new(primary.image(), Extent2d::new(22, 12).unwrap()).unwrap();
    runner
        .runtime_mut()
        .apply_command(move |world: &mut nara_ecs::World| {
            world.resource_mut::<RenderImageTargets>().insert(resized);
        })
        .unwrap();
    assert!(matches!(
        runner.step(step),
        Err(OffscreenRunnerError::SteadyAllocations { frame_index: 4, .. })
    ));
    runner.warm_up_again(1);
    runner.step(step).unwrap();
    let output = runner.step(step).unwrap();
    assert_eq!(runner.readback_primary(&output).unwrap().len(), 22 * 12 * 4);
    assert_eq!(runner.timing_summary().cpu.unwrap().samples, 2);
    drop(output);

    runner.set_collect_timings(false);
    runner.step(step).unwrap();
    assert_eq!(runner.timing_summary().cpu.unwrap().samples, 2);
    runner.clear_timings();
    assert_eq!(runner.timing_summary(), Default::default());
    runner.set_collect_timings(true);
    runner.step(step).unwrap();
    assert_eq!(runner.timing_summary().cpu.unwrap().samples, 1);

    runner
        .runtime_mut()
        .apply_command(move |world: &mut nara_ecs::World| {
            world
                .resource_mut::<RenderImageTargets>()
                .remove(primary.image());
        })
        .unwrap();
    assert!(
        matches!(runner.step(step), Err(OffscreenRunnerError::MissingImage(image)) if image == primary.image())
    );
    assert_eq!(runner.timing_summary().cpu.unwrap().samples, 1);
    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn vulkan_budget_counts_active_and_idle_history_textures() {
    const HISTORY: PassId = PassId("test.offscreen_history");
    struct History {
        view: RenderViewId,
        descriptor: PooledTextureDescriptor,
    }

    impl RenderPass for History {
        fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            let history =
                context.acquire_persistent_texture(self.view, HISTORY.0, self.descriptor, false)?;
            let current = history.current.clone();
            drop(begin_color_pass(
                context.encoder,
                &current,
                HISTORY.0,
                wgpu::LoadOp::Clear(wgpu::Color::BLACK),
            ));
            Ok(())
        }
    }

    let mut app = App::new();
    app.add_plugins(RenderPlugin::default()).unwrap();
    let mut runner = OffscreenRunner::builder(
        vulkan_gpu(),
        app,
        Extent2d::new(8, 8).unwrap(),
        OffscreenRunnerConfig::default(),
    )
    .unwrap()
    .start()
    .unwrap();
    let descriptor = PooledTextureDescriptor::target(
        Extent2d::new(4, 4).unwrap(),
        wgpu::TextureFormat::Rgba8Unorm,
    );
    let pool_bytes = 2 * descriptor
        .format
        .theoretical_memory_footprint(descriptor.size);
    runner
        .renderer_mut()
        .passes_mut()
        .register_overlay(
            HISTORY,
            History {
                view: RenderViewId::try_acquire().unwrap(),
                descriptor,
            },
        )
        .unwrap();

    let step = FixedTime::DEFAULT_TIMESTEP;
    let output = runner.step_frames(2, step).unwrap();
    let mut budget =
        RuntimeBudgetSnapshot::from_world(runner.runtime().world(), runner.frame_index(), 0.0);
    runner
        .renderer()
        .populate_gpu_budget(&mut budget, &output.report);
    assert_eq!(budget.gpu_created_textures, 0);
    assert_eq!(budget.gpu_active_textures, 3);
    assert_eq!(budget.gpu_idle_texture_bytes, 0);
    drop(output);

    runner
        .renderer_mut()
        .passes_mut()
        .remove_overlay(HISTORY)
        .unwrap();
    let output = runner.step_frames(5, step).unwrap();
    let mut budget =
        RuntimeBudgetSnapshot::from_world(runner.runtime().world(), runner.frame_index(), 0.0);
    runner
        .renderer()
        .populate_gpu_budget(&mut budget, &output.report);
    assert_eq!(budget.gpu_active_textures, 1);
    assert_eq!(budget.gpu_idle_texture_bytes, pool_bytes);
    drop(output);
    assert!(runner.renderer().estimated_idle_texture_bytes() > pool_bytes);
    runner
        .renderer_mut()
        .set_idle_texture_budget_bytes(pool_bytes);
    assert!(runner.renderer().estimated_idle_texture_bytes() <= pool_bytes);
    runner.renderer_mut().set_idle_texture_budget_bytes(0);
    assert_eq!(runner.renderer().estimated_idle_texture_bytes(), 0);
    let output = runner.step(step).unwrap();
    drop(output);
    assert_eq!(runner.renderer().estimated_idle_texture_bytes(), 0);
    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn vulkan_step_rejects_exit_and_stop_without_submitting_stale_extraction() {
    let mut app = App::new();
    app.add_plugins(RenderPlugin::default()).unwrap();
    let config = OffscreenRunnerConfig::default().with_collect_timings(false);
    let mut runner =
        OffscreenRunner::builder(vulkan_gpu(), app, Extent2d::new(8, 8).unwrap(), config)
            .unwrap()
            .start()
            .unwrap();
    let step = FixedTime::DEFAULT_TIMESTEP;
    runner.step(step).unwrap();
    assert_eq!(runner.timing_summary(), Default::default());
    runner
        .runtime_mut()
        .apply_command(|world: &mut nara_ecs::World| {
            world.resource_mut::<AppExitRequests>().request_exit();
        })
        .unwrap();
    assert!(matches!(
        runner.step(step),
        Err(OffscreenRunnerError::RuntimeStopped(Some(
            AppExit::Requested
        )))
    ));
    assert_eq!(runner.frame_index(), 1);
    runner.render_current().unwrap();
    assert_eq!(runner.frame_index(), 2);

    assert!(matches!(
        runner.runtime_mut().request_control(RuntimeControl::Stop),
        RuntimeControlRequestResult::Accepted(_)
    ));
    assert!(matches!(
        runner.step_frames(2, step),
        Err(OffscreenRunnerError::RuntimeStopped(None))
    ));
    assert_eq!(runner.frame_index(), 2);
    runner.finish().unwrap();
}

#[cfg(feature = "render-diagnostics")]
#[test]
#[ignore = "requires a native Vulkan adapter"]
fn vulkan_last_frame_fails_when_diagnostics_publication_faults() {
    use std::sync::Arc;

    use nara_app::{PluginId, RuntimeFault, RuntimeFaultKind, RuntimeScopeError};
    use nara_render_core::gpu::RenderDiagnostics;

    let mut app = App::new();
    app.add_plugins(RenderPlugin::default()).unwrap();
    let fault = RuntimeFault::engine(
        RuntimeFaultKind::RequiredService,
        "test.offscreen.diagnostics",
    );
    let expected = fault.clone();
    app.register_runtime_validator(
        PluginId::new("test.offscreen.diagnostics"),
        Arc::new(move |world, _| {
            if world
                .resource::<RenderDiagnostics>()
                .latest_frame()
                .is_some_and(|frame| frame.frame_index == 2)
            {
                return Err(fault.clone());
            }
            Ok(())
        }),
    )
    .unwrap();
    let config = OffscreenRunnerConfig {
        diagnostics: true,
        ..Default::default()
    };
    let mut runner =
        OffscreenRunner::builder(vulkan_gpu(), app, Extent2d::new(8, 8).unwrap(), config)
            .unwrap()
            .start()
            .unwrap();
    let step = FixedTime::DEFAULT_TIMESTEP;
    runner.step(step).unwrap();
    let before = runner.timing_summary();
    assert_eq!(before.cpu.unwrap().samples, 1);
    assert!(
        matches!(runner.step(step), Err(OffscreenRunnerError::RuntimeScope(RuntimeScopeError::Faulted { fault })) if fault == expected)
    );
    assert_eq!(runner.frame_index(), 2);
    assert_eq!(runner.timing_summary(), before);
    runner.finish().unwrap();
}

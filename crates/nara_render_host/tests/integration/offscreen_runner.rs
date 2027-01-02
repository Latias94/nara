use std::{
    cell::Cell,
    rc::Rc,
    sync::{Mutex, MutexGuard, OnceLock},
    time::Duration,
};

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
        GpuContext, GpuWorkStatus, PooledTextureDescriptor, RenderPass, RenderPassContext,
        RenderPassRegistry, TextureCache, WgpuImageOutput, WgpuNativeWorkStats, WgpuRenderError,
        begin_color_pass, wgpu,
    },
    graph::PassId,
};
use nara_render_host::{
    OffscreenDurationSummary, OffscreenRunner, OffscreenRunnerConfig, OffscreenRunnerError,
    SteadyStateBudget,
};

use crate::gpu::{SharedGpu, instance_descriptor, request_shared_gpu};

fn vulkan_gpu() -> (MutexGuard<'static, SharedGpu>, GpuContext) {
    static GPU: OnceLock<Mutex<SharedGpu>> = OnceLock::new();
    // The runner tests assert synchronous submission completion and immediate texture reuse.
    let guard = GPU
        .get_or_init(|| {
            let descriptor = instance_descriptor(Some(wgpu::Backends::VULKAN));
            Mutex::new(request_shared_gpu(descriptor, None).unwrap())
        })
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let gpu = guard.context();
    (guard, gpu)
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
fn steady_state_budget_checks_every_metric_and_accepts_the_limit() {
    let work = WgpuNativeWorkStats {
        created_buffer_calls: 1,
        created_texture_calls: 2,
        created_geometry_bind_group_calls: 1,
        created_post_process_bind_group_calls: 1,
        created_other_bind_group_calls: 1,
        created_pipeline_calls: 4,
        total_uploaded_bytes: 5,
        dirty_draw_slots: 6,
        ..Default::default()
    };
    let budget = SteadyStateBudget {
        max_buffer_creations: 1,
        max_texture_creations: 2,
        max_bind_group_creations: 3,
        max_pipeline_creations: 4,
        max_uploaded_bytes_per_frame: 5,
        max_dirty_draw_slots: 6,
    };
    budget.check(42, work).unwrap();
    SteadyStateBudget::default().check(42, work).unwrap();
    for (index, (label, too_low)) in [
        (
            "buffer creations",
            SteadyStateBudget {
                max_buffer_creations: 0,
                ..budget
            },
        ),
        (
            "texture creations",
            SteadyStateBudget {
                max_texture_creations: 1,
                ..budget
            },
        ),
        (
            "bind group creations",
            SteadyStateBudget {
                max_bind_group_creations: 2,
                ..budget
            },
        ),
        (
            "pipeline creations",
            SteadyStateBudget {
                max_pipeline_creations: 3,
                ..budget
            },
        ),
        (
            "uploaded bytes",
            SteadyStateBudget {
                max_uploaded_bytes_per_frame: 4,
                ..budget
            },
        ),
        (
            "dirty draw slots",
            SteadyStateBudget {
                max_dirty_draw_slots: 5,
                ..budget
            },
        ),
    ]
    .into_iter()
    .enumerate()
    {
        assert!(
            matches!(too_low.check(42, work), Err(OffscreenRunnerError::SteadyBudgetExceeded {
            frame_index: 42, metric, actual, max,
        }) if metric == label && actual == index as u64 + 1 && max == index as u64)
        );
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn vulkan_runner_records_churn_uploads_and_optional_mesh_buffers_after_warmup() {
    use std::sync::Arc;

    use nara_asset::model::{MeshAsset, MeshAuxVertex};
    use nara_core::Vec3;
    use nara_render_core::gpu::{
        BindGroupKind, GpuTelemetry, bind_group, bind_group_with_kind, compute_pipeline,
        mesh_asset::AuxVertex,
    };

    struct Probe {
        stock: Arc<MeshAsset>,
        auxiliary: Arc<MeshAsset>,
    }
    impl RenderPass for Probe {
        fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            let stock = context.mesh_buffers(&self.stock)?;
            assert!(stock.aux_buffer.is_none());
            let expanded = context.mesh_buffers(&self.auxiliary)?;
            assert_eq!(expanded.vertex_buffer.size(), stock.vertex_buffer.size());
            let buffer = expanded.aux_buffer.unwrap();
            assert_eq!(buffer.size(), 3 * AuxVertex::LAYOUT.array_stride);
            assert_eq!(buffer.usage(), wgpu::BufferUsages::VERTEX);

            context.upload_buffer("tracked upload", wgpu::BufferUsages::UNIFORM, &[1; 16])?;
            let buffer = context.create_buffer(&wgpu::BufferDescriptor {
                label: None,
                size: 8,
                usage: wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            context.write_buffer(&buffer, 0, &[2; 8]);
            context.record_draw_data_upload(8, 1);
            let size = wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            };
            let texture = context.create_sampled_texture(
                "tracked texture",
                size,
                wgpu::TextureFormat::Rgba8Unorm,
            );
            context.write_texture(texture.as_image_copy(), &[3; 4], Default::default(), size);
            let device = context.device;
            let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("steady work probe"),
                entries: &[],
            });
            let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("steady work probe"),
                source: wgpu::ShaderSource::Wgsl("@compute @workgroup_size(1) fn main() {}".into()),
            });
            compute_pipeline(device, &shader, &layout, "main", context.pipeline_cache());
            let _group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("geometry group"),
                layout: &layout,
                entries: &[],
            });
            context.record_geometry_bind_group_creation();
            bind_group_with_kind(
                device,
                BindGroupKind::PostProcess,
                "post group",
                &layout,
                &[],
            );
            bind_group(device, "temporary group", &layout, &[]);
            Ok(())
        }
    }

    let (_gpu_lease, gpu) = vulkan_gpu();
    let mut app = App::new();
    app.add_plugins(RenderPlugin::default()).unwrap();
    let stock = MeshAsset::new(
        vec![Vec3::ZERO, Vec3::X, Vec3::Y],
        vec![0, 1, 2],
        Default::default(),
    )
    .unwrap();
    let auxiliary = stock
        .clone()
        .with_aux(Some(vec![MeshAuxVertex::default(); 3]))
        .unwrap();
    let mut registry = RenderPassRegistry::default();
    registry
        .register_overlay(
            PassId("test.steady_work"),
            Probe {
                stock: Arc::new(stock),
                auxiliary: Arc::new(auxiliary),
            },
        )
        .unwrap();
    app.world_mut().unwrap().insert_non_send(registry);
    let mut runner = OffscreenRunner::builder(
        gpu,
        app,
        Extent2d::new(8, 8).unwrap(),
        OffscreenRunnerConfig {
            warmup_frames: 1,
            steady_state_budget: SteadyStateBudget {
                max_bind_group_creations: 0,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .unwrap()
    .start()
    .unwrap();

    let output = runner.step(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert!(output.report.work.created_pipeline_calls >= 1);
    assert_eq!(output.report.work.created_geometry_bind_group_calls, 1);
    assert!(output.report.work.created_other_bind_group_calls >= 1);
    assert!(output.report.work.total_uploaded_bytes >= 3 * AuxVertex::LAYOUT.array_stride + 16);
    drop(output);

    assert!(matches!(
        runner.render_current(),
        Err(OffscreenRunnerError::SteadyBudgetExceeded {
            frame_index: 2,
            metric: "bind group creations",
            actual: 2..,
            max: 0,
        })
    ));
    let telemetry = runner.runtime().world().resource::<GpuTelemetry>();
    let (_, work) = telemetry.native_work.unwrap();
    assert_eq!(work.created_pipeline_calls, 1);
    assert_eq!(work.total_uploaded_bytes, 28);
    assert_eq!(work.draw_data_uploaded_bytes, 8);
    assert_eq!(work.issued_texture_write_calls, 1);
    assert_eq!(work.created_geometry_bind_group_calls, 1);
    assert_eq!(work.created_post_process_bind_group_calls, 1);
    assert_eq!(work.created_other_bind_group_calls, 1);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn vulkan_runner_orders_targets_and_checks_steady_frames() {
    let (_gpu_lease, gpu) = vulkan_gpu();
    #[cfg(feature = "gpu-timestamps")]
    {
        let timestamp_features =
            wgpu::Features::TIMESTAMP_QUERY | wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS;
        assert_eq!(
            gpu.device().features() & timestamp_features,
            gpu.adapter().features() & timestamp_features
        );
    }
    verify_incomplete_submissions(gpu.clone());
    check_offscreen_runner(gpu);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn vulkan_runner_adopts_startup_and_frame_boundary_registrations() {
    struct Paint(wgpu::Color);

    impl RenderPass for Paint {
        fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            let view = context.target.view;
            begin_color_pass(context, view, "late paint", wgpu::LoadOp::Clear(self.0));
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
    let (_gpu_lease, gpu) = vulkan_gpu();
    let mut runner = OffscreenRunner::builder(gpu, app, extent, OffscreenRunnerConfig::default())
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
    let features = wgpu::Features::TIMESTAMP_QUERY;
    let descriptor = instance_descriptor(Some(wgpu::Backends::VULKAN));
    let Some(gpu) = request_shared_gpu(descriptor, Some(features)) else {
        return;
    };
    let gpu = gpu.context();
    let expected = features | (gpu.adapter().features() & wgpu::Features::CORE_FEATURES_AND_LIMITS);
    assert_eq!(gpu.device().features(), expected);
    verify_incomplete_submissions(gpu.clone());
    check_offscreen_runner(gpu);
}

fn verify_incomplete_submissions(gpu: GpuContext) {
    use nara_render_core::{
        ExtractedViews, OverrideSnapshot, RenderFrameSourceGeneration, ViewOverrides,
    };
    use nara_render_host::OffscreenFrame;
    struct Busy(RenderImagePacket, Rc<Cell<bool>>);
    impl RenderPass for Busy {
        fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            if context.frame.target() == RenderFrameTarget::Image(self.0) && self.1.get() {
                return Err(WgpuRenderError::TargetsBusy);
            }
            let view = context.target.view;
            begin_color_pass(
                context,
                view,
                "test busy",
                wgpu::LoadOp::Clear(wgpu::Color::GREEN),
            );
            Ok(())
        }
    }
    let mut app = App::new();
    app.add_plugins(RenderPlugin::default()).unwrap();
    let extent = Extent2d::new(8, 8).unwrap();
    let mut builder =
        OffscreenRunner::builder(gpu, app, extent, OffscreenRunnerConfig::default()).unwrap();
    let primary = builder.primary_image();
    let secondary =
        RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let world = builder.app_mut().world_mut().unwrap();
    world.resource_mut::<RenderImageTargets>().insert(secondary);
    let busy = Rc::new(Cell::new(true));
    world.init_non_send::<RenderPassRegistry>();
    world
        .non_send_mut::<RenderPassRegistry>()
        .register_overlay(PassId("test.busy"), Busy(secondary, busy.clone()))
        .unwrap();
    let mut runner = builder.start().unwrap();
    let id = RenderViewId::try_acquire().unwrap();
    let extract = |runner: &mut OffscreenRunner, generation: u64| {
        runner.runtime_mut().drive(Duration::ZERO).unwrap();
        runner
            .runtime_mut()
            .with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    let mut values = world.get_resource_or_init::<ViewOverrides<u64>>();
                    values.begin(generation);
                    values.insert(id, generation);
                    let mut snapshot = OverrideSnapshot::new(generation);
                    snapshot.capture(&values);
                    world
                        .resource_mut::<ExtractedViews>()
                        .set_overrides(snapshot);
                })
            })
            .unwrap();
    };
    extract(&mut runner, 1);
    let frame = OffscreenFrame::capture(
        runner.runtime().world().resource::<ExtractedViews>(),
        1,
        RenderFrameSourceGeneration::try_acquire().unwrap(),
    )
    .unwrap();
    let mut other = nara_ecs::World::new();
    other.init_resource::<ViewOverrides<u64>>();
    assert!(
        matches!(frame.submit(runner.renderer_mut(),&mut other),Err(WgpuRenderError::IncompleteImage(image)) if image==primary.image())
    );
    assert_eq!(other.resource::<ViewOverrides<u64>>().generation(), 0);
    assert!(
        matches!(runner.render_current(),Err(OffscreenRunnerError::Gpu(WgpuRenderError::IncompleteImage(image))) if image==secondary.image())
    );
    assert_eq!(
        runner
            .runtime()
            .world()
            .resource::<ViewOverrides<u64>>()
            .generation(),
        0
    );
    busy.set(false);
    assert_eq!(runner.render_current().unwrap().images.len(), 2);
    assert_eq!(
        runner
            .runtime()
            .world()
            .resource::<ViewOverrides<u64>>()
            .get(id),
        Some(&1)
    );
    runner
        .runtime_mut()
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                world
                    .resource_mut::<RenderImageTargets>()
                    .remove(primary.image())
            })
        })
        .unwrap();
    extract(&mut runner, 2);
    assert!(
        matches!(runner.render_current(),Err(OffscreenRunnerError::MissingImage(image)) if image==primary.image())
    );
    assert_eq!(
        runner
            .runtime()
            .world()
            .resource::<ViewOverrides<u64>>()
            .get(id),
        Some(&1)
    );
    runner.finish().unwrap();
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
            let view = context.target.view;
            drop(begin_color_pass(
                context,
                view,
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
    assert!(!runner.has_cached_readback());
    assert_eq!(
        runner.readback_primary(&output).unwrap(),
        [255, 0, 0, 255].repeat(17 * 9)
    );
    assert!(runner.has_cached_readback());
    let buffers_before = runner
        .renderer()
        .context()
        .device()
        .get_internal_counters()
        .hal
        .buffers
        .read();
    assert_eq!(
        runner.readback_target(&output, other.image()).unwrap(),
        [0, 255, 0, 255].repeat(17 * 9)
    );
    assert_eq!(
        runner
            .renderer()
            .context()
            .device()
            .get_internal_counters()
            .hal
            .buffers
            .read(),
        buffers_before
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
            let json = trace.to_chrome_trace_json().unwrap();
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
                context,
                &current,
                HISTORY.0,
                wgpu::LoadOp::Clear(wgpu::Color::BLACK),
            ));
            Ok(())
        }
    }

    let mut app = App::new();
    app.add_plugins(RenderPlugin::default()).unwrap();
    let (_gpu_lease, gpu) = vulkan_gpu();
    let mut runner = OffscreenRunner::builder(
        gpu,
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
    let (_gpu_lease, gpu) = vulkan_gpu();
    let mut runner = OffscreenRunner::builder(gpu, app, Extent2d::new(8, 8).unwrap(), config)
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
    let (_gpu_lease, gpu) = vulkan_gpu();
    let mut runner = OffscreenRunner::builder(gpu, app, Extent2d::new(8, 8).unwrap(), config)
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

#[cfg(feature = "timestamp-support")]
#[test]
#[ignore = "requires a native Vulkan adapter with encoder timestamp queries"]
fn vulkan_runner_collects_nested_scopes_only_after_warmup() {
    use nara_render_core::gpu::GpuProfilerConfig;
    let features =
        wgpu::Features::TIMESTAMP_QUERY | wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS;
    let descriptor = instance_descriptor(Some(wgpu::Backends::VULKAN));
    let Some(shared) = request_shared_gpu(descriptor, Some(features)) else {
        return;
    };
    struct Nested;
    impl RenderPass for Nested {
        fn execute(&mut self, ctx: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            ctx.record_scope("nara.test.outer", |ctx| {
                ctx.record_scope("nara.test.inner", |ctx| {
                    let view = ctx.target.view;
                    drop(begin_color_pass(
                        ctx,
                        view,
                        "nara.render_core.scope_test",
                        wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    ));
                });
            });
            Ok(())
        }
    }
    let mut app = App::new();
    app.add_plugins(RenderPlugin::default()).unwrap();
    let config = OffscreenRunnerConfig {
        warmup_frames: 2,
        ..Default::default()
    };
    let mut builder = OffscreenRunner::builder(
        shared.context(),
        app,
        Extent2d::new(32, 32).unwrap(),
        config,
    )
    .unwrap();
    let world = builder.app_mut().world_mut().unwrap();
    world.init_resource::<GpuProfilerConfig>();
    world.resource_mut::<GpuProfilerConfig>().scope_profiling = true;
    let mut registry = RenderPassRegistry::default();
    registry
        .register_overlay(PassId("nara.test.scope_probe"), Nested)
        .unwrap();
    world.insert_non_send(registry);
    let mut runner = builder.start().unwrap();
    runner.step_frames(2, FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert!(runner.timing_summary().scope_timings.is_empty());
    runner.step_frames(4, FixedTime::DEFAULT_TIMESTEP).unwrap();
    let summary = runner.timing_summary();
    for label in ["nara.test.outer", "nara.test.inner"] {
        assert_eq!(summary.scope_timings[label].samples, 4);
        assert!(summary.to_string().contains(label));
    }
    runner.finish().unwrap();
}

#[cfg(all(
    feature = "dev-runtime",
    any(target_os = "linux", target_os = "macos", windows)
))]
#[test]
#[ignore = "requires a native WGPU adapter"]
fn paused_maintenance_coalesces_one_frame_without_gameplay() {
    use nara_app::{CoreStage, RuntimeTimeSettings};
    use nara_dev_runtime::{DevLaunchMode, DevRuntimeHost, DevRuntimeProviders};
    use nara_render_host::SupervisedOffscreenRunner;
    use nara_window::{PrimaryWindow, PrimaryWindowId, Window, WindowResolution};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let (_guard, gpu) = vulkan_gpu();
    let mut app = App::new();
    app.add_plugins(RenderPlugin::default()).unwrap();
    let updates = Arc::new(AtomicUsize::new(0));
    let calls = updates.clone();
    app.add_systems(CoreStage::Update, move || {
        calls.fetch_add(1, Ordering::Relaxed);
    })
    .unwrap();
    let world = app.world_mut().unwrap();
    world.resource_mut::<RuntimeTimeSettings>().set_paused(true);
    let window = Window::new("maintenance", WindowResolution::new(64, 64));
    world.insert_resource(PrimaryWindowId(window.id));
    world.spawn((window, PrimaryWindow));
    let mut runner = SupervisedOffscreenRunner::start(
        gpu,
        app,
        DevRuntimeHost::new(DevLaunchMode::Offscreen, None),
    )
    .unwrap();
    let status = |r: &SupervisedOffscreenRunner| {
        let w = r.runtime().world();
        w.resource::<DevRuntimeProviders>().output_status(w)
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while !runner.readiness().first_output_ready {
        runner.poll().unwrap();
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    let first = status(&runner);
    let providers = runner.runtime().world().resource::<DevRuntimeProviders>();
    providers.request_paused_present();
    providers.request_paused_present();
    assert_eq!(first.renderer_generation, Some(1));
    assert_eq!(first.submitted_frame, first.presented_frame);
    runner.poll().unwrap();
    let inflight = status(&runner);
    assert_eq!(inflight.presented_frame, first.presented_frame);
    // Only confirmed submissions cross the supervised presentation boundary.
    assert_eq!(inflight.submitted_frame, first.presented_frame);
    assert_eq!(inflight.renderer_generation, first.renderer_generation);
    while status(&runner).presented_frame == first.presented_frame {
        runner.poll().unwrap();
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    let second = status(&runner);
    assert_eq!(second.presented_frame, first.presented_frame.map(|v| v + 1));
    assert_eq!(second.renderer_generation, first.renderer_generation);
    assert_eq!(second.submitted_frame, second.presented_frame);
    for _ in 0..5 {
        runner.poll().unwrap();
    }
    assert_eq!(status(&runner), second);
    assert_eq!(updates.load(Ordering::Relaxed), 0);
    assert_eq!(runner.runtime().world().resource::<FixedTime>().tick(), 0);
    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn vulkan_runner_flushes_and_reuses_persistent_pipeline_cache() {
    use nara_render_core::gpu::{PipelineCacheConfig, default_pipeline_cache_fingerprint};
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDir(std::path::PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = TempDir(std::env::temp_dir().join(format!(
        "nara-offscreen-pso-cache-{}-{stamp}",
        std::process::id()
    )));
    let fp = default_pipeline_cache_fingerprint("offscreen-test");
    let config = PipelineCacheConfig::in_dir(&dir.0, "nara_offscreen_test", fp);
    let cache_path = config.cache_path().unwrap();

    let build_app = || {
        let mut app = App::new();
        app.add_plugins(RenderPlugin::default()).unwrap();
        let mut passes = RenderPassRegistry::default();
        passes
            .register_overlay(PassId("test.cache_probe"), CacheProbePass::default())
            .unwrap();
        app.world_mut().unwrap().insert_non_send(passes);
        app
    };

    #[derive(Default)]
    struct CacheProbePass {
        pipeline: Option<wgpu::RenderPipeline>,
    }

    impl RenderPass for CacheProbePass {
        fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            let pipeline = self.pipeline.get_or_insert_with(|| {
                let shader = context
                    .device
                    .create_shader_module(wgpu::ShaderModuleDescriptor {
                        label: Some("cache_probe_shader"),
                        source: wgpu::ShaderSource::Wgsl(
                            "@vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> { \
                                var p = array<vec2<f32>, 3>(vec2(-1.0, -1.0), vec2(3.0, -1.0), vec2(-1.0, 3.0)); \
                                return vec4(p[i], 0.0, 1.0); \
                             } \
                             @fragment fn fs() -> @location(0) vec4<f32> { return vec4(0.25, 0.5, 0.75, 1.0); }"
                                .into(),
                        ),
                    });
                nara_render_core::gpu::RasterPipeline {
                    vertex: (&shader, "vs"),
                    cache: context.pipeline_cache(),
                    ..nara_render_core::gpu::RasterPipeline::fullscreen(
                        "cache_probe_pipeline",
                        &shader,
                        "fs",
                        &[Some(context.target.format.into())],
                    )
                }
                .create(context.device)
            });
            let view = context.target.view;
            let mut pass = begin_color_pass(
                context,
                view,
                "cache_probe_pass",
                wgpu::LoadOp::Clear(wgpu::Color::BLACK),
            );
            pass.set_pipeline(pipeline);
            pass.draw(0..3, 0..1);
            Ok(())
        }
    }

    let cold_gpu = OffscreenRunner::request_gpu_with_pipeline_cache(
        Some(wgpu::Backends::VULKAN),
        None,
        config.clone(),
    )
    .unwrap();
    let cold_stats = cold_gpu.persistent_pipeline_cache().unwrap().stats();
    assert_eq!((cold_stats.creations, cold_stats.hits), (1, 0));
    let mut cold_runner = OffscreenRunner::builder(
        cold_gpu,
        build_app(),
        Extent2d::new(16, 16).unwrap(),
        OffscreenRunnerConfig::default(),
    )
    .unwrap()
    .start()
    .unwrap();
    cold_runner.step(Duration::from_millis(16)).unwrap();
    cold_runner.finish().unwrap();
    assert!(
        std::fs::metadata(&cache_path)
            .map(|meta| meta.len() > 80)
            .unwrap_or(false),
        "expected non-empty NPLC v1 cache at {cache_path:?}"
    );

    let warm_gpu = OffscreenRunner::request_gpu_with_pipeline_cache(
        Some(wgpu::Backends::VULKAN),
        None,
        config,
    )
    .unwrap();
    let warm_stats = warm_gpu.persistent_pipeline_cache().unwrap().stats();
    assert_eq!(warm_stats.creations, 1);
    assert_eq!(warm_stats.hits, 1);
    let mut warm_runner = OffscreenRunner::builder(
        warm_gpu,
        build_app(),
        Extent2d::new(16, 16).unwrap(),
        OffscreenRunnerConfig::default(),
    )
    .unwrap()
    .start()
    .unwrap();
    warm_runner.step(Duration::from_millis(16)).unwrap();
    warm_runner.finish().unwrap();
}

#[path = "persistent_producer.rs"]
mod persistent_producer;

#[test]
#[ignore = "requires native GPU"]
fn vulkan_runner_pipelined_500_frames_barriers_and_overlap() {
    exercise_pipelined_frames(crate::gpu::shared_gpu(None), true);
}

fn noop_pressure_gpu() -> Option<GpuContext> {
    if !wgpu::Instance::enabled_backend_features().contains(wgpu::Backends::NOOP) {
        return None;
    }
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = wgpu::Backends::NOOP;
    descriptor.backend_options.noop = wgpu::NoopBackendOptions::enabled();
    descriptor.backend_options.noop.features = Some(wgpu::Features::empty());
    Some(GpuContext::request(wgpu::Instance::new(descriptor), None).unwrap())
}

#[test]
fn window_runner_trims_pressure_before_rejecting_a_suspended_reply() {
    use nara_core::MemoryPressureLevel::Critical;
    let Some(gpu) = noop_pressure_gpu() else {
        return;
    };
    let mut app = App::new();
    app.add_plugin(nara_window::WindowPlugin::default())
        .unwrap();
    app.add_plugins(RenderPlugin::default()).unwrap();
    let mut runner = OffscreenRunner::new_window(gpu, app, Default::default()).unwrap();
    let delta = FixedTime::DEFAULT_TIMESTEP;
    drop(runner.step(delta).unwrap());
    runner
        .set_threading_mode(nara_render_settings::RenderThreadingMode::Pipelined)
        .unwrap();
    assert!(runner.step_pipelined(delta).unwrap().is_none());
    runner.runtime_mut().suspend_simulation().unwrap();
    assert!(matches!(
        runner.flush_and_sync(),
        Err(OffscreenRunnerError::WindowSuspended)
    ));
    assert_eq!(runner.renderer().effective_memory_pressure(), Critical);
    assert_eq!(runner.renderer().estimated_idle_texture_bytes(), 0);
}

#[test]
fn image_only_runner_pressure_survives_worker_return_and_consecutive_submits() {
    use nara_core::MemoryPressureLevel::{Critical, Nominal};
    let Some(gpu) = noop_pressure_gpu() else {
        return;
    };
    let mut app = App::new();
    app.add_plugins(RenderPlugin::default()).unwrap();
    let mut runner =
        OffscreenRunner::builder(gpu, app, Extent2d::new(32, 20).unwrap(), Default::default())
            .unwrap()
            .start()
            .unwrap();
    let delta = FixedTime::DEFAULT_TIMESTEP;
    drop(runner.step(delta).unwrap());
    runner
        .set_threading_mode(nara_render_settings::RenderThreadingMode::Pipelined)
        .unwrap();
    assert!(runner.step_pipelined(delta).unwrap().is_none());
    runner.runtime_mut().suspend_simulation().unwrap();
    assert!(runner.flush_and_sync().unwrap().is_some());
    assert_eq!(runner.renderer().effective_memory_pressure(), Critical);
    for _ in 0..2 {
        drop(runner.render_current().unwrap());
        assert_eq!(runner.renderer().effective_memory_pressure(), Critical);
        assert_eq!(runner.renderer().estimated_idle_texture_bytes(), 0);
    }
    runner.runtime_mut().resume_simulation(delta).unwrap();
    drop(runner.step(delta).unwrap());
    assert_eq!(runner.renderer().effective_memory_pressure(), Nominal);
}

#[test]
fn pipelined_handoff_and_barriers_without_native_gpu() {
    // Combined runs with the core tests enable wgpu's validation-only backend.
    if !wgpu::Instance::enabled_backend_features().contains(wgpu::Backends::NOOP) {
        return;
    }
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = wgpu::Backends::NOOP;
    descriptor.backend_options.noop = wgpu::NoopBackendOptions::enabled();
    descriptor.backend_options.noop.features = Some(wgpu::Features::empty());
    let gpu = GpuContext::request(wgpu::Instance::new(descriptor), None).unwrap();
    exercise_pipelined_frames(gpu, false);
    eprintln!("Completed 500 NOOP frames with ECS/render overlap and barriers");
}

fn exercise_pipelined_frames(gpu: GpuContext, rasterizes: bool) {
    use nara_render_settings::{
        RenderThreadingFallback::*, RenderThreadingMode::*, RenderThreadingStatus,
    };
    use std::{
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
            mpsc,
        },
        thread,
    };
    // The first background draw cannot finish until the following ECS Update runs.
    struct Paint {
        main: thread::ThreadId,
        entered: mpsc::Sender<thread::ThreadId>,
        resume: Option<mpsc::Receiver<()>>,
        draws: Arc<AtomicUsize>,
        published: Arc<AtomicUsize>,
    }
    impl nara_render_core::gpu::RenderPresentationHook for Paint {
        fn on_presented(
            &mut self,
            _: &mut nara_ecs::World,
            _: &nara_render_core::RenderFramePacket,
        ) -> Result<(), WgpuRenderError> {
            unreachable!("the stress test only submits image targets")
        }

        fn on_image_submitted(
            &mut self,
            _: &nara_ecs::World,
            _: &nara_render_core::RenderFramePacket,
        ) {
            assert_eq!(thread::current().id(), self.main);
            self.published.fetch_add(1, Ordering::Relaxed);
        }
    }
    impl RenderPass for Paint {
        fn presentation_hook(
            &mut self,
        ) -> Option<&mut dyn nara_render_core::gpu::RenderPresentationHook> {
            Some(self)
        }
        #[cfg(not(target_family = "wasm"))]
        fn pipelined_transfer(
            &self,
        ) -> Option<nara_render_core::gpu::post_process::RenderPassTransfer> {
            Some(|pass| {
                let pass: Box<dyn std::any::Any> = pass;
                pass.downcast::<Self>().expect("registered pass type")
            })
        }
        fn prepare(&mut self, _: &nara_ecs::World, _: &nara_render_core::RenderFramePacket) {
            assert_eq!(thread::current().id(), self.main);
        }
        fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            if thread::current().id() != self.main {
                assert_eq!(thread::current().name(), Some("nara-render-thread"));
                if let Some(resume) = self.resume.take() {
                    self.entered.send(thread::current().id()).unwrap();
                    resume.recv_timeout(Duration::from_secs(10)).unwrap();
                }
                self.draws.fetch_add(1, Ordering::Relaxed);
            }
            let view = context.target.view;
            drop(begin_color_pass(
                context,
                view,
                "nara_pipelined_paint",
                wgpu::LoadOp::Clear(wgpu::Color::GREEN),
            ));
            Ok(())
        }
    }
    let (entered, ready) = mpsc::channel();
    let (resume, wait) = mpsc::channel();
    let main = thread::current().id();
    let draws = Arc::new(AtomicUsize::new(0));
    let published = Arc::new(AtomicUsize::new(0));
    let ticks = Arc::new(AtomicUsize::new(0));
    let updates = ticks.clone();
    let mut app = App::new();
    app.add_plugins(RenderPlugin::default()).unwrap();
    app.add_systems(nara_app::prelude::Update, move |_: &mut nara_ecs::World| {
        assert_eq!(thread::current().id(), main);
        if updates.fetch_add(1, Ordering::Relaxed) == 2 {
            resume.send(()).unwrap();
        }
    })
    .unwrap();
    let mut extent = Extent2d::new(32, 20).unwrap();
    let builder =
        OffscreenRunner::builder(gpu, app, extent, OffscreenRunnerConfig::default()).unwrap();

    let mut runner = builder
        .start_with(|renderer, _| -> Result<(), OffscreenRunnerError> {
            renderer
                .passes_mut()
                .register_overlay(
                    PassId("test.pipelined"),
                    Paint {
                        main,
                        entered,
                        resume: Some(wait),
                        draws: draws.clone(),
                        published: published.clone(),
                    },
                )
                .unwrap();
            Ok(())
        })
        .unwrap();
    let delta = FixedTime::DEFAULT_TIMESTEP;
    let baseline = runner.step(delta).unwrap();
    assert_eq!(baseline.report.threading_status.effective, SingleThreaded);
    let pixels = runner.readback_primary(&baseline).unwrap();
    if rasterizes {
        assert_eq!(pixels, [0, 255, 0, 255].repeat(32 * 20));
    }
    drop(baseline);
    let active = RenderThreadingStatus {
        requested: Pipelined,
        effective: Pipelined,
        fallback_reason: None,
        parallel_encoders: 1,
        pipelined_depth: 1,
    };
    let barrier = RenderThreadingStatus::single_threaded(Pipelined, Some(SyncBarrierRequested));
    runner.set_threading_mode(Pipelined).unwrap();
    let mut expected = 0;
    for tick in 0..500 {
        let resize = matches!(tick, 113 | 345);
        if resize {
            extent = if tick == 113 {
                Extent2d::new(45, 23).unwrap()
            } else {
                Extent2d::new(32, 20).unwrap()
            };
            assert_eq!(runner.in_flight_depth(), 1);
            runner.resize_primary(extent).unwrap();
            assert_eq!(runner.in_flight_depth(), 0);
        }
        let pick = tick == 178;
        if pick {
            runner
                .runtime_mut()
                .apply_command(|world: &mut nara_ecs::World| {
                    world.insert_resource(nara_render_host::pipelined::SyncRenderBarrier);
                })
                .unwrap();
        }
        let prior = runner.step_pipelined(delta).unwrap();
        assert_eq!(
            runner
                .runtime()
                .world()
                .resource::<nara_render_core::gpu::GpuTelemetry>()
                .threading_status,
            runner.threading_status()
        );
        if resize || pick {
            assert_eq!(runner.in_flight_depth(), 0);
            assert_eq!(prior.unwrap().report.threading_status, barrier);
        } else {
            expected += 1;
            assert_eq!(runner.threading_status(), active);
            assert_eq!(runner.in_flight_depth(), 1);
            assert_ne!(runner.worker_thread_id().unwrap(), main);
            if tick == 0 {
                assert_eq!(
                    ready.recv_timeout(Duration::from_secs(10)).unwrap(),
                    runner.worker_thread_id().unwrap()
                );
            }
            if let Some(output) = prior {
                assert_eq!(output.report.threading_status, active);
                if tick % 79 == 27 {
                    // Read the actual background output while its successor is in flight.
                    // A fresh serial capture alone would miss a broken worker draw.
                    let rendered = runner.readback_primary(&output).unwrap();
                    assert_eq!(runner.in_flight_depth(), 0);
                    if rasterizes {
                        assert_eq!(
                            rendered,
                            [0, 255, 0, 255].repeat((extent.width * extent.height) as usize)
                        );
                    }
                    if extent.width == 32 {
                        assert_eq!(rendered, pixels);
                    }
                }
            }
        }
        if tick % 79 == 27 || resize {
            let capture = runner.capture_rgba8().unwrap();
            assert_eq!(runner.threading_status(), barrier);
            assert_eq!(runner.in_flight_depth(), 0);
            if rasterizes {
                assert_eq!(
                    capture,
                    [0, 255, 0, 255].repeat((extent.width * extent.height) as usize)
                );
            }
            if extent.width == 32 {
                assert_eq!(capture, pixels);
            }
        }
        if tick == 256 {
            for mode in [SameFrameParallel, SingleThreaded, Pipelined] {
                runner.set_threading_mode(mode).unwrap();
                assert_eq!(runner.in_flight_depth(), 0);
                if mode != Pipelined {
                    let output = runner.render_current().unwrap();
                    assert_eq!(output.report.threading_status.requested, mode);
                    if rasterizes {
                        assert_eq!(
                            runner.readback_primary(&output).unwrap(),
                            [0, 255, 0, 255].repeat(45 * 23)
                        );
                    }
                }
            }
        }
    }
    assert_eq!(
        runner
            .flush_and_sync()
            .unwrap()
            .unwrap()
            .report
            .threading_status,
        active
    );
    assert_eq!(runner.in_flight_depth(), 0);
    assert_eq!(ticks.load(Ordering::Relaxed), 501);
    assert_eq!(draws.load(Ordering::Relaxed), expected);
    assert_eq!(
        published.load(Ordering::Relaxed) as u64,
        runner.frame_index()
    );
    assert!(runner.flush_and_sync().unwrap().is_none());
    // A local extension must disable handoff without losing the registered pass.
    struct Local(Rc<Cell<bool>>);
    impl RenderPass for Local {
        fn execute(&mut self, _: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            self.0.set(true);
            Ok(())
        }
    }
    let ran = Rc::new(Cell::new(false));
    runner
        .renderer_mut()
        .passes_mut()
        .register_overlay(PassId("test.local"), Local(ran.clone()))
        .unwrap();
    let local = runner.step_pipelined(delta).unwrap().unwrap();
    assert!(ran.get());
    assert_eq!(
        local.report.threading_status,
        RenderThreadingStatus::single_threaded(Pipelined, Some(MainThreadPassRequired))
    );
    assert_eq!(runner.in_flight_depth(), 0);
    runner.finish().unwrap();
}

mod gpu_native {
    use super::*;

    #[cfg(feature = "gpu-timestamps")]
    #[test]
    #[ignore = "requires a native WGPU adapter with timestamp queries"]
    fn pass_boundary_timings_keep_distinct_subpasses_beyond_128_scopes() {
        use nara_render_core::gpu::{GpuProfilerConfig, GpuScopeKind};

        const LABELS: [&str; 2] = ["test.clear_a", "test.clear_b"];
        const PAIRS: usize = 65;
        struct Clears;
        impl RenderPass for Clears {
            fn execute(&mut self, ctx: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
                for _ in 0..PAIRS {
                    for label in LABELS {
                        ctx.record_scope(label, |ctx| {
                            drop(
                                ctx.begin_color_pass(
                                    label,
                                    wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                                ),
                            );
                        });
                    }
                }
                Ok(())
            }
        }

        let Some(shared) = request_shared_gpu(
            instance_descriptor(None),
            Some(wgpu::Features::TIMESTAMP_QUERY),
        ) else {
            return;
        };
        let mut app = App::new();
        app.add_plugins(RenderPlugin::default()).unwrap();
        let mut builder = OffscreenRunner::builder(
            shared.context(),
            app,
            Extent2d::new(8, 8).unwrap(),
            OffscreenRunnerConfig::default(),
        )
        .unwrap();
        let world = builder.app_mut().world_mut().unwrap();
        world
            .get_resource_or_init::<GpuProfilerConfig>()
            .scope_profiling = true;
        let mut registry = RenderPassRegistry::default();
        let id = PassId("test.clear_pairs");
        registry.register_overlay(id, Clears).unwrap();
        world.insert_non_send(registry);
        let mut runner = builder.start().unwrap();
        let report = runner.step(FixedTime::DEFAULT_TIMESTEP).unwrap().report;
        let timings = runner
            .renderer()
            .gpu_timings_for_submission(report.ticket.ticket())
            .and_then(|(_, timings)| timings)
            .expect("completed GPU pass timings");
        let scopes = timings.scopes();
        assert!(
            scopes
                .flat()
                .iter()
                .all(|scope| scope.dropped_children == 0)
        );
        let parent = scopes
            .flat()
            .iter()
            .find(|scope| scope.kind == GpuScopeKind::Pass(id))
            .unwrap();
        assert_eq!(scopes.children(parent.index).count(), PAIRS * LABELS.len());
        for (child, label) in scopes
            .children(parent.index)
            .zip(LABELS.into_iter().cycle())
        {
            assert_eq!(child.kind, GpuScopeKind::Subpass(label));
            assert!(child.gpu_duration.is_some());
        }
        runner.finish().unwrap();
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn step_frames_completes_multi_frame_staged_image_uploads_while_single_step_rejects() {
        use nara_asset::image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat};
        use nara_render_core::gpu::RenderMemoryBudget;

        struct UploadTwo([ImageAsset; 2]);
        impl RenderPass for UploadTwo {
            fn execute(
                &mut self,
                context: &mut RenderPassContext<'_>,
            ) -> Result<(), WgpuRenderError> {
                for image in &self.0 {
                    let _ = context.sampled_image(image)?;
                }
                let view = context.target.view;
                begin_color_pass(
                    context,
                    view,
                    "staged upload clear",
                    wgpu::LoadOp::Clear(wgpu::Color::GREEN),
                );
                Ok(())
            }
        }

        let gpu = OffscreenRunner::request_gpu(None, None).unwrap();
        let extent = Extent2d::new(8, 8).unwrap();
        let make_image = |seed: u8| {
            ImageAsset::new(
                ImageExtent::new(64, 16),
                ImageFormat::Rgba8,
                ImageColorSpace::Srgb,
                vec![seed; 64 * 16 * 4],
            )
            .unwrap()
        };
        let images = [make_image(0x33), make_image(0x77)];
        let setup = || {
            let mut app = App::new();
            app.add_plugins(RenderPlugin::default()).unwrap();
            let mut builder = OffscreenRunner::builder(
                gpu.clone(),
                app,
                extent,
                OffscreenRunnerConfig {
                    warmup_frames: 4,
                    ..Default::default()
                },
            )
            .unwrap();
            let world = builder.app_mut().world_mut().unwrap();
            // Each 64x16 RGBA8 image is 4096 B (256 B aligned row). A 4096 B/frame budget uploads
            // image #1 on frame 1 and defers image #2 (remaining == 0 < min 256) to frame 2.
            world.insert_resource(RenderMemoryBudget {
                staging_bytes_per_frame: Some(4096),
                ..Default::default()
            });
            world.init_non_send::<RenderPassRegistry>();
            world
                .non_send_mut::<RenderPassRegistry>()
                .register_overlay(PassId("test.staged_uploads"), UploadTwo(images.clone()))
                .unwrap();
            builder.start().unwrap()
        };

        // Single-frame step() must still reject an incomplete target.
        let mut single = setup();
        let err = match single.step(Duration::ZERO) {
            Ok(_) => panic!("expected IncompleteImage on single step"),
            Err(err) => err,
        };
        assert!(
            matches!(
                err,
                OffscreenRunnerError::Gpu(WgpuRenderError::IncompleteImage(_))
            ),
            "expected IncompleteImage on single step, got {err:?}"
        );
        assert!(single.renderer().has_deferred_image_uploads());
        single.finish().unwrap();

        // Multi-frame step_frames() smoothly completes staged uploads across warmup frames.
        let mut multi = setup();
        let output = multi.step_frames(4, Duration::ZERO).unwrap();
        assert!(!multi.renderer().has_deferred_image_uploads());
        assert_eq!(
            multi.readback_primary(&output).unwrap(),
            [0, 255, 0, 255].repeat(8 * 8)
        );
        multi.finish().unwrap();
    }
}

#![cfg(all(feature = "wgpu", not(target_family = "wasm")))]

use std::{cell::Cell, rc::Rc, time::Duration};

use nara_app::{App, FixedTime};
use nara_render_core::{
    Extent2d, RenderFrameTarget, RenderImage2d, RenderImagePacket, RenderImageTargets,
    RenderPlugin, RenderTarget, RenderTargetDependency,
    gpu::{
        GpuDeviceRequirements, GpuWorkStatus, OffscreenDurationSummary, OffscreenRunner,
        OffscreenRunnerConfig, OffscreenRunnerError, RenderPass, RenderPassContext,
        RenderPassRegistry, WgpuRenderError, begin_color_pass, wgpu,
    },
    graph::PassId,
};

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

    let gpu = OffscreenRunner::request_gpu(
        Some(wgpu::Backends::VULKAN),
        Some(GpuDeviceRequirements::default()),
    )
    .unwrap();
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
        .start_with(|renderer, app| -> Result<(), OffscreenRunnerError> {
            assert!(app.world().get_non_send::<RenderPassRegistry>().is_none());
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
    runner.step_frames(2, step).unwrap();
    assert!(runner.timing_summary().cpu.is_none());
    let tick = runner.runtime().world().resource::<FixedTime>().tick();
    let output = runner.render_current().unwrap();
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
    drop(output);
    assert_eq!(runner.timing_summary().cpu.unwrap().samples, 1);
    #[cfg(feature = "render-diagnostics")]
    {
        use nara_render_core::gpu::RenderDiagnostics;
        let diagnostics = runner.runtime().world().resource::<RenderDiagnostics>();
        assert_eq!(diagnostics.latest_frame().unwrap().frame_index, 3);
        if let Some(stats) = runner.timing_summary().gpu {
            assert_eq!(stats.samples, 1);
            let targets: Vec<_> = runner
                .timing_summary()
                .passes
                .iter()
                .filter(|pass| pass.id == PROBE)
                .map(|pass| pass.target)
                .collect();
            assert_eq!(
                targets,
                [
                    RenderTarget::Image(other.image()),
                    RenderTarget::Image(primary.image())
                ]
            );
        }
    }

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
    runner.finish().unwrap();
}
